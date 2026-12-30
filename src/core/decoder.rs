use std::fs;
use std::path::Path;
use std::sync::Arc;

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{PixelType, ResizeAlg, ResizeOptions, Resizer};
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::core::exif_reader::{read_exif_from_jpeg_bytes, read_exif_from_path};
use crate::core::histogram::compute_histogram;
use crate::core::libraw_ffi::{extract_preview_or_fallback, LibRawImageOutput};
use crate::core::raf_fastpath::extract_raf_preview_with_index;
use crate::core::tiff_fastpath::{
    extract_tiff_preview_for_tier, is_tiff_fastpath_extension, read_preview_from_index,
};
use crate::core::types::{
    AssetKind, DecodedImage, ExifInfo, IrisError, IrisResult, PhotoAsset, PreviewTier,
    RawPreviewIndex, RgbHistogram,
};

pub const SHARED_THUMB_DECODE_EDGE: u32 = 360;
/// Maximum texture edge uploaded to GTK4/GPU (protects 8192px-limited Intel/Windows GPUs).
pub const MAX_DISPLAY_EDGE: u32 = 8_192;
const MAX_DECODED_EDGE: u32 = 16_384;
const MAX_DECODED_RGBA_BYTES: usize = 512 * 1024 * 1024;
const MAX_STANDARD_FILE_BYTES: u64 = 256 * 1024 * 1024;

pub(crate) fn checked_rgba_len(width: u32, height: u32) -> IrisResult<usize> {
    if width == 0 || height == 0 || width > MAX_DECODED_EDGE || height > MAX_DECODED_EDGE {
        return Err(IrisError::Decode(format!(
            "Invalid or oversized image dimensions: {width}x{height}"
        )));
    }
    let len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| IrisError::Decode(format!("Pixel buffer overflow: {width}x{height}")))?;
    if len > MAX_DECODED_RGBA_BYTES {
        return Err(IrisError::Decode(format!(
            "Decoded image buffer exceeds limit ({len} bytes)"
        )));
    }
    Ok(len)
}

struct DecodedRgbaPayload {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    exif: ExifInfo,
    source_label: String,
    new_index: Option<RawPreviewIndex>,
}

fn decode_tier_rgba(
    asset: &PhotoAsset,
    tier: PreviewTier,
    allow_slow_raw_fallback: bool,
    cached_index: Option<&RawPreviewIndex>,
    is_cancelled: &dyn Fn() -> bool,
) -> IrisResult<DecodedRgbaPayload> {
    if is_cancelled() {
        return Err(IrisError::Cancelled);
    }

    let mut payload = match asset.kind {
        AssetKind::JpgOnly | AssetKind::RawPlusJpg => {
            if let Some(jpg_path) = &asset.jpg_path {
                let (width, height, rgba, exif, source_label) = decode_standard_file(
                    jpg_path,
                    if allow_slow_raw_fallback {
                        asset.raw_path.as_deref()
                    } else {
                        None
                    },
                )?;
                DecodedRgbaPayload {
                    width,
                    height,
                    rgba,
                    exif,
                    source_label,
                    new_index: None,
                }
            } else if let Some(raw_path) = &asset.raw_path {
                decode_raw_file_for_tier(raw_path, tier, allow_slow_raw_fallback, cached_index)?
            } else {
                return Err(IrisError::UnsupportedAsset(asset.stem.clone()));
            }
        }
        AssetKind::RawOnly => {
            let raw_path = asset
                .raw_path
                .as_ref()
                .ok_or_else(|| IrisError::UnsupportedAsset(asset.stem.clone()))?;
            decode_raw_file_for_tier(raw_path, tier, allow_slow_raw_fallback, cached_index)?
        }
    };

    let expected_len = checked_rgba_len(payload.width, payload.height)?;
    if payload.rgba.len() < expected_len {
        return Err(IrisError::Decode(format!(
            "Truncated RGBA buffer for {} ({}x{}: got {}, need {expected_len})",
            asset.stem,
            payload.width,
            payload.height,
            payload.rgba.len()
        )));
    }

    if is_cancelled() {
        return Err(IrisError::Cancelled);
    }

    let (rot_w, rot_h, rotated_rgba) = apply_exif_orientation(
        payload.width,
        payload.height,
        payload.rgba,
        payload.exif.orientation,
    );
    payload.width = rot_w;
    payload.height = rot_h;
    payload.rgba = rotated_rgba;
    Ok(payload)
}

/// Decodes the full preview for a `PhotoAsset` following the priority chain:
/// 1. `jpg_path` for `RawPlusJpg` / `JpgOnly`
/// 2. `.RAF` fast-path for Fujifilm `.RAF` files (with fallback to `libraw_r`)
/// 3. Pure-Rust TIFF/DNG fast-path (`PreviewTier::Full`, with fallback to `libraw_r`)
/// 4. `libraw_r` FFI for all other RAW files
pub fn decode_full_preview(asset: &PhotoAsset) -> IrisResult<DecodedImage> {
    decode_full_preview_with_options(asset, true, &|| false)
}

/// Decodes the full preview with configurable lazy EXIF/histogram computation and
/// cooperative cancellation.
pub fn decode_full_preview_with_options(
    asset: &PhotoAsset,
    include_histogram_and_raw_exif: bool,
    is_cancelled: &dyn Fn() -> bool,
) -> IrisResult<DecodedImage> {
    decode_full_preview_with_index(asset, include_histogram_and_raw_exif, None, is_cancelled)
        .map(|(img, _)| img)
}

/// Decodes the full preview using an optional cached `RawPreviewIndex` and returns any
/// newly discovered `RawPreviewIndex` for future O(1) extractions.
pub fn decode_full_preview_with_index(
    asset: &PhotoAsset,
    include_histogram_and_raw_exif: bool,
    cached_index: Option<&RawPreviewIndex>,
    is_cancelled: &dyn Fn() -> bool,
) -> IrisResult<(DecodedImage, Option<RawPreviewIndex>)> {
    let mut payload = decode_tier_rgba(
        asset,
        PreviewTier::Full,
        include_histogram_and_raw_exif,
        cached_index,
        is_cancelled,
    )?;
    if is_cancelled() {
        return Err(IrisError::Cancelled);
    }

    if payload.width > MAX_DISPLAY_EDGE || payload.height > MAX_DISPLAY_EDGE {
        let (dst_w, dst_h, resized) = resize_rgba_with_filter(
            payload.width,
            payload.height,
            &payload.rgba,
            MAX_DISPLAY_EDGE,
            fast_image_resize::FilterType::Bilinear,
        )?;
        payload.width = dst_w;
        payload.height = dst_h;
        payload.rgba = resized;
    }

    if is_cancelled() {
        return Err(IrisError::Cancelled);
    }

    let histogram = if include_histogram_and_raw_exif {
        compute_histogram(&payload.rgba)
    } else {
        RgbHistogram::default()
    };

    Ok((
        DecodedImage {
            width: payload.width,
            height: payload.height,
            rgba_bytes: Arc::new(payload.rgba),
            exif: payload.exif,
            histogram,
            source_label: payload.source_label,
            is_extended_metadata_ready: include_histogram_and_raw_exif,
        },
        payload.new_index,
    ))
}

/// Enriches an already-decoded `DecodedImage` with its RGB histogram and any missing
/// EXIF metadata from the paired RAW file without re-decoding pixels from disk.
pub fn populate_histogram_and_extended_exif(
    asset: &PhotoAsset,
    decoded: &DecodedImage,
) -> DecodedImage {
    if decoded.is_extended_metadata_ready {
        return decoded.clone();
    }

    let histogram = compute_histogram(&decoded.rgba_bytes);
    let mut exif = decoded.exif.clone();
    if let Some(ref raw_path) = asset.raw_path {
        if exif.camera_model.is_none()
            || exif.lens_model.is_none()
            || exif.date_taken.is_none()
            || exif.focal_length_mm.is_none()
            || exif.shutter_speed.is_none()
            || exif.aperture.is_none()
            || exif.iso.is_none()
        {
            let raw_exif = read_exif_from_path(raw_path);
            if exif.camera_model.is_none() {
                exif.camera_model = raw_exif.camera_model;
            }
            if exif.lens_model.is_none() {
                exif.lens_model = raw_exif.lens_model;
            }
            if exif.date_taken.is_none() {
                exif.date_taken = raw_exif.date_taken;
            }
            if exif.focal_length_mm.is_none() {
                exif.focal_length_mm = raw_exif.focal_length_mm;
            }
            if exif.focal_length_35mm.is_none() {
                exif.focal_length_35mm = raw_exif.focal_length_35mm;
            }
            if exif.shutter_speed.is_none() {
                exif.shutter_speed = raw_exif.shutter_speed;
            }
            if exif.aperture.is_none() {
                exif.aperture = raw_exif.aperture;
            }
            if exif.iso.is_none() {
                exif.iso = raw_exif.iso;
            }
            if exif.color_profile == "sRGB" && raw_exif.color_profile != "sRGB" {
                exif.color_profile = raw_exif.color_profile;
            }
        }
    }

    DecodedImage {
        width: decoded.width,
        height: decoded.height,
        rgba_bytes: Arc::clone(&decoded.rgba_bytes),
        exif,
        histogram,
        source_label: decoded.source_label.clone(),
        is_extended_metadata_ready: true,
    }
}

/// Scales an already-decoded full preview in RAM to a sharp thumbnail bounded by `max_edge`.
pub fn scale_thumbnail_from_decoded(
    decoded: &DecodedImage,
    max_edge: u32,
) -> IrisResult<DecodedImage> {
    let max_dim = decoded.width.max(decoded.height);
    if max_edge == 0 || max_dim <= max_edge {
        return Ok(DecodedImage {
            width: decoded.width,
            height: decoded.height,
            rgba_bytes: Arc::clone(&decoded.rgba_bytes),
            exif: decoded.exif.clone(),
            histogram: RgbHistogram::default(),
            source_label: format!("{} (thumb)", decoded.source_label),
            is_extended_metadata_ready: false,
        });
    }

    let (dst_w, dst_h, resized_bytes) =
        resize_rgba_box(decoded.width, decoded.height, &decoded.rgba_bytes, max_edge)?;

    Ok(DecodedImage {
        width: dst_w,
        height: dst_h,
        rgba_bytes: Arc::new(resized_bytes),
        exif: decoded.exif.clone(),
        histogram: RgbHistogram::default(),
        source_label: format!("{} (thumb)", decoded.source_label),
        is_extended_metadata_ready: false,
    })
}

fn resize_rgba_box(
    full_w: u32,
    full_h: u32,
    rgba_slice: &[u8],
    max_edge: u32,
) -> IrisResult<(u32, u32, Vec<u8>)> {
    resize_rgba_with_filter(
        full_w,
        full_h,
        rgba_slice,
        max_edge,
        fast_image_resize::FilterType::Box,
    )
}

fn resize_rgba_with_filter(
    full_w: u32,
    full_h: u32,
    rgba_slice: &[u8],
    max_edge: u32,
    filter: fast_image_resize::FilterType,
) -> IrisResult<(u32, u32, Vec<u8>)> {
    let required_len = checked_rgba_len(full_w, full_h)?;
    if rgba_slice.len() < required_len {
        return Err(IrisError::Resize(format!(
            "Source buffer too small ({}, need {required_len})",
            rgba_slice.len()
        )));
    }

    let max_dim = full_w.max(full_h);
    let scale = max_edge as f32 / max_dim as f32;
    let dst_w = ((full_w as f32 * scale).round() as u32).max(1);
    let dst_h = ((full_h as f32 * scale).round() as u32).max(1);

    let src_img = ImageRef::new(full_w, full_h, &rgba_slice[..required_len], PixelType::U8x4)
        .map_err(|e| IrisError::Resize(e.to_string()))?;

    let mut dst_img = Image::new(dst_w, dst_h, PixelType::U8x4);
    let mut resizer = Resizer::new();
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(filter));
    resizer
        .resize(&src_img, &mut dst_img, Some(&options))
        .map_err(|e| IrisError::Resize(e.to_string()))?;

    Ok((dst_w, dst_h, dst_img.into_vec()))
}

/// Decodes a sharp thumbnail bounded by `max_edge` using `PreviewTier::Thumbnail`
/// and SIMD `fast_image_resize` (`FilterType::Box`).
pub fn decode_thumbnail(asset: &PhotoAsset, max_edge: u32) -> IrisResult<DecodedImage> {
    decode_thumbnail_cancellable(asset, max_edge, &|| false)
}

/// Decodes a sharp thumbnail bounded by `max_edge` with cooperative cancellation.
pub fn decode_thumbnail_cancellable(
    asset: &PhotoAsset,
    max_edge: u32,
    is_cancelled: &dyn Fn() -> bool,
) -> IrisResult<DecodedImage> {
    decode_thumbnail_with_index(asset, max_edge, None, is_cancelled).map(|(img, _)| img)
}

/// Decodes a thumbnail requesting `PreviewTier::Thumbnail`, using an optional cached
/// `RawPreviewIndex` and returning any newly discovered index.
pub fn decode_thumbnail_with_index(
    asset: &PhotoAsset,
    max_edge: u32,
    cached_index: Option<&RawPreviewIndex>,
    is_cancelled: &dyn Fn() -> bool,
) -> IrisResult<(DecodedImage, Option<RawPreviewIndex>)> {
    let payload = decode_tier_rgba(
        asset,
        PreviewTier::Thumbnail,
        false,
        cached_index,
        is_cancelled,
    )?;
    if is_cancelled() {
        return Err(IrisError::Cancelled);
    }

    let max_dim = payload.width.max(payload.height);
    if max_edge == 0 || max_dim <= max_edge {
        return Ok((
            DecodedImage {
                width: payload.width,
                height: payload.height,
                rgba_bytes: Arc::new(payload.rgba),
                exif: payload.exif,
                histogram: RgbHistogram::default(),
                source_label: format!("{} (thumb)", payload.source_label),
                is_extended_metadata_ready: false,
            },
            payload.new_index,
        ));
    }

    let (dst_w, dst_h, resized_bytes) =
        resize_rgba_box(payload.width, payload.height, &payload.rgba, max_edge)?;

    Ok((
        DecodedImage {
            width: dst_w,
            height: dst_h,
            rgba_bytes: Arc::new(resized_bytes),
            exif: payload.exif,
            histogram: RgbHistogram::default(),
            source_label: format!("{} (thumb)", payload.source_label),
            is_extended_metadata_ready: false,
        },
        payload.new_index,
    ))
}

fn read_bounded_image_bytes(path: &Path) -> IrisResult<Vec<u8>> {
    let meta = fs::metadata(path)?;
    let len = meta.len();
    if len == 0 {
        return Err(IrisError::Decode(format!(
            "Empty image file (0 bytes): {}",
            path.display()
        )));
    }
    if len > MAX_STANDARD_FILE_BYTES {
        return Err(IrisError::Decode(format!(
            "Image file exceeds max supported size ({len} bytes): {}",
            path.display()
        )));
    }
    Ok(fs::read(path)?)
}

fn decode_standard_file(
    path: &Path,
    raw_exif_fallback: Option<&Path>,
) -> IrisResult<(u32, u32, Vec<u8>, ExifInfo, String)> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    let bytes = read_bounded_image_bytes(path)?;
    if ext == "jpg" || ext == "jpeg" {
        let mut exif = read_exif_from_jpeg_bytes(&bytes);
        if exif.camera_model.is_none() {
            if let Some(raw_p) = raw_exif_fallback {
                let raw_exif = read_exif_from_path(raw_p);
                if raw_exif.camera_model.is_some() {
                    exif = raw_exif;
                }
            }
        }
        let (w, h, rgba) = decode_jpeg_to_rgba(&bytes)?;
        Ok((w, h, rgba, exif, "JPG".to_string()))
    } else {
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_DECODED_EDGE);
        limits.max_image_height = Some(MAX_DECODED_EDGE);
        limits.max_alloc = Some(MAX_DECODED_RGBA_BYTES as u64);

        let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes))
            .with_guessed_format()
            .map_err(|e| IrisError::Decode(format!("{}: {e}", path.display())))?;
        reader.limits(limits);
        let dyn_img = reader
            .decode()
            .map_err(|e| IrisError::Decode(format!("{}: {e}", path.display())))?;
        let rgba_img = dyn_img.to_rgba8();
        let (w, h) = rgba_img.dimensions();
        checked_rgba_len(w, h)?;
        let exif = read_exif_from_path(path);
        Ok((w, h, rgba_img.into_raw(), exif, ext.to_ascii_uppercase()))
    }
}

fn decode_raw_file_for_tier(
    path: &Path,
    tier: PreviewTier,
    read_raw_container_exif: bool,
    cached_index: Option<&RawPreviewIndex>,
) -> IrisResult<DecodedRgbaPayload> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    let mut exif = if read_raw_container_exif {
        read_exif_from_path(path)
    } else {
        ExifInfo::default()
    };

    let mut discovered_index: Option<RawPreviewIndex> = None;

    if ext == "raf" {
        if let Some(idx) = cached_index {
            if let Ok(jpeg_bytes) = read_preview_from_index(path, idx, tier) {
                if let Ok((w, h, rgba)) = decode_jpeg_to_rgba(&jpeg_bytes) {
                    let jpeg_exif = read_exif_from_jpeg_bytes(&jpeg_bytes);
                    if exif.camera_model.is_none() {
                        exif = jpeg_exif;
                    } else if exif.orientation == 1 && jpeg_exif.orientation != 1 {
                        exif.orientation = jpeg_exif.orientation;
                    }
                    return Ok(DecodedRgbaPayload {
                        width: w,
                        height: h,
                        rgba,
                        exif,
                        source_label: idx.source_label.to_string(),
                        new_index: None,
                    });
                }
            }
        } else if let Ok((idx, jpeg_bytes)) = extract_raf_preview_with_index(path) {
            if let Ok((w, h, rgba)) = decode_jpeg_to_rgba(&jpeg_bytes) {
                let jpeg_exif = read_exif_from_jpeg_bytes(&jpeg_bytes);
                if exif.camera_model.is_none() {
                    exif = jpeg_exif;
                } else if exif.orientation == 1 && jpeg_exif.orientation != 1 {
                    exif.orientation = jpeg_exif.orientation;
                }
                return Ok(DecodedRgbaPayload {
                    width: w,
                    height: h,
                    rgba,
                    exif,
                    source_label: idx.source_label.to_string(),
                    new_index: Some(idx),
                });
            }
            discovered_index = Some(idx);
        }
    } else if is_tiff_fastpath_extension(&ext) {
        let fastpath_attempt = if let Some(idx) = cached_index {
            (None, read_preview_from_index(path, idx, tier), *idx)
        } else {
            let (idx_opt, bytes_res) = extract_tiff_preview_for_tier(path, tier);
            let idx_copy = idx_opt.unwrap_or(RawPreviewIndex {
                small: None,
                full: None,
                orientation: 1,
                source_label: "TIFF-FastPath",
            });
            (idx_opt, bytes_res, idx_copy)
        };

        if let Some(idx) = fastpath_attempt.0 {
            discovered_index = Some(idx);
        }

        if let Ok(jpeg_bytes) = fastpath_attempt.1 {
            if let Ok((w, h, rgba)) = decode_jpeg_to_rgba(&jpeg_bytes) {
                let jpeg_exif = read_exif_from_jpeg_bytes(&jpeg_bytes);
                let container_orient = fastpath_attempt.2.orientation;
                if exif.camera_model.is_none() {
                    exif = jpeg_exif;
                }
                if container_orient != 1 && (!read_raw_container_exif || exif.orientation == 1) {
                    exif.orientation = container_orient;
                }
                return Ok(DecodedRgbaPayload {
                    width: w,
                    height: h,
                    rgba,
                    exif,
                    source_label: fastpath_attempt.2.source_label.to_string(),
                    new_index: discovered_index,
                });
            }
        }
    }

    match extract_preview_or_fallback(path)? {
        LibRawImageOutput::Jpeg(jpeg_bytes) => {
            let jpeg_exif = read_exif_from_jpeg_bytes(&jpeg_bytes);
            if exif.camera_model.is_none() {
                exif = jpeg_exif;
            }
            let (w, h, rgba) = decode_jpeg_to_rgba(&jpeg_bytes)?;
            Ok(DecodedRgbaPayload {
                width: w,
                height: h,
                rgba,
                exif,
                source_label: "LibRaw-Thumb".to_string(),
                new_index: discovered_index,
            })
        }
        LibRawImageOutput::Rgb8 {
            width,
            height,
            data,
        } => {
            if !read_raw_container_exif && exif.camera_model.is_none() {
                exif = read_exif_from_path(path);
            }
            let rgba = rgb8_to_rgba8(width, height, &data)?;
            Ok(DecodedRgbaPayload {
                width,
                height,
                rgba,
                exif,
                source_label: "LibRaw-Demosaic".to_string(),
                new_index: discovered_index,
            })
        }
    }
}

/// Decodes JPEG bytes directly to RGBA8 using `zune-jpeg` SIMD decoder.
pub fn decode_jpeg_to_rgba(bytes: &[u8]) -> IrisResult<(u32, u32, Vec<u8>)> {
    if bytes.len() < 4 {
        return Err(IrisError::Decode(
            "JPEG buffer too short to decode".to_string(),
        ));
    }
    let options = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
        .set_max_width(MAX_DECODED_EDGE as usize)
        .set_max_height(MAX_DECODED_EDGE as usize);
    let mut decoder = JpegDecoder::new_with_options(bytes, options);
    let pixels = decoder
        .decode()
        .map_err(|e| IrisError::Decode(format!("zune-jpeg error: {e:?}")))?;
    let info = decoder
        .info()
        .ok_or_else(|| IrisError::Decode("zune-jpeg missing image info".to_string()))?;
    let w = info.width as u32;
    let h = info.height as u32;
    let expected = checked_rgba_len(w, h)?;
    if pixels.len() < expected {
        return Err(IrisError::Decode(format!(
            "Truncated decoded JPEG pixel buffer ({w}x{h}: got {}, need {expected})",
            pixels.len()
        )));
    }
    Ok((w, h, pixels))
}

fn rgb8_to_rgba8(width: u32, height: u32, rgb: &[u8]) -> IrisResult<Vec<u8>> {
    let expected_rgba = checked_rgba_len(width, height)?;
    let expected_rgb = (expected_rgba / 4) * 3;
    if rgb.len() < expected_rgb {
        return Err(IrisError::Decode(format!(
            "Truncated RGB8 buffer ({width}x{height}: got {}, need {expected_rgb})",
            rgb.len()
        )));
    }
    let mut rgba = Vec::with_capacity(expected_rgba);
    for chunk in rgb[..expected_rgb].as_chunks::<3>().0 {
        rgba.push(chunk[0]);
        rgba.push(chunk[1]);
        rgba.push(chunk[2]);
        rgba.push(255);
    }
    Ok(rgba)
}

/// Applies EXIF orientation (`1..=8`) in RAM on an RGBA8 buffer.
pub fn apply_exif_orientation(
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    orientation: u16,
) -> (u32, u32, Vec<u8>) {
    if orientation <= 1 || orientation > 8 || width == 0 || height == 0 {
        return (width, height, rgba);
    }

    let Ok(expected) = checked_rgba_len(width, height) else {
        return (width, height, rgba);
    };
    let w = width as usize;
    let h = height as usize;
    if rgba.len() < expected {
        return (width, height, rgba);
    }

    let (new_w, new_h) = match orientation {
        5..=8 => (h, w),
        _ => (w, h),
    };

    let mut out = vec![0u8; new_w * new_h * 4];

    for y in 0..h {
        for x in 0..w {
            let (nx, ny) = match orientation {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (h - 1 - y, x),
                7 => (h - 1 - y, w - 1 - x),
                8 => (y, w - 1 - x),
                _ => (x, y),
            };
            let src_idx = (y * w + x) * 4;
            let dst_idx = (ny * new_w + nx) * 4;
            out[dst_idx..dst_idx + 4].copy_from_slice(&rgba[src_idx..src_idx + 4]);
        }
    }

    (new_w as u32, new_h as u32, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::CullingMetadata;
    use std::path::PathBuf;

    #[test]
    fn test_lazy_metadata_enrichment_and_scale_thumbnail_from_decoded() {
        let mut rgba = vec![0u8; 640 * 480 * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            px[0] = 180;
            px[1] = 90;
            px[2] = 45;
            px[3] = 255;
        }
        let fast_decoded = DecodedImage {
            width: 640,
            height: 480,
            rgba_bytes: Arc::new(rgba),
            exif: ExifInfo::default(),
            histogram: RgbHistogram::default(),
            source_label: "JPG".to_string(),
            is_extended_metadata_ready: false,
        };

        let asset = PhotoAsset {
            id: 1,
            stem: "TEST".to_string(),
            raw_path: None,
            jpg_path: Some(PathBuf::from("/nonexistent/TEST.JPG")),
            xmp_path: None,
            kind: AssetKind::JpgOnly,
            file_size_bytes: 0,
            modified_ts: 0,
            culling: CullingMetadata::default(),
        };

        let enriched = populate_histogram_and_extended_exif(&asset, &fast_decoded);
        assert!(enriched.is_extended_metadata_ready);
        assert!(enriched.histogram.r[180] > 0);
        assert!(enriched.histogram.g[90] > 0);
        assert!(enriched.histogram.b[45] > 0);

        let thumb =
            scale_thumbnail_from_decoded(&enriched, SHARED_THUMB_DECODE_EDGE).expect("scale thumb");
        assert_eq!(thumb.width, 360);
        assert_eq!(thumb.height, 270);
        assert!(!thumb.is_extended_metadata_ready);
    }

    #[test]
    fn corrupt_and_zero_dimension_guards_return_errors_instead_of_panicking() {
        assert!(checked_rgba_len(0, 100).is_err());
        assert!(checked_rgba_len(100, 0).is_err());
        assert!(checked_rgba_len(20_000, 20_000).is_err());
        assert!(decode_jpeg_to_rgba(&[]).is_err());
        assert!(decode_jpeg_to_rgba(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00]).is_err());
        assert!(rgb8_to_rgba8(100, 100, &[1, 2, 3]).is_err());

        let empty_raw = PathBuf::from("/nonexistent_iris_test_zero.raf");
        assert!(crate::core::libraw_ffi::extract_preview_or_fallback(&empty_raw).is_err());
    }

    #[test]
    fn oversized_display_image_is_downscaled_within_max_display_edge() {
        let w = 8368u32;
        let h = 5584u32;
        let rgba = vec![128u8; (w * h * 4) as usize];
        let (dst_w, dst_h, out) = resize_rgba_with_filter(
            w,
            h,
            &rgba,
            MAX_DISPLAY_EDGE,
            fast_image_resize::FilterType::Bilinear,
        )
        .expect("downscale oversized");
        assert_eq!(dst_w, MAX_DISPLAY_EDGE);
        assert!(dst_h > 5400 && dst_h < 5500);
        assert_eq!(out.len(), (dst_w * dst_h * 4) as usize);
    }
}
