use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::core::tiff_fastpath::probe_jpeg_dimensions;
use crate::core::types::{IrisError, IrisResult, RawPreviewIndex};

const RAF_MAGIC: &[u8; 16] = b"FUJIFILMCCD-RAW ";
const RAF_HEADER_LEN: usize = 92;
const JPEG_SOI: [u8; 2] = [0xFF, 0xD8];
/// Caps `.RAF` embedded preview reads to protect against corrupt headers or OOM.
const MAX_RAF_EMBEDDED_JPEG_BYTES: u64 = 64 * 1024 * 1024;

/// Extracts the embedded preview JPEG from a Fujifilm `.RAF` file in O(1)
/// by reading the 92-byte header and seeking directly to `jpeg_offset`.
pub fn extract_raf_embedded_jpeg(path: &Path) -> IrisResult<Vec<u8>> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    extract_raf_embedded_jpeg_from_reader(&mut file, file_len)
}

/// Extracts the embedded preview JPEG along with a populated `RawPreviewIndex`
/// for subsequent O(1) single-seek access.
pub fn extract_raf_preview_with_index(path: &Path) -> IrisResult<(RawPreviewIndex, Vec<u8>)> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    extract_raf_preview_with_index_from_reader(&mut file, file_len)
}

/// Reader-based implementation for testability on synthetic buffers.
pub fn extract_raf_embedded_jpeg_from_reader<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
) -> IrisResult<Vec<u8>> {
    extract_raf_preview_with_index_from_reader(reader, file_len).map(|(_, bytes)| bytes)
}

/// Reader-based `.RAF` extraction returning both `RawPreviewIndex` and JPEG bytes.
pub fn extract_raf_preview_with_index_from_reader<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
) -> IrisResult<(RawPreviewIndex, Vec<u8>)> {
    if file_len < RAF_HEADER_LEN as u64 {
        return Err(IrisError::RafFastPath(
            "File too small for RAF header".to_string(),
        ));
    }

    let mut header = [0u8; RAF_HEADER_LEN];
    reader.seek(SeekFrom::Start(0))?;
    reader.read_exact(&mut header)?;

    if &header[0..16] != RAF_MAGIC {
        return Err(IrisError::RafFastPath(
            "Invalid FUJIFILMCCD-RAW magic header".to_string(),
        ));
    }

    let jpeg_offset = u32::from_be_bytes([header[84], header[85], header[86], header[87]]) as u64;
    let jpeg_len = u32::from_be_bytes([header[88], header[89], header[90], header[91]]) as u64;

    if !(4..=MAX_RAF_EMBEDDED_JPEG_BYTES).contains(&jpeg_len) {
        return Err(IrisError::RafFastPath(format!(
            "Embedded JPEG length out of bounds: {jpeg_len}"
        )));
    }

    let end_offset = jpeg_offset
        .checked_add(jpeg_len)
        .ok_or_else(|| IrisError::RafFastPath("JPEG offset+length overflow".to_string()))?;

    if jpeg_offset < RAF_HEADER_LEN as u64 || end_offset > file_len {
        return Err(IrisError::RafFastPath(format!(
            "JPEG bounds out of range: offset={jpeg_offset}, len={jpeg_len}, file_len={file_len}"
        )));
    }

    let len_usize = usize::try_from(jpeg_len)
        .map_err(|_| IrisError::RafFastPath("JPEG length exceeds usize".to_string()))?;

    let mut jpeg_buf = vec![0u8; len_usize];
    reader.seek(SeekFrom::Start(jpeg_offset))?;
    reader.read_exact(&mut jpeg_buf)?;

    if jpeg_buf[0..2] != JPEG_SOI {
        return Err(IrisError::RafFastPath(
            "Embedded block does not start with JPEG SOI marker (0xFF 0xD8)".to_string(),
        ));
    }

    let len_u32 = u32::try_from(jpeg_len)
        .map_err(|_| IrisError::RafFastPath("JPEG length exceeds u32".to_string()))?;

    let (small, full) = match probe_jpeg_dimensions(&jpeg_buf) {
        Some((w, h)) => {
            let long_edge = w.max(h);
            (
                (long_edge >= 320).then_some((jpeg_offset, len_u32)),
                (long_edge >= 800).then_some((jpeg_offset, len_u32)),
            )
        }
        None => (Some((jpeg_offset, len_u32)), Some((jpeg_offset, len_u32))),
    };

    let index = RawPreviewIndex {
        small,
        full,
        orientation: 1,
        source_label: "RAF-FastPath",
    };

    Ok((index, jpeg_buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_synthetic_raf_fastpath_valid() {
        let mut buf = vec![0u8; 256];
        buf[0..16].copy_from_slice(RAF_MAGIC);
        let offset: u32 = 120;
        let fake_jpeg = [0xFFu8, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0xFF, 0xD9];
        let len: u32 = fake_jpeg.len() as u32;
        buf[84..88].copy_from_slice(&offset.to_be_bytes());
        buf[88..92].copy_from_slice(&len.to_be_bytes());
        buf[120..120 + fake_jpeg.len()].copy_from_slice(&fake_jpeg);

        let file_len = buf.len() as u64;
        let mut cursor = Cursor::new(buf);
        let (index, extracted) =
            extract_raf_preview_with_index_from_reader(&mut cursor, file_len).expect("extract");
        assert_eq!(extracted, fake_jpeg);
        assert_eq!(index.source_label, "RAF-FastPath");
        assert_eq!(index.small, Some((120, fake_jpeg.len() as u32)));
        assert_eq!(index.full, Some((120, fake_jpeg.len() as u32)));
    }

    #[test]
    fn test_synthetic_raf_fastpath_bad_magic_and_bounds() {
        let mut buf = vec![0u8; 128];
        buf[0..16].copy_from_slice(b"NOT_A_RAF_HEADER");
        let file_len = buf.len() as u64;
        let mut cursor = Cursor::new(buf.clone());
        assert!(extract_raf_embedded_jpeg_from_reader(&mut cursor, file_len).is_err());

        // Valid magic but out-of-bounds length
        buf[0..16].copy_from_slice(RAF_MAGIC);
        buf[84..88].copy_from_slice(&100u32.to_be_bytes());
        buf[88..92].copy_from_slice(&500u32.to_be_bytes());
        let mut cursor2 = Cursor::new(buf);
        assert!(extract_raf_embedded_jpeg_from_reader(&mut cursor2, file_len).is_err());
    }
}
