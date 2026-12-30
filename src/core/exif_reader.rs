use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use exif::{In, Reader as ExifReader, Tag, Value};

use crate::core::types::ExifInfo;

/// Upper bound on TIFF/DNG bytes read into RAM for EXIF extraction (prevents loading 80+ MB DNGs).
const MAX_EXIF_TIFF_HEAD_BYTES: u64 = 1024 * 1024;

/// Reads EXIF metadata from a file path, returning defaults if unavailable.
pub fn read_exif_from_path(path: &Path) -> ExifInfo {
    let Ok(mut file) = File::open(path) else {
        return ExifInfo::default();
    };

    let mut magic = [0u8; 4];
    if file.read_exact(&mut magic).is_ok() {
        let is_tiff_magic = matches!(&magic[0..2], b"II" | b"MM")
            && (magic[2..4] == [42, 0] || magic[2..4] == [0, 42]);
        if file.seek(SeekFrom::Start(0)).is_ok() && is_tiff_magic {
            let mut head = Vec::new();
            if file
                .by_ref()
                .take(MAX_EXIF_TIFF_HEAD_BYTES)
                .read_to_end(&mut head)
                .is_ok()
            {
                let mut cursor = std::io::Cursor::new(&head);
                return parse_exif_from_reader(&mut cursor);
            }
            return ExifInfo::default();
        }
        let _ = file.seek(SeekFrom::Start(0));
    }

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
        info.camera_model = extract_clean_exif_string(field);
    }

    if let Some(field) = exif.get_field(Tag::LensModel, In::PRIMARY) {
        info.lens_model = extract_clean_exif_string(field);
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
        info.date_taken = extract_clean_exif_string(field);
    }

    info
}

fn clean_ascii_bytes(bytes: &[u8]) -> Option<String> {
    let before_nul = bytes.split(|&b| b == 0).next().unwrap_or(bytes);
    let text = String::from_utf8_lossy(before_nul);
    let cleaned: String = text.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Extracts and sanitizes EXIF text fields, ignoring trailing `NUL` padding and post-NUL garbage.
fn extract_clean_exif_string(field: &exif::Field) -> Option<String> {
    match &field.value {
        Value::Ascii(chunks) => chunks.iter().find_map(|bytes| clean_ascii_bytes(bytes)),
        _ => {
            let s = field.display_value().to_string();
            let cleaned: String = s
                .chars()
                .filter(|c| *c != '\0' && !c.is_control())
                .collect();
            let trimmed = cleaned.trim().trim_matches('"').trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
    }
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
            if let Some(icc_data) = payload.strip_prefix(b"ICC_PROFILE\0") {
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

#[cfg(test)]
mod tests {
    use super::*;
    use exif::Field;

    fn ascii_field(tag: Tag, chunks: Vec<Vec<u8>>) -> Field {
        Field {
            tag,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(chunks),
        }
    }

    #[test]
    fn test_clean_exif_string_strips_long_nul_padding() {
        let mut chunks = vec![b"AF 56/1.2 XF".to_vec()];
        chunks.extend((0..50).map(|_| Vec::new()));
        let field = ascii_field(Tag::LensModel, chunks);
        assert_eq!(
            extract_clean_exif_string(&field).as_deref(),
            Some("AF 56/1.2 XF")
        );
    }

    #[test]
    fn test_clean_exif_string_ignores_post_nul_garbage_and_control_chars() {
        let field = ascii_field(
            Tag::LensModel,
            vec![
                b"  AF 56/1.2 XF \0\r\n".to_vec(),
                b"DIRTY_MEM_RESIDUE\x07".to_vec(),
            ],
        );
        assert_eq!(
            extract_clean_exif_string(&field).as_deref(),
            Some("AF 56/1.2 XF")
        );
    }

    #[test]
    fn test_clean_exif_string_empty_or_all_nul_returns_none() {
        let field = ascii_field(
            Tag::LensModel,
            vec![vec![], vec![0, 0], b"   \r\n".to_vec()],
        );
        assert_eq!(extract_clean_exif_string(&field), None);
    }

    #[test]
    fn test_clean_exif_string_standard_lens_name() {
        let field = ascii_field(Tag::LensModel, vec![b"XF33mmF1.4 R LM WR".to_vec()]);
        assert_eq!(
            extract_clean_exif_string(&field).as_deref(),
            Some("XF33mmF1.4 R LM WR")
        );
    }

    #[test]
    fn test_read_exif_from_large_tiff_reads_bounded_header() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("iris_exif_large_{nanos}.dng"));

        // Minimal Little-Endian TIFF with IFD0 -> Model = "LEICA Q2\0" and 2.5 MiB padding
        let mut buf = vec![0u8; 2_500_000];
        buf[0..2].copy_from_slice(b"II");
        buf[2..4].copy_from_slice(&42u16.to_le_bytes());
        buf[4..8].copy_from_slice(&8u32.to_le_bytes());
        // IFD0 at 8: 1 entry
        buf[8..10].copy_from_slice(&1u16.to_le_bytes());
        // Tag 0x0110 (Model), Type 2 (ASCII), Count 9, Offset 64
        buf[10..12].copy_from_slice(&0x0110u16.to_le_bytes());
        buf[12..14].copy_from_slice(&2u16.to_le_bytes());
        buf[14..18].copy_from_slice(&9u32.to_le_bytes());
        buf[18..22].copy_from_slice(&64u32.to_le_bytes());
        buf[22..26].copy_from_slice(&0u32.to_le_bytes());
        buf[64..73].copy_from_slice(b"LEICA Q2\0");

        std::fs::write(&path, &buf).expect("write synthetic dng");
        let info = read_exif_from_path(&path);
        assert_eq!(info.camera_model.as_deref(), Some("LEICA Q2"));
        let _ = std::fs::remove_file(&path);
    }
}
