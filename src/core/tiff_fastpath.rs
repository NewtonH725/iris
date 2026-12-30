use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use zune_jpeg::JpegDecoder;

use crate::core::types::{IrisError, IrisResult, PreviewTier, RawPreviewIndex};

/// Single-read header window (64 KB) used to parse TIFF/DNG IFD structures in RAM.
pub const TIFF_HEADER_READ_BYTES: usize = 65_536;

const JPEG_SOI: [u8; 2] = [0xFF, 0xD8];
const MAX_TIFF_EMBEDDED_JPEG_BYTES: u64 = 64 * 1024 * 1024;
const MAX_IFD_VISITS: usize = 32;
const MAX_IFD_ENTRIES: usize = 512;
const MAX_SUBIFDS_PER_TAG: usize = 32;
const MAX_CANDIDATES: usize = 16;
const HEADER_PROBE_BYTES: usize = 65_536;
const SMALL_PREFETCH_MAX_BYTES: u32 = 256 * 1024;
const SMALL_MIN_LONG_EDGE: u32 = 320;
const FULL_MIN_LONG_EDGE: u32 = 800;

const TIFF_EXTENSIONS: &[&str] = &[
    "dng", "arw", "nef", "cr2", "orf", "rw2", "pef", "srw", "rwl", "3fr",
];

// Standard TIFF / EXIF / DNG tags
const TAG_NEW_SUBFILE_TYPE: u16 = 0x00FE;
const TAG_COMPRESSION: u16 = 0x0103;
const TAG_PHOTOMETRIC: u16 = 0x0106;
const TAG_STRIP_OFFSETS: u16 = 0x0111;
const TAG_ORIENTATION: u16 = 0x0112;
const TAG_STRIP_BYTE_COUNTS: u16 = 0x0117;
const TAG_TILE_OFFSETS: u16 = 0x0144;
const TAG_TILE_BYTE_COUNTS: u16 = 0x0145;
const TAG_SUB_IFDS: u16 = 0x014A;
const TAG_JPEG_OFFSET: u16 = 0x0201;
const TAG_JPEG_LENGTH: u16 = 0x0202;
const TAG_JPG_FROM_RAW: u16 = 0x002E;

const PHOTOMETRIC_CFA: u32 = 32803;
const PHOTOMETRIC_LINEAR_RAW: u32 = 34892;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Endian {
    Little,
    Big,
}

impl Endian {
    fn u16(self, bytes: &[u8]) -> u16 {
        match self {
            Self::Little => u16::from_le_bytes([bytes[0], bytes[1]]),
            Self::Big => u16::from_be_bytes([bytes[0], bytes[1]]),
        }
    }

    fn u32(self, bytes: &[u8]) -> u32 {
        match self {
            Self::Little => u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            Self::Big => u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        }
    }
}

/// Returns true if the extension (case-insensitive) uses a TIFF-based RAW container.
pub fn is_tiff_fastpath_extension(ext: &str) -> bool {
    let lower = ext.to_ascii_lowercase();
    TIFF_EXTENSIONS.contains(&lower.as_str())
}

/// Parses a TIFF/DNG header from a 64 KB read, builds `RawPreviewIndex`, and extracts
/// the embedded JPEG bytes for the requested `PreviewTier` using at most one `seek + read_exact`.
pub fn extract_tiff_preview_for_tier(
    path: &Path,
    tier: PreviewTier,
) -> (Option<RawPreviewIndex>, IrisResult<Vec<u8>>) {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) => return (None, Err(e.into())),
    };
    let file_len = match file.metadata() {
        Ok(m) => m.len(),
        Err(e) => return (None, Err(e.into())),
    };
    extract_tiff_preview_from_reader(&mut file, file_len, tier)
}

/// Reader-based implementation for deterministic testing on synthetic TIFF/DNG buffers.
pub fn extract_tiff_preview_from_reader<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    tier: PreviewTier,
) -> (Option<RawPreviewIndex>, IrisResult<Vec<u8>>) {
    if file_len < 8 {
        return (
            None,
            Err(IrisError::TiffFastPath(
                "File too small for TIFF header".to_string(),
            )),
        );
    }

    let header_len = (file_len.min(TIFF_HEADER_READ_BYTES as u64)) as usize;
    let mut header_buf = vec![0u8; header_len];
    if let Err(e) = reader.seek(SeekFrom::Start(0)) {
        return (None, Err(e.into()));
    }
    if let Err(e) = reader.read_exact(&mut header_buf) {
        return (None, Err(e.into()));
    }

    let parsed = match parse_tiff_candidates(reader, &header_buf, file_len) {
        Ok(p) => p,
        Err(e) => return (None, Err(e)),
    };

    if parsed.candidates.is_empty() {
        return (
            None,
            Err(IrisError::TiffFastPath(
                "No embedded JPEG candidates found in TIFF IFDs".to_string(),
            )),
        );
    }

    let mut prefetched: HashMap<(u64, u32), Vec<u8>> = HashMap::new();
    let mut verified: Vec<VerifiedCandidate> = Vec::with_capacity(parsed.candidates.len());

    for (offset, len) in parsed.candidates {
        if let Some(vc) = probe_candidate_header(reader, &header_buf, offset, len, &mut prefetched)
        {
            verified.push(vc);
        }
    }

    if verified.is_empty() {
        return (
            None,
            Err(IrisError::TiffFastPath(
                "No valid JPEG previews verified by zune-jpeg headers".to_string(),
            )),
        );
    }

    // Small: lightest candidate with long edge >= 320 px (minimizes decode & I/O time).
    let small = verified
        .iter()
        .filter(|c| c.width.max(c.height) >= SMALL_MIN_LONG_EDGE)
        .min_by_key(|c| (c.len, (c.width as u64) * (c.height as u64)))
        .map(|c| (c.offset, c.len));

    // Full: highest-resolution candidate with long edge >= 800 px.
    let full = verified
        .iter()
        .filter(|c| c.width.max(c.height) >= FULL_MIN_LONG_EDGE)
        .max_by_key(|c| ((c.width as u64) * (c.height as u64), c.len))
        .map(|c| (c.offset, c.len));

    let index = RawPreviewIndex {
        small,
        full,
        orientation: parsed.orientation,
        source_label: "TIFF-FastPath",
    };

    let selected = match tier {
        PreviewTier::Thumbnail => index.small.or(index.full),
        PreviewTier::Full => index.full,
    };

    let Some((offset, len)) = selected else {
        return (
            Some(index),
            Err(IrisError::TiffFastPath(
                "Requested preview tier unavailable in TIFF index".to_string(),
            )),
        );
    };

    if let Some(bytes) = prefetched.remove(&(offset, len)) {
        return (Some(index), Ok(bytes));
    }

    let res = read_candidate_from_header_or_reader(reader, &header_buf, file_len, offset, len);
    (Some(index), res)
}

/// Extracts an embedded JPEG directly from a cached `RawPreviewIndex` using a single `seek + read_exact`.
pub fn read_preview_from_index(
    path: &Path,
    index: &RawPreviewIndex,
    tier: PreviewTier,
) -> IrisResult<Vec<u8>> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    read_preview_from_index_reader(&mut file, file_len, index, tier)
}

/// Reader-based single `seek + read_exact` extraction using a cached `RawPreviewIndex`.
pub fn read_preview_from_index_reader<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    index: &RawPreviewIndex,
    tier: PreviewTier,
) -> IrisResult<Vec<u8>> {
    let target = match tier {
        PreviewTier::Thumbnail => index.small.or(index.full),
        PreviewTier::Full => index.full,
    };

    let (offset, len) = target.ok_or_else(|| {
        IrisError::TiffFastPath("Requested preview tier not present in RawPreviewIndex".to_string())
    })?;

    read_exact_jpeg_slice(reader, file_len, offset, len)
}

struct ParsedTiffCandidates {
    orientation: u16,
    candidates: Vec<(u64, u32)>,
}

struct VerifiedCandidate {
    offset: u64,
    len: u32,
    width: u32,
    height: u32,
}

fn read_tiff_slice_at<R: Read + Seek>(
    reader: &mut R,
    header_buf: &[u8],
    file_len: u64,
    offset: u64,
    len: usize,
) -> Option<Vec<u8>> {
    let len_u64 = u64::try_from(len).ok()?;
    let end = offset.checked_add(len_u64)?;
    if end > file_len {
        return None;
    }
    if let Ok(off_usize) = usize::try_from(offset) {
        if let Some(buf_end) = off_usize.checked_add(len) {
            if buf_end <= header_buf.len() {
                return Some(header_buf[off_usize..buf_end].to_vec());
            }
        }
    }
    let mut buf = vec![0u8; len];
    reader.seek(SeekFrom::Start(offset)).ok()?;
    reader.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn read_ifd_block<R: Read + Seek>(
    reader: &mut R,
    header_buf: &[u8],
    file_len: u64,
    endian: Endian,
    ifd_offset: u32,
) -> Option<(usize, Vec<u8>, u32)> {
    let off_u64 = ifd_offset as u64;
    if off_u64 < 8 || off_u64.checked_add(2).is_none_or(|e| e > file_len) {
        return None;
    }

    // Fast path: IFD count + entries + next_ifd entirely within the initial 64 KB header buffer.
    let off_usize = ifd_offset as usize;
    if let Some(count_end) = off_usize.checked_add(2) {
        if count_end <= header_buf.len() {
            let entry_count = endian.u16(&header_buf[off_usize..count_end]) as usize;
            if entry_count > MAX_IFD_ENTRIES {
                return None;
            }
            let entries_bytes = entry_count.checked_mul(12)?;
            let entries_end = count_end.checked_add(entries_bytes)?;
            if entries_end <= header_buf.len() {
                let next_ifd = entries_end
                    .checked_add(4)
                    .filter(|&ne| ne <= header_buf.len())
                    .map(|ne| endian.u32(&header_buf[entries_end..ne]))
                    .unwrap_or(0);
                return Some((
                    entry_count,
                    header_buf[count_end..entries_end].to_vec(),
                    next_ifd,
                ));
            }
        }
    }

    // Slow path: IFD lies beyond the initial 64 KB header window (common on Leica Q2 DNGs).
    let mut count_buf = [0u8; 2];
    reader.seek(SeekFrom::Start(off_u64)).ok()?;
    reader.read_exact(&mut count_buf).ok()?;
    let entry_count = endian.u16(&count_buf) as usize;
    if entry_count > MAX_IFD_ENTRIES {
        return None;
    }
    let entries_bytes = entry_count.checked_mul(12)?;
    let entries_start = off_u64.checked_add(2)?;
    let entries_end = entries_start.checked_add(entries_bytes as u64)?;
    if entries_end > file_len {
        return None;
    }

    let has_next_ifd = entries_end.checked_add(4).is_some_and(|ne| ne <= file_len);
    let read_len = entries_bytes + if has_next_ifd { 4 } else { 0 };
    let mut block = vec![0u8; read_len];
    reader.read_exact(&mut block).ok()?;
    let next_ifd = if has_next_ifd {
        endian.u32(&block[entries_bytes..entries_bytes + 4])
    } else {
        0
    };
    block.truncate(entries_bytes);
    Some((entry_count, block, next_ifd))
}

fn parse_tiff_candidates<R: Read + Seek>(
    reader: &mut R,
    header_buf: &[u8],
    file_len: u64,
) -> IrisResult<ParsedTiffCandidates> {
    if header_buf.len() < 8 {
        return Err(IrisError::TiffFastPath(
            "Truncated TIFF header buffer".to_string(),
        ));
    }

    let endian = match &header_buf[0..2] {
        b"II" => Endian::Little,
        b"MM" => Endian::Big,
        _ => {
            return Err(IrisError::TiffFastPath(
                "Invalid TIFF byte-order marker".to_string(),
            ))
        }
    };

    let magic = endian.u16(&header_buf[2..4]);
    let valid_magic =
        magic == 42 || (endian == Endian::Little && (magic == 0x4F52 || magic == 0x0055));
    if !valid_magic {
        return Err(IrisError::TiffFastPath(format!(
            "Unsupported TIFF magic number: 0x{magic:04X}"
        )));
    }

    let ifd0_offset = endian.u32(&header_buf[4..8]);
    let mut orientation: u16 = 1;
    let mut candidates: Vec<(u64, u32)> = Vec::new();
    let mut seen_candidates: HashSet<(u64, u32)> = HashSet::new();
    let mut visited_ifds: HashSet<u32> = HashSet::new();
    let mut queue: VecDeque<u32> = VecDeque::new();
    queue.push_back(ifd0_offset);

    while visited_ifds.len() < MAX_IFD_VISITS {
        let Some(ifd_offset) = queue.pop_front() else {
            break;
        };
        if ifd_offset < 8 || !visited_ifds.insert(ifd_offset) {
            continue;
        }

        let Some((entry_count, entries_buf, next_ifd)) =
            read_ifd_block(reader, header_buf, file_len, endian, ifd_offset)
        else {
            continue;
        };

        let is_ifd0 = ifd_offset == ifd0_offset;
        let mut _new_subfile_type: Option<u32> = None;
        let mut compression: Option<u32> = None;
        let mut photometric: Option<u32> = None;
        let mut jpeg_offset: Option<u32> = None;
        let mut jpeg_len: Option<u32> = None;
        let mut strip_offset: Option<u32> = None;
        let mut strip_len: Option<u32> = None;
        let mut tile_offset: Option<u32> = None;
        let mut tile_len: Option<u32> = None;
        let mut jpg_from_raw: Option<(u32, u32)> = None;

        for idx in 0..entry_count {
            let e_off = idx * 12;
            let entry = &entries_buf[e_off..e_off + 12];
            let tag = endian.u16(&entry[0..2]);
            let field_type = endian.u16(&entry[2..4]);
            let count = endian.u32(&entry[4..8]);
            let val_bytes = &entry[8..12];

            match tag {
                TAG_NEW_SUBFILE_TYPE if count == 1 => {
                    _new_subfile_type = read_inline_uint(endian, field_type, val_bytes);
                }
                TAG_COMPRESSION if count == 1 => {
                    compression = read_inline_uint(endian, field_type, val_bytes);
                }
                TAG_PHOTOMETRIC if count == 1 => {
                    photometric = read_inline_uint(endian, field_type, val_bytes);
                }
                TAG_ORIENTATION if is_ifd0 && count == 1 => {
                    if let Some(v) = read_inline_uint(endian, field_type, val_bytes) {
                        if (1..=8).contains(&v) {
                            orientation = v as u16;
                        }
                    }
                }
                TAG_JPEG_OFFSET if count == 1 => {
                    jpeg_offset = read_inline_uint(endian, field_type, val_bytes);
                }
                TAG_JPEG_LENGTH if count == 1 => {
                    jpeg_len = read_inline_uint(endian, field_type, val_bytes);
                }
                TAG_STRIP_OFFSETS if count == 1 => {
                    strip_offset = read_inline_uint(endian, field_type, val_bytes);
                }
                TAG_STRIP_BYTE_COUNTS if count == 1 => {
                    strip_len = read_inline_uint(endian, field_type, val_bytes);
                }
                TAG_TILE_OFFSETS if count == 1 => {
                    tile_offset = read_inline_uint(endian, field_type, val_bytes);
                }
                TAG_TILE_BYTE_COUNTS if count == 1 => {
                    tile_len = read_inline_uint(endian, field_type, val_bytes);
                }
                TAG_JPG_FROM_RAW if (field_type == 1 || field_type == 7) && count > 4 => {
                    let off = endian.u32(val_bytes);
                    jpg_from_raw = Some((off, count));
                }
                TAG_SUB_IFDS => {
                    if count == 1 {
                        if let Some(sub_off) = read_inline_uint(endian, field_type, val_bytes) {
                            if sub_off >= 8 {
                                queue.push_back(sub_off);
                            }
                        }
                    } else if count > 1 && (field_type == 4 || field_type == 13) {
                        let arr_off = endian.u32(val_bytes) as u64;
                        let n = (count as usize).min(MAX_SUBIFDS_PER_TAG);
                        if let Some(bytes_needed) = n.checked_mul(4) {
                            if let Some(arr_bytes) = read_tiff_slice_at(
                                reader,
                                header_buf,
                                file_len,
                                arr_off,
                                bytes_needed,
                            ) {
                                for s_idx in 0..n {
                                    let s_off = endian.u32(&arr_bytes[s_idx * 4..s_idx * 4 + 4]);
                                    if s_off >= 8 {
                                        queue.push_back(s_off);
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if next_ifd >= 8 {
            queue.push_back(next_ifd);
        }

        // Ignore raw sensor CFA / LinearRaw IFDs to avoid probing Lossless JPEG sensor streams.
        let is_raw_sensor = matches!(
            photometric,
            Some(PHOTOMETRIC_CFA) | Some(PHOTOMETRIC_LINEAR_RAW)
        );
        if is_raw_sensor {
            continue;
        }

        let mut push_candidate = |offset: u32, len: u32| {
            if candidates.len() >= MAX_CANDIDATES {
                return;
            }
            let offset_u64 = offset as u64;
            let len_u64 = len as u64;
            if offset_u64 < 8
                || !(4..=MAX_TIFF_EMBEDDED_JPEG_BYTES).contains(&len_u64)
                || offset_u64
                    .checked_add(len_u64)
                    .is_none_or(|end| end > file_len)
            {
                return;
            }
            if seen_candidates.insert((offset_u64, len)) {
                candidates.push((offset_u64, len));
            }
        };

        if let (Some(off), Some(len)) = (jpeg_offset, jpeg_len) {
            push_candidate(off, len);
        }
        if compression != Some(1) {
            if let (Some(off), Some(len)) = (strip_offset, strip_len) {
                push_candidate(off, len);
            }
        }
        if matches!(compression, Some(6 | 7)) {
            if let (Some(off), Some(len)) = (tile_offset, tile_len) {
                push_candidate(off, len);
            }
        }
        if let Some((off, len)) = jpg_from_raw {
            push_candidate(off, len);
        }
    }

    Ok(ParsedTiffCandidates {
        orientation,
        candidates,
    })
}

fn read_inline_uint(endian: Endian, field_type: u16, val_bytes: &[u8]) -> Option<u32> {
    match field_type {
        1 => Some(val_bytes[0] as u32),
        3 => Some(endian.u16(&val_bytes[0..2]) as u32),
        4 | 13 => Some(endian.u32(val_bytes)),
        _ => None,
    }
}

fn probe_candidate_header<R: Read + Seek>(
    reader: &mut R,
    header_buf: &[u8],
    offset: u64,
    len: u32,
    prefetched: &mut HashMap<(u64, u32), Vec<u8>>,
) -> Option<VerifiedCandidate> {
    // Fast RAM path when the candidate (or its JPEG header) is already within the 64 KB buffer.
    if let Ok(off_usize) = usize::try_from(offset) {
        if off_usize + 4 <= header_buf.len() {
            let avail_end = off_usize.saturating_add(len as usize).min(header_buf.len());
            let slice = &header_buf[off_usize..avail_end];
            if !slice.starts_with(&JPEG_SOI) {
                return None;
            }
            if let Some((w, h)) = probe_jpeg_dimensions(slice) {
                return Some(VerifiedCandidate {
                    offset,
                    len,
                    width: w,
                    height: h,
                });
            }
            // If the candidate extends past header_buf and headers weren't complete yet, fall through.
            if off_usize.saturating_add(len as usize) <= header_buf.len() {
                return None;
            }
        }
    }

    if len <= SMALL_PREFETCH_MAX_BYTES {
        let mut buf = vec![0u8; len as usize];
        reader.seek(SeekFrom::Start(offset)).ok()?;
        reader.read_exact(&mut buf).ok()?;
        if !buf.starts_with(&JPEG_SOI) {
            return None;
        }
        let (w, h) = probe_jpeg_dimensions(&buf)?;
        prefetched.insert((offset, len), buf);
        return Some(VerifiedCandidate {
            offset,
            len,
            width: w,
            height: h,
        });
    }

    let probe_len = (len as usize).min(HEADER_PROBE_BYTES);
    let mut probe_buf = vec![0u8; probe_len];
    reader.seek(SeekFrom::Start(offset)).ok()?;
    reader.read_exact(&mut probe_buf).ok()?;
    if !probe_buf.starts_with(&JPEG_SOI) {
        return None;
    }

    if let Some((w, h)) = probe_jpeg_dimensions(&probe_buf) {
        return Some(VerifiedCandidate {
            offset,
            len,
            width: w,
            height: h,
        });
    }

    // Rare case: oversized APP metadata (> 64 KB) before SOF0.
    let mut full_buf = vec![0u8; len as usize];
    reader.seek(SeekFrom::Start(offset)).ok()?;
    reader.read_exact(&mut full_buf).ok()?;
    let (w, h) = probe_jpeg_dimensions(&full_buf)?;
    prefetched.insert((offset, len), full_buf);
    Some(VerifiedCandidate {
        offset,
        len,
        width: w,
        height: h,
    })
}

fn read_candidate_from_header_or_reader<R: Read + Seek>(
    reader: &mut R,
    header_buf: &[u8],
    file_len: u64,
    offset: u64,
    len: u32,
) -> IrisResult<Vec<u8>> {
    if let (Ok(off_usize), Ok(len_usize)) = (usize::try_from(offset), usize::try_from(len)) {
        if let Some(end) = off_usize.checked_add(len_usize) {
            if end <= header_buf.len() {
                let slice = &header_buf[off_usize..end];
                if slice.len() < 2 || slice[0..2] != JPEG_SOI {
                    return Err(IrisError::TiffFastPath(
                        "Embedded block does not start with JPEG SOI".to_string(),
                    ));
                }
                return Ok(slice.to_vec());
            }
        }
    }

    read_exact_jpeg_slice(reader, file_len, offset, len)
}

fn read_exact_jpeg_slice<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    offset: u64,
    len: u32,
) -> IrisResult<Vec<u8>> {
    let len_u64 = len as u64;
    if !(4..=MAX_TIFF_EMBEDDED_JPEG_BYTES).contains(&len_u64) {
        return Err(IrisError::TiffFastPath(format!(
            "Embedded JPEG length out of bounds: {len}"
        )));
    }
    let end = offset
        .checked_add(len_u64)
        .ok_or_else(|| IrisError::TiffFastPath("JPEG offset+length overflow".to_string()))?;
    if offset < 8 || end > file_len {
        return Err(IrisError::TiffFastPath(format!(
            "JPEG bounds out of range: offset={offset}, len={len}, file_len={file_len}"
        )));
    }

    let len_usize = usize::try_from(len)
        .map_err(|_| IrisError::TiffFastPath("JPEG length exceeds usize".to_string()))?;
    let mut buf = vec![0u8; len_usize];
    reader.seek(SeekFrom::Start(offset))?;
    reader.read_exact(&mut buf)?;
    if buf[0..2] != JPEG_SOI {
        return Err(IrisError::TiffFastPath(
            "Embedded block does not start with JPEG SOI marker (0xFF 0xD8)".to_string(),
        ));
    }
    Ok(buf)
}

/// Probes baseline/progressive JPEG dimensions without decoding pixel blocks.
pub(crate) fn probe_jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0..2] != JPEG_SOI {
        return None;
    }
    let mut decoder = JpegDecoder::new(bytes);
    decoder.decode_headers().ok()?;
    let info = decoder.info()?;
    if info.width == 0 || info.height == 0 {
        return None;
    }
    Some((info.width as u32, info.height as u32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;
    use image::ExtendedColorType;
    use std::io::Cursor;

    fn make_solid_jpeg(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
        let mut raw = Vec::with_capacity((w * h * 3) as usize);
        for _ in 0..(w * h) {
            raw.extend_from_slice(&rgb);
        }
        let mut out = Vec::new();
        let mut enc = JpegEncoder::new_with_quality(&mut out, 80);
        enc.encode(&raw, w, h, ExtendedColorType::Rgb8)
            .expect("encode test jpeg");
        out
    }

    fn write_u16(buf: &mut Vec<u8>, val: u16, be: bool) {
        if be {
            buf.extend_from_slice(&val.to_be_bytes());
        } else {
            buf.extend_from_slice(&val.to_le_bytes());
        }
    }

    fn write_u32(buf: &mut Vec<u8>, val: u32, be: bool) {
        if be {
            buf.extend_from_slice(&val.to_be_bytes());
        } else {
            buf.extend_from_slice(&val.to_le_bytes());
        }
    }

    fn write_ifd_entry(
        buf: &mut Vec<u8>,
        tag: u16,
        field_type: u16,
        count: u32,
        val_or_off: u32,
        be: bool,
    ) {
        write_u16(buf, tag, be);
        write_u16(buf, field_type, be);
        write_u32(buf, count, be);
        if field_type == 3 && count == 1 {
            write_u16(buf, val_or_off as u16, be);
            write_u16(buf, 0, be);
        } else {
            write_u32(buf, val_or_off, be);
        }
    }

    fn build_synthetic_dual_preview_tiff(
        be: bool,
        orientation: u16,
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let small_jpeg = make_solid_jpeg(400, 300, [40, 120, 200]);
        let full_jpeg = make_solid_jpeg(1200, 800, [210, 90, 50]);

        // Layout:
        // 0..8: TIFF header -> IFD0 at 8
        // IFD0 (3 entries: Orientation, SubIFDs count=2, next=IFD1): 8..48
        // SubIFDs array (2 * u32): 64..72
        // IFD1 (2 entries: 0x0201, 0x0202, next=0): 128..158
        // SubIFD0 (CFA sensor data - must be skipped!): 256..300
        // SubIFD1 (Full JPEG preview via StripOffsets/StripByteCounts): 384..440
        // Small JPEG placed inside 64 KB buffer at 1024..
        // Full JPEG placed beyond 64 KB buffer at 70_000..
        let ifd0_off: u32 = 8;
        let subifd_arr_off: u32 = 64;
        let ifd1_off: u32 = 128;
        let subifd_cfa_off: u32 = 256;
        let subifd_full_off: u32 = 384;
        let small_off: u32 = 1024;
        let full_off: u32 = 70_000;

        let total_len = full_off as usize + full_jpeg.len();
        let mut buf = vec![0u8; total_len];

        // Header
        buf[0..2].copy_from_slice(if be { b"MM" } else { b"II" });
        let mut hdr = Vec::new();
        write_u16(&mut hdr, 42, be);
        write_u32(&mut hdr, ifd0_off, be);
        buf[2..8].copy_from_slice(&hdr);

        // IFD0: Orientation, SubIFDs (count 2 -> arr at 64), next -> IFD1
        let mut ifd0 = Vec::new();
        write_u16(&mut ifd0, 2, be);
        write_ifd_entry(&mut ifd0, TAG_ORIENTATION, 3, 1, orientation as u32, be);
        write_ifd_entry(&mut ifd0, TAG_SUB_IFDS, 4, 2, subifd_arr_off, be);
        write_u32(&mut ifd0, ifd1_off, be);
        buf[ifd0_off as usize..ifd0_off as usize + ifd0.len()].copy_from_slice(&ifd0);

        // SubIFD array
        let mut sub_arr = Vec::new();
        write_u32(&mut sub_arr, subifd_cfa_off, be);
        write_u32(&mut sub_arr, subifd_full_off, be);
        buf[subifd_arr_off as usize..subifd_arr_off as usize + sub_arr.len()]
            .copy_from_slice(&sub_arr);

        // IFD1: small JPEG via 0x0201 / 0x0202
        let mut ifd1 = Vec::new();
        write_u16(&mut ifd1, 2, be);
        write_ifd_entry(&mut ifd1, TAG_JPEG_OFFSET, 4, 1, small_off, be);
        write_ifd_entry(
            &mut ifd1,
            TAG_JPEG_LENGTH,
            4,
            1,
            small_jpeg.len() as u32,
            be,
        );
        write_u32(&mut ifd1, 0, be);
        buf[ifd1_off as usize..ifd1_off as usize + ifd1.len()].copy_from_slice(&ifd1);

        // SubIFD0: CFA sensor IFD pointing to fake JPEG SOI (must be ignored because Photometric=32803)
        let cfa_dummy_off: u32 = 512;
        buf[cfa_dummy_off as usize..cfa_dummy_off as usize + 4]
            .copy_from_slice(&[0xFF, 0xD8, 0xFF, 0xC3]);
        let mut sub0 = Vec::new();
        write_u16(&mut sub0, 3, be);
        write_ifd_entry(&mut sub0, TAG_PHOTOMETRIC, 3, 1, PHOTOMETRIC_CFA, be);
        write_ifd_entry(&mut sub0, TAG_STRIP_OFFSETS, 4, 1, cfa_dummy_off, be);
        write_ifd_entry(&mut sub0, TAG_STRIP_BYTE_COUNTS, 4, 1, 64, be);
        write_u32(&mut sub0, 0, be);
        buf[subifd_cfa_off as usize..subifd_cfa_off as usize + sub0.len()].copy_from_slice(&sub0);

        // SubIFD1: Full JPEG preview via Compression=7 + StripOffsets/StripByteCounts
        let mut sub1 = Vec::new();
        write_u16(&mut sub1, 3, be);
        write_ifd_entry(&mut sub1, TAG_COMPRESSION, 3, 1, 7, be);
        write_ifd_entry(&mut sub1, TAG_STRIP_OFFSETS, 4, 1, full_off, be);
        write_ifd_entry(
            &mut sub1,
            TAG_STRIP_BYTE_COUNTS,
            4,
            1,
            full_jpeg.len() as u32,
            be,
        );
        write_u32(&mut sub1, 0, be);
        buf[subifd_full_off as usize..subifd_full_off as usize + sub1.len()].copy_from_slice(&sub1);

        buf[small_off as usize..small_off as usize + small_jpeg.len()].copy_from_slice(&small_jpeg);
        buf[full_off as usize..full_off as usize + full_jpeg.len()].copy_from_slice(&full_jpeg);

        (buf, small_jpeg, full_jpeg)
    }

    #[test]
    fn test_tiff_fastpath_dual_preview_little_and_big_endian() {
        for (be, orient) in [(false, 6u16), (true, 8u16)] {
            let (tiff_bytes, small_expected, full_expected) =
                build_synthetic_dual_preview_tiff(be, orient);
            let file_len = tiff_bytes.len() as u64;

            let mut cursor = Cursor::new(tiff_bytes.clone());
            let (idx_opt, thumb_res) =
                extract_tiff_preview_from_reader(&mut cursor, file_len, PreviewTier::Thumbnail);
            let idx = idx_opt.expect("RawPreviewIndex");
            assert_eq!(idx.orientation, orient);
            assert_eq!(idx.source_label, "TIFF-FastPath");
            assert!(idx.small.is_some());
            assert!(idx.full.is_some());
            assert_ne!(idx.small, idx.full);
            assert_eq!(thumb_res.expect("thumb bytes"), small_expected);

            // Second tier via cached RawPreviewIndex (single seek + read_exact)
            let mut cursor2 = Cursor::new(tiff_bytes);
            let full_bytes =
                read_preview_from_index_reader(&mut cursor2, file_len, &idx, PreviewTier::Full)
                    .expect("full bytes from index");
            assert_eq!(full_bytes, full_expected);
        }
    }

    #[test]
    fn test_tiff_fastpath_rejects_corrupt_and_lossless_headers() {
        let mut bad_magic = vec![0u8; 64];
        bad_magic[0..4].copy_from_slice(b"NOPE");
        let mut c1 = Cursor::new(bad_magic);
        let (idx1, res1) = extract_tiff_preview_from_reader(&mut c1, 64, PreviewTier::Thumbnail);
        assert!(idx1.is_none());
        assert!(res1.is_err());

        // Valid TIFF header, but pointing to Lossless JPEG SOF3 (not baseline/progressive)
        let mut buf = vec![0u8; 512];
        buf[0..2].copy_from_slice(b"II");
        buf[2..4].copy_from_slice(&42u16.to_le_bytes());
        buf[4..8].copy_from_slice(&8u32.to_le_bytes());
        let mut ifd = Vec::new();
        write_u16(&mut ifd, 2, false);
        write_ifd_entry(&mut ifd, TAG_JPEG_OFFSET, 4, 1, 128, false);
        write_ifd_entry(&mut ifd, TAG_JPEG_LENGTH, 4, 1, 32, false);
        write_u32(&mut ifd, 0, false);
        buf[8..8 + ifd.len()].copy_from_slice(&ifd);
        buf[128..140].copy_from_slice(&[
            0xFF, 0xD8, 0xFF, 0xC3, 0x00, 0x0B, 0x0E, 0x04, 0x00, 0x06, 0x00, 0x01,
        ]);

        let mut c2 = Cursor::new(buf);
        let (idx2, res2) = extract_tiff_preview_from_reader(&mut c2, 512, PreviewTier::Full);
        assert!(idx2.is_none());
        assert!(res2.is_err());
    }

    #[test]
    fn test_tiff_fastpath_parses_subifd_beyond_64kb_header() {
        let small_jpeg = make_solid_jpeg(400, 300, [40, 120, 200]);
        let full_jpeg = make_solid_jpeg(1200, 800, [210, 90, 50]);

        let ifd0_off: u32 = 8;
        let subifd_arr_off: u32 = 68_000;
        let subifd_small_off: u32 = 69_000;
        let subifd_full_off: u32 = 70_000;
        let small_off: u32 = 71_000;
        let full_off: u32 = small_off + small_jpeg.len() as u32 + 128;

        let total_len = full_off as usize + full_jpeg.len();
        let mut buf = vec![0u8; total_len];

        buf[0..2].copy_from_slice(b"II");
        buf[2..4].copy_from_slice(&42u16.to_le_bytes());
        buf[4..8].copy_from_slice(&ifd0_off.to_le_bytes());

        // IFD0 at 8 pointing to SubIFDs array beyond 64 KB
        let mut ifd0 = Vec::new();
        write_u16(&mut ifd0, 2, false);
        write_ifd_entry(&mut ifd0, TAG_ORIENTATION, 3, 1, 1, false);
        write_ifd_entry(&mut ifd0, TAG_SUB_IFDS, 4, 2, subifd_arr_off, false);
        write_u32(&mut ifd0, 0, false);
        buf[ifd0_off as usize..ifd0_off as usize + ifd0.len()].copy_from_slice(&ifd0);

        let mut sub_arr = Vec::new();
        write_u32(&mut sub_arr, subifd_small_off, false);
        write_u32(&mut sub_arr, subifd_full_off, false);
        buf[subifd_arr_off as usize..subifd_arr_off as usize + sub_arr.len()]
            .copy_from_slice(&sub_arr);

        let mut sub_small = Vec::new();
        write_u16(&mut sub_small, 3, false);
        write_ifd_entry(&mut sub_small, TAG_COMPRESSION, 3, 1, 7, false);
        write_ifd_entry(&mut sub_small, TAG_STRIP_OFFSETS, 4, 1, small_off, false);
        write_ifd_entry(
            &mut sub_small,
            TAG_STRIP_BYTE_COUNTS,
            4,
            1,
            small_jpeg.len() as u32,
            false,
        );
        write_u32(&mut sub_small, 0, false);
        buf[subifd_small_off as usize..subifd_small_off as usize + sub_small.len()]
            .copy_from_slice(&sub_small);

        let mut sub_full = Vec::new();
        write_u16(&mut sub_full, 3, false);
        write_ifd_entry(&mut sub_full, TAG_COMPRESSION, 3, 1, 7, false);
        write_ifd_entry(&mut sub_full, TAG_STRIP_OFFSETS, 4, 1, full_off, false);
        write_ifd_entry(
            &mut sub_full,
            TAG_STRIP_BYTE_COUNTS,
            4,
            1,
            full_jpeg.len() as u32,
            false,
        );
        write_u32(&mut sub_full, 0, false);
        buf[subifd_full_off as usize..subifd_full_off as usize + sub_full.len()]
            .copy_from_slice(&sub_full);

        buf[small_off as usize..small_off as usize + small_jpeg.len()].copy_from_slice(&small_jpeg);
        buf[full_off as usize..full_off as usize + full_jpeg.len()].copy_from_slice(&full_jpeg);

        let mut cursor = Cursor::new(buf);
        let (idx_opt, full_res) =
            extract_tiff_preview_from_reader(&mut cursor, total_len as u64, PreviewTier::Full);
        let idx = idx_opt.expect("RawPreviewIndex beyond 64 KB");
        assert!(idx.small.is_some());
        assert!(idx.full.is_some());
        assert_eq!(full_res.expect("full preview"), full_jpeg);
    }
}
