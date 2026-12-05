use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use exif::{In, Reader as ExifReader, Tag, Value};

use crate::core::types::ExifInfo;

/// Reads EXIF metadata from a file path, returning defaults if unavailable.
pub fn read_exif_from_path(path: &Path) -> ExifInfo {
    let Ok(file) = File::open(path) else {
        return ExifInfo::default();
    };
    let mut reader = BufReader::new(file);
    let mut info = parse_exif_from_reader(&mut reader);

    // Inspect JPEG APP2 ICC_PROFILE marker if this is a JPEG
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let lower = ext.to_ascii_lowercase();
        if lower == "jpg" || lower == "jpeg" {
            if let Some(icc_name) = detect_jpeg_icc_profile(path) {
                info.color_profile = icc_name;
            }
        }
    }

    info
}

/// Reads EXIF metadata and APP2 ICC profile from an in-memory JPEG buffer.
pub fn read_exif_from_jpeg_bytes(bytes: &[u8]) -> ExifInfo {
    let mut cursor = std::io::Cursor::new(bytes);
    let mut info = parse_exif_from_reader(&mut cursor);
    if let Some(icc_name) = detect_icc_from_jpeg_bytes(bytes) {
        info.color_profile = icc_name;
    }
    info
}

fn parse_exif_from_reader<R: std::io::BufRead + std::io::Seek>(reader: &mut R) -> ExifInfo {
    let mut info = ExifInfo::default();
    let Ok(exif) = ExifReader::new().read_from_container(reader) else {
        return info;
    };

    if let Some(field) = exif.get_field(Tag::Model, In::PRIMARY) {
        let s = field
            .display_value()
            .to_string()
            .trim_matches('"')
            .trim()
            .to_string();
        if !s.is_empty() {
            info.camera_model = Some(s);
        }
    }

    if let Some(field) = exif.get_field(Tag::LensModel, In::PRIMARY) {
        let s = field
            .display_value()
            .to_string()
            .trim_matches('"')
            .trim()
            .to_string();
        if !s.is_empty() {
            info.lens_model = Some(s);
        }
    }

    if let Some(field) = exif.get_field(Tag::FocalLength, In::PRIMARY) {
        if let Value::Rational(ref rats) = field.value {
            if let Some(r) = rats.first() {
                if r.denom != 0 {
                    info.focal_length_mm = Some(r.num as f32 / r.denom as f32);
                }
            }
        }
    }

    if let Some(field) = exif.get_field(Tag::FocalLengthIn35mmFilm, In::PRIMARY) {
        if let Some(v) = field.value.get_uint(0) {
            info.focal_length_35mm = u16::try_from(v).ok();
        }
    }

    if let Some(field) = exif.get_field(Tag::ExposureTime, In::PRIMARY) {
        if let Value::Rational(ref rats) = field.value {
            if let Some(r) = rats.first() {
                if r.denom != 0 {
                    let secs = r.num as f64 / r.denom as f64;
                    let formatted = if secs >= 1.0 {
                        format!("{secs:.1}s")
                    } else if r.num != 0 {
                        let recip = (r.denom as f64 / r.num as f64).round() as u64;
                        format!("1/{recip}s")
                    } else {
                        "0s".to_string()
                    };
                    info.shutter_speed = Some(formatted);
                }
            }
        }
    }

    if let Some(field) = exif.get_field(Tag::FNumber, In::PRIMARY) {
        if let Value::Rational(ref rats) = field.value {
            if let Some(r) = rats.first() {
                if r.denom != 0 {
                    info.aperture = Some(r.num as f32 / r.denom as f32);
                }
            }
        }
    }

    if let Some(field) = exif.get_field(Tag::PhotographicSensitivity, In::PRIMARY) {
        info.iso = field.value.get_uint(0);
    }

    if let Some(field) = exif.get_field(Tag::Orientation, In::PRIMARY) {
        if let Some(v) = field.value.get_uint(0) {
            if (1..=8).contains(&v) {
                info.orientation = v as u16;
            }
        }
    }

    if let Some(field) = exif.get_field(Tag::ColorSpace, In::PRIMARY) {
        match field.value.get_uint(0) {
            Some(1) => info.color_profile = "sRGB".to_string(),
            Some(2) => info.color_profile = "Adobe RGB".to_string(),
            Some(65535) => info.color_profile = "Uncalibrated".to_string(),
            _ => {}
        }
    }

    if let Some(field) = exif
        .get_field(Tag::DateTimeOriginal, In::PRIMARY)
        .or_else(|| exif.get_field(Tag::DateTime, In::PRIMARY))
    {
        let s = field.display_value().to_string().trim().to_string();
        if !s.is_empty() {
            info.date_taken = Some(s);
        }
    }

    info
}

fn detect_jpeg_icc_profile(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    // Read up to 256 KB of header segments to locate APP2 ICC_PROFILE
    let mut buf = vec![0u8; 256 * 1024];
    let n = file.read(&mut buf).ok()?;
    detect_icc_from_jpeg_bytes(&buf[..n])
}

/// Scans JPEG APP2 markers for `ICC_PROFILE\0` and identifies common color spaces.
fn detect_icc_from_jpeg_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }

    let mut pos = 2usize;
    while pos + 4 <= bytes.len() {
        if bytes[pos] != 0xFF {
            break;
        }
        let marker = bytes[pos + 1];
        pos += 2;

        // SOS (0xDA) or EOI (0xD9) ends metadata headers
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        // Standalone markers without length
        if marker == 0x00 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }

        if pos + 2 > bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > bytes.len() {
            break;
        }

        // APP2 marker
        if marker == 0xE2 {
            let payload = &bytes[pos + 2..pos + seg_len];
            if payload.starts_with(b"ICC_PROFILE\0") {
                let icc_data = &payload[12..];
                if contains_ascii_ci(icc_data, b"Display P3")
                    || contains_ascii_ci(icc_data, b"DCI-P3")
                {
                    return Some("Display P3".to_string());
                }
                if contains_ascii_ci(icc_data, b"Adobe RGB") {
                    return Some("Adobe RGB".to_string());
                }
                if contains_ascii_ci(icc_data, b"ProPhoto") {
                    return Some("ProPhoto RGB".to_string());
                }
                if contains_ascii_ci(icc_data, b"sRGB") {
                    return Some("sRGB".to_string());
                }
                return Some("Embedded ICC".to_string());
            }
        }

        pos += seg_len;
    }

    None
}

fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}
