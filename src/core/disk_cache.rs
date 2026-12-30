use std::fmt::Write as FmtWrite;
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;
use sha2::{Digest, Sha256};

use crate::core::decoder::{checked_rgba_len, decode_jpeg_to_rgba};
use crate::core::types::{IrisError, IrisResult, PhotoAsset};

/// Maximum persistent disk thumbnail cache budget (512 MB).
pub const DEFAULT_DISK_CACHE_MAX_BYTES: u64 = 512 * 1024 * 1024;
const DISK_THUMB_JPEG_QUALITY: u8 = 82;
const EVICT_EVERY_N_WRITES: u64 = 50;
const MAX_CACHED_THUMB_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MTIME_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// Summary returned after clearing the persistent disk thumbnail cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ClearCacheStats {
    pub deleted_files: usize,
    pub freed_bytes: u64,
}

/// Persistent cross-platform disk cache storing EXIF-rotated 360px JPEG (q=82) thumbnails.
pub struct DiskThumbnailCache {
    dir: Option<PathBuf>,
    max_bytes: u64,
    write_count: AtomicU64,
    temp_seq: AtomicU64,
    eviction_running: Arc<AtomicBool>,
}

impl DiskThumbnailCache {
    /// Resolves the OS-specific persistent thumbnail cache directory:
    /// - Linux: `$XDG_CACHE_HOME/iris/thumbs` (fallback `$HOME/.cache/iris/thumbs`)
    /// - Windows: `%LOCALAPPDATA%\iris\cache\thumbs`
    pub fn default_cache_dir() -> Option<PathBuf> {
        #[cfg(target_os = "windows")]
        {
            let base = std::env::var_os("LOCALAPPDATA")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("USERPROFILE")
                        .filter(|v| !v.is_empty())
                        .map(|u| PathBuf::from(u).join("AppData").join("Local"))
                });
            return base.map(|b| b.join("iris").join("cache").join("thumbs"));
        }

        #[cfg(not(target_os = "windows"))]
        {
            let base = std::env::var_os("XDG_CACHE_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("HOME")
                        .filter(|v| !v.is_empty())
                        .map(|h| PathBuf::from(h).join(".cache"))
                });
            base.map(|b| b.join("iris").join("thumbs"))
        }
    }

    /// Creates a disk cache backed by the OS default directory and 512 MB budget.
    pub fn with_default_dir() -> Self {
        Self {
            dir: Self::default_cache_dir(),
            max_bytes: DEFAULT_DISK_CACHE_MAX_BYTES,
            write_count: AtomicU64::new(0),
            temp_seq: AtomicU64::new(1),
            eviction_running: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Creates a disk cache backed by an explicit directory and byte budget (useful for tests).
    pub fn with_dir(dir: PathBuf, max_bytes: u64) -> Self {
        Self {
            dir: Some(dir),
            max_bytes,
            write_count: AtomicU64::new(0),
            temp_seq: AtomicU64::new(1),
            eviction_running: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Returns the configured cache directory, if available.
    pub fn cache_dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// Builds the deterministic SHA-256 cache key for a `PhotoAsset`.
    pub fn cache_key_for_asset(asset: &PhotoAsset) -> Option<String> {
        let primary = asset.primary_path()?;
        Some(Self::build_cache_key(
            primary,
            asset.file_size_bytes,
            asset.modified_ts,
        ))
    }

    /// Builds a deterministic SHA-256 hex digest of `"<canonical_path>|<file_size_bytes>|<modified_ts>"`.
    pub fn build_cache_key(path: &Path, file_size_bytes: u64, modified_ts: i64) -> String {
        let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let raw_key = format!(
            "{}|{}|{}",
            canonical.to_string_lossy(),
            file_size_bytes,
            modified_ts
        );
        let digest = Sha256::digest(raw_key.as_bytes());
        let mut hex = String::with_capacity(64);
        for byte in digest {
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }

    /// Returns true if a valid cached thumbnail file exists on disk for `key`.
    pub fn contains_key(&self, key: &str) -> bool {
        let Some(path) = self.entry_path(key) else {
            return false;
        };
        fs::metadata(&path)
            .map(|m| (1..=MAX_CACHED_THUMB_FILE_BYTES).contains(&m.len()))
            .unwrap_or(false)
    }

    /// Loads and decodes a cached JPEG thumbnail into `(width, height, RGBA8)`.
    pub fn get_rgba(&self, key: &str) -> Option<(u32, u32, Arc<Vec<u8>>)> {
        let path = self.entry_path(key)?;
        let meta = fs::metadata(&path).ok()?;
        let len = meta.len();
        if len == 0 || len > MAX_CACHED_THUMB_FILE_BYTES {
            return None;
        }
        let bytes = fs::read(&path).ok()?;
        let (w, h, rgba) = decode_jpeg_to_rgba(&bytes).ok()?;

        // Refresh mtime lazily so LRU eviction reflects recent reads.
        if let Ok(mtime) = meta.modified() {
            if let Ok(age) = SystemTime::now().duration_since(mtime) {
                if age >= MTIME_REFRESH_INTERVAL {
                    if let Ok(file) = OpenOptions::new().write(true).open(&path) {
                        let _ = file.set_modified(SystemTime::now());
                    }
                }
            }
        }

        Some((w, h, Arc::new(rgba)))
    }

    /// Encodes an EXIF-rotated `RGBA8` thumbnail as JPEG q=82 and writes it atomically to disk.
    pub fn put_rgba(&self, key: &str, w: u32, h: u32, rgba: &[u8]) -> IrisResult<()> {
        let Some(final_path) = self.entry_path(key) else {
            return Err(IrisError::InvalidPath(
                "Disk thumbnail cache directory or key is invalid".to_string(),
            ));
        };
        let Some(dir) = final_path.parent() else {
            return Err(IrisError::InvalidPath(final_path.display().to_string()));
        };

        let expected_rgba = checked_rgba_len(w, h)?;
        if rgba.len() < expected_rgba {
            return Err(IrisError::Decode(format!(
                "Truncated RGBA buffer for disk cache ({w}x{h}: got {}, need {expected_rgba})",
                rgba.len()
            )));
        }

        let mut rgb = Vec::with_capacity((expected_rgba / 4) * 3);
        for px in rgba[..expected_rgba].as_chunks::<4>().0 {
            rgb.push(px[0]);
            rgb.push(px[1]);
            rgb.push(px[2]);
        }

        let mut jpeg_buf = Vec::with_capacity(24 * 1024);
        let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_buf, DISK_THUMB_JPEG_QUALITY);
        encoder
            .encode(&rgb, w, h, ExtendedColorType::Rgb8)
            .map_err(|e| IrisError::Decode(format!("Disk cache JPEG encode error: {e}")))?;

        if !dir.exists() {
            fs::create_dir_all(dir)?;
            #[cfg(unix)]
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }

        let seq = self.temp_seq.fetch_add(1, Ordering::Relaxed);
        let safe_stem = sanitize_key(key);
        let tmp_path = dir.join(format!(".tmp_{seq}_{safe_stem}.jpg"));
        {
            let write_res = fs::write(&tmp_path, &jpeg_buf);
            if let Err(e) = write_res {
                let _ = fs::remove_file(&tmp_path);
                return Err(e.into());
            }
        }

        if let Err(e) = fs::rename(&tmp_path, &final_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e.into());
        }

        let writes = self.write_count.fetch_add(1, Ordering::Relaxed) + 1;
        if writes.is_multiple_of(EVICT_EVERY_N_WRITES) {
            self.trigger_background_eviction();
        }

        Ok(())
    }

    /// Returns total disk space currently occupied by cached `.jpg` thumbnails.
    pub fn total_size_bytes(&self) -> u64 {
        let Some(dir) = self.dir.as_deref() else {
            return 0;
        };
        let Ok(rd) = fs::read_dir(dir) else {
            return 0;
        };
        let mut total = 0u64;
        for entry in rd.flatten() {
            let path = entry.path();
            if is_cached_jpg(&path) {
                if let Ok(meta) = entry.metadata() {
                    total = total.saturating_add(meta.len());
                }
            }
        }
        total
    }

    /// Removes all cached `.jpg` thumbnails (and leftover `.tmp*` files), returning freed stats.
    pub fn clear_all(&self) -> IrisResult<ClearCacheStats> {
        let Some(dir) = self.dir.as_deref() else {
            return Ok(ClearCacheStats::default());
        };
        let rd = match fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(ClearCacheStats::default()),
            Err(e) => return Err(e.into()),
        };

        let mut stats = ClearCacheStats::default();
        for entry_res in rd {
            let entry = match entry_res {
                Ok(e) => e,
                Err(_) => continue,
            };
            let path = entry.path();
            let is_jpg = is_cached_jpg(&path);
            let is_tmp = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(".tmp_"));
            if !is_jpg && !is_tmp {
                continue;
            }
            let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
            match fs::remove_file(&path) {
                Ok(()) => {
                    if is_jpg {
                        stats.deleted_files += 1;
                        stats.freed_bytes = stats.freed_bytes.saturating_add(len);
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }

        Ok(stats)
    }

    /// Enforces `max_bytes` using LRU eviction by file `mtime`, returning evicted file count.
    pub fn evict_if_needed(&self) -> IrisResult<usize> {
        let Some(dir) = self.dir.as_deref() else {
            return Ok(0);
        };
        evict_dir_lru(dir, self.max_bytes)
    }

    fn trigger_background_eviction(&self) {
        let Some(dir) = self.dir.clone() else {
            return;
        };
        if self
            .eviction_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let max_bytes = self.max_bytes;
        let flag = Arc::clone(&self.eviction_running);
        let _ = std::thread::Builder::new()
            .name("iris-disk-evict".to_string())
            .spawn(move || {
                let _ = evict_dir_lru(&dir, max_bytes);
                flag.store(false, Ordering::Release);
            });
    }

    fn entry_path(&self, key: &str) -> Option<PathBuf> {
        let dir = self.dir.as_deref()?;
        let safe = sanitize_key(key);
        if safe.is_empty() {
            return None;
        }
        Some(dir.join(format!("{safe}.jpg")))
    }
}

fn sanitize_key(key: &str) -> String {
    let trimmed = key.strip_suffix(".jpg").unwrap_or(key);
    trimmed
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect()
}

fn is_cached_jpg(path: &Path) -> bool {
    let is_tmp = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with('.'));
    !is_tmp
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("jpg"))
}

fn evict_dir_lru(dir: &Path, max_bytes: u64) -> IrisResult<usize> {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    };

    struct EntryMeta {
        path: PathBuf,
        len: u64,
        mtime: SystemTime,
    }

    let mut entries: Vec<EntryMeta> = Vec::new();
    let mut total_bytes: u64 = 0;

    for entry_res in rd {
        let Ok(entry) = entry_res else {
            continue;
        };
        let path = entry.path();
        if !is_cached_jpg(&path) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let len = meta.len();
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        total_bytes = total_bytes.saturating_add(len);
        entries.push(EntryMeta { path, len, mtime });
    }

    if total_bytes <= max_bytes {
        return Ok(0);
    }

    // Oldest mtime first.
    entries.sort_by_key(|e| e.mtime);

    let mut evicted = 0usize;
    for entry in entries {
        if total_bytes <= max_bytes {
            break;
        }
        match fs::remove_file(&entry.path) {
            Ok(()) => {
                total_bytes = total_bytes.saturating_sub(entry.len);
                evicted += 1;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                total_bytes = total_bytes.saturating_sub(entry.len);
            }
            Err(_) => {}
        }
    }

    Ok(evicted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("iris_disk_cache_{name}_{nanos}"));
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    fn make_rgba_pattern(w: u32, h: u32, seed: u8) -> Vec<u8> {
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                rgba.push(((x + seed as u32) % 256) as u8);
                rgba.push(((y + seed as u32 * 2) % 256) as u8);
                rgba.push((((x ^ y) + seed as u32) % 256) as u8);
                rgba.push(255);
            }
        }
        rgba
    }

    #[test]
    fn test_sha256_cache_key_determinism_and_uniqueness() {
        let dir = make_temp_dir("key_test");
        let file_a = dir.join("L1000001.DNG");
        fs::write(&file_a, b"dummy").expect("write");

        let k1 = DiskThumbnailCache::build_cache_key(&file_a, 80_000_000, 1_700_000_000);
        let k2 = DiskThumbnailCache::build_cache_key(&file_a, 80_000_000, 1_700_000_000);
        let k_size = DiskThumbnailCache::build_cache_key(&file_a, 80_000_001, 1_700_000_000);
        let k_mtime = DiskThumbnailCache::build_cache_key(&file_a, 80_000_000, 1_700_000_001);

        assert_eq!(k1.len(), 64);
        assert!(k1.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(k1, k2);
        assert_ne!(k1, k_size);
        assert_ne!(k1, k_mtime);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_disk_cache_put_get_eviction_and_clear_all() {
        let dir = make_temp_dir("put_get_evict");
        let cache_dir = dir.join("thumbs");
        let rgba = make_rgba_pattern(360, 240, 10);

        // First verify put/get JPEG q=82 roundtrip with generous budget
        let cache = DiskThumbnailCache::with_dir(cache_dir.clone(), 10 * 1024 * 1024);
        assert_eq!(cache.total_size_bytes(), 0);
        assert!(cache.get_rgba("missing_key").is_none());

        let key1 = "a".repeat(64);
        cache.put_rgba(&key1, 360, 240, &rgba).expect("put key1");
        let entry_size = cache.total_size_bytes();
        assert!(entry_size > 1_000 && entry_size < 100_000);

        let (gw, gh, decoded_rgba) = cache.get_rgba(&key1).expect("get key1");
        assert_eq!((gw, gh), (360, 240));
        assert_eq!(decoded_rgba.len(), 360 * 240 * 4);

        // Set explicit older mtime on key1, add key2 and key3, and enforce tight budget
        let p1 = cache_dir.join(format!("{key1}.jpg"));
        let t_old = UNIX_EPOCH + Duration::from_secs(1_000_000);
        OpenOptions::new()
            .write(true)
            .open(&p1)
            .expect("open p1")
            .set_modified(t_old)
            .expect("set mtime");

        let key2 = "b".repeat(64);
        cache
            .put_rgba(&key2, 360, 240, &make_rgba_pattern(360, 240, 77))
            .expect("put key2");
        let p2 = cache_dir.join(format!("{key2}.jpg"));
        OpenOptions::new()
            .write(true)
            .open(&p2)
            .expect("open p2")
            .set_modified(UNIX_EPOCH + Duration::from_secs(2_000_000))
            .expect("set mtime p2");

        let size2 = fs::metadata(&p2).expect("meta p2").len();
        let tight_budget = size2 + 128;
        assert!(entry_size + size2 > tight_budget);
        let tight_cache = DiskThumbnailCache::with_dir(cache_dir.clone(), tight_budget);
        let evicted = tight_cache.evict_if_needed().expect("evict");
        assert!(evicted >= 1);
        assert!(tight_cache.total_size_bytes() <= tight_budget);
        // Oldest mtime (key1) must have been evicted before key2
        assert!(!p1.exists());
        assert!(p2.exists());

        // clear_all must delete remaining files and report freed_bytes
        let total_before_clear = tight_cache.total_size_bytes();
        assert!(total_before_clear > 0);
        let stats = tight_cache.clear_all().expect("clear_all");
        assert_eq!(stats.deleted_files, 1);
        assert_eq!(stats.freed_bytes, total_before_clear);
        assert_eq!(tight_cache.total_size_bytes(), 0);

        let empty_stats = tight_cache.clear_all().expect("clear empty");
        assert_eq!(empty_stats, ClearCacheStats::default());

        let _ = fs::remove_dir_all(&dir);
    }
}
