use std::fs;
use std::path::Path;
use std::sync::Arc;

use fast_image_resize::images::Image;
use fast_image_resize::{PixelType, ResizeAlg, ResizeOptions, Resizer};
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::core::exif_reader::{read_exif_from_jpeg_bytes, read_exif_from_path};
use crate::core::histogram::compute_histogram;
use crate::core::libraw_ffi::{extract_preview_or_fallback, LibRawImageOutput};
use crate::core::raf_fastpath::extract_raf_embedded_jpeg;
use crate::core::types::{
    AssetKind, DecodedImage, ExifInfo, IrisError, IrisResult, PhotoAsset, RgbHistogram,
};

fn decode_full_rgba(asset: &PhotoAsset) -> IrisResult<(u32, u32, Vec<u8>, ExifInfo, String)> {
    let (width, height, rgba_raw, exif, source_label) = match asset.kind {
        AssetKind::JpgOnly | AssetKind::RawPlusJpg => {
            if let Some(jpg_path) = &asset.jpg_path {
                decode_standard_file(jpg_path, asset.raw_path.as_deref())?
            } else if let Some(raw_path) = &asset.raw_path {
                decode_raw_file(raw_path)?
            } else {
                return Err(IrisError::UnsupportedAsset(asset.stem.clone()));
            }
        }
        AssetKind::RawOnly => {
            let raw_path = asset
                .raw_path
                .as_ref()
                .ok_or_else(|| IrisError::UnsupportedAsset(asset.stem.clone()))?;
            decode_raw_file(raw_path)?
        }
    };

    let (rot_w, rot_h, rotated_rgba) =
        apply_exif_orientation(width, height, rgba_raw, exif.orientation);
    Ok((rot_w, rot_h, rotated_rgba, exif, source_label))
}

/// Decodes the full preview for a `PhotoAsset` following the priority chain:
/// 1. `jpg_path` for `RawPlusJpg` / `JpgOnly`
/// 2. `.RAF` fast-path for Fujifilm `.RAF` files (with fallback to `libraw_r`)
/// 3. `libraw_r` FFI for all other RAW files
pub fn decode_full_preview(asset: &PhotoAsset) -> IrisResult<DecodedImage> {
    let (rot_w, rot_h, rotated_rgba, exif, source_label) = decode_full_rgba(asset)?;
    let histogram = compute_histogram(&rotated_rgba);

    Ok(DecodedImage {
        width: rot_w,
        height: rot_h,
        rgba_bytes: Arc::new(rotated_rgba),
        exif,
        histogram,
        source_label,
    })
}

/// Decodes a sharp thumbnail bounded by `max_edge` using SIMD `fast_image_resize`.
pub fn decode_thumbnail(asset: &PhotoAsset, max_edge: u32) -> IrisResult<DecodedImage> {
    let (full_w, full_h, full_rgba, exif, source_label) = decode_full_rgba(asset)?;
    let max_dim = full_w.max(full_h);
    if max_edge == 0 || max_dim <= max_edge {
        return Ok(DecodedImage {
            width: full_w,
            height: full_h,
            rgba_bytes: Arc::new(full_rgba),
            exif,
            histogram: RgbHistogram::default(),
            source_label: format!("{source_label} (thumb)"),
        });
    }

    let scale = max_edge as f32 / max_dim as f32;
    let dst_w = ((full_w as f32 * scale).round() as u32).max(1);
    let dst_h = ((full_h as f32 * scale).round() as u32).max(1);

    let src_img = Image::from_vec_u8(full_w, full_h, full_rgba, PixelType::U8x4)
        .map_err(|e| IrisError::Resize(e.to_string()))?;

    let mut dst_img = Image::new(dst_w, dst_h, PixelType::U8x4);
    let mut resizer = Resizer::new();
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(
        fast_image_resize::FilterType::Lanczos3,
    ));
    resizer
        .resize(&src_img, &mut dst_img, Some(&options))
        .map_err(|e| IrisError::Resize(e.to_string()))?;

    let resized_bytes = dst_img.into_vec();

    Ok(DecodedImage {
        width: dst_w,
        height: dst_h,
        rgba_bytes: Arc::new(resized_bytes),
        exif,
        histogram: RgbHistogram::default(),
        source_label: format!("{source_label} (thumb)"),
    })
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

    if ext == "jpg" || ext == "jpeg" {
        let bytes = fs::read(path)?;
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
        let bytes = fs::read(path)?;
        let dyn_img = image::load_from_memory(&bytes)
            .map_err(|e| IrisError::Decode(format!("{}: {e}", path.display())))?;
        let rgba_img = dyn_img.to_rgba8();
        let (w, h) = rgba_img.dimensions();
        let exif = read_exif_from_path(path);
        Ok((w, h, rgba_img.into_raw(), exif, ext.to_ascii_uppercase()))
    }
}

fn decode_raw_file(path: &Path) -> IrisResult<(u32, u32, Vec<u8>, ExifInfo, String)> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    let mut exif = read_exif_from_path(path);

    if ext == "raf" {
        if let Ok(jpeg_bytes) = extract_raf_embedded_jpeg(path) {
            if let Ok((w, h, rgba)) = decode_jpeg_to_rgba(&jpeg_bytes) {
                let jpeg_exif = read_exif_from_jpeg_bytes(&jpeg_bytes);
                if exif.camera_model.is_none() {
                    exif = jpeg_exif;
                } else if exif.orientation == 1 && jpeg_exif.orientation != 1 {
                    exif.orientation = jpeg_exif.orientation;
                }
                return Ok((w, h, rgba, exif, "RAF-FastPath".to_string()));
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
            Ok((w, h, rgba, exif, "LibRaw-Thumb".to_string()))
        }
        LibRawImageOutput::Rgb8 {
            width,
            height,
            data,
        } => {
            let rgba = rgb8_to_rgba8(&data);
            Ok((width, height, rgba, exif, "LibRaw-Demosaic".to_string()))
        }
    }
}

/// Decodes JPEG bytes directly to RGBA8 using `zune-jpeg` SIMD decoder.
pub fn decode_jpeg_to_rgba(bytes: &[u8]) -> IrisResult<(u32, u32, Vec<u8>)> {
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut decoder = JpegDecoder::new_with_options(bytes, options);
    let pixels = decoder
        .decode()
        .map_err(|e| IrisError::Decode(format!("zune-jpeg error: {e:?}")))?;
    let info = decoder
        .info()
        .ok_or_else(|| IrisError::Decode("zune-jpeg missing image info".to_string()))?;
    Ok((info.width as u32, info.height as u32, pixels))
}

fn rgb8_to_rgba8(rgb: &[u8]) -> Vec<u8> {
    let pixel_count = rgb.len() / 3;
    let mut rgba = Vec::with_capacity(pixel_count * 4);
    for chunk in rgb.as_chunks::<3>().0 {
        rgba.push(chunk[0]);
        rgba.push(chunk[1]);
        rgba.push(chunk[2]);
        rgba.push(255);
    }
    rgba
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

    let w = width as usize;
    let h = height as usize;
    if rgba.len() < w * h * 4 {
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
