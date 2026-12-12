use std::collections::{BinaryHeap, HashMap};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use lru::LruCache;

use crate::core::decoder::{
    decode_full_preview_with_index, decode_thumbnail_with_index, scale_thumbnail_from_decoded,
};
use crate::core::disk_cache::{ClearCacheStats, DiskThumbnailCache};
use crate::core::types::{
    DecodedImage, ExifInfo, IrisResult, PhotoAsset, RawPreviewIndex, RgbHistogram,
};

pub const DEFAULT_FULL_CACHE_BYTES: usize = 768 * 1024 * 1024; // 768 MB
pub const DEFAULT_THUMB_CACHE_BYTES: usize = 128 * 1024 * 1024; // 128 MB
const PREFETCH_DEBOUNCE_MS: u64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CacheTier {
    FullPreview,
    Thumbnail(u32),
}

struct ByteBudgetLru {
    map: LruCache<(usize, CacheTier), Arc<DecodedImage>>,
    current_bytes: usize,
    max_bytes: usize,
}

impl ByteBudgetLru {
    fn new(max_bytes: usize) -> Self {
        // Capacity is bounded by byte budget; 4096 is a safe upper slot cap.
        let cap = NonZeroUsize::new(4096).unwrap_or(NonZeroUsize::MIN);
        Self {
            map: LruCache::new(cap),
            current_bytes: 0,
            max_bytes,
        }
    }

    fn get(&mut self, key: &(usize, CacheTier)) -> Option<Arc<DecodedImage>> {
        self.map.get(key).cloned()
    }

    fn insert(&mut self, key: (usize, CacheTier), value: Arc<DecodedImage>) {
        let item_bytes = value.byte_size();
        if item_bytes > self.max_bytes {
            return;
        }

        if let Some(prev) = self.map.pop(&key) {
            self.current_bytes = self.current_bytes.saturating_sub(prev.byte_size());
        }

        while self.current_bytes + item_bytes > self.max_bytes {
            if let Some((_, evicted)) = self.map.pop_lru() {
                self.current_bytes = self.current_bytes.saturating_sub(evicted.byte_size());
            } else {
                break;
            }
        }

        self.current_bytes = self.current_bytes.saturating_add(item_bytes);
        self.map.put(key, value);
    }

    fn len(&self) -> usize {
        self.map.len()
    }

    fn clear(&mut self) {
        self.map.clear();
        self.current_bytes = 0;
    }
}

#[derive(Clone)]
struct DecodeJob {
    priority: u8,
    epoch: u64,
    asset: PhotoAsset,
    tier: CacheTier,
}

impl PartialEq for DecodeJob {
    fn eq(&self, other: &Self) -> bool {
        self.priority == other.priority
            && self.epoch == other.epoch
            && self.asset.id == other.asset.id
    }
}

impl Eq for DecodeJob {}

impl PartialOrd for DecodeJob {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DecodeJob {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Higher priority first, then newer epoch
        self.priority
            .cmp(&other.priority)
            .then_with(|| self.epoch.cmp(&other.epoch))
    }
}

struct JobQueueState {
    heap: BinaryHeap<DecodeJob>,
    shutdown: bool,
}

/// Multi-threaded LRU cache with predictive pre-fetching, epoch-based cancellation,
/// `RawPreviewIndex` offset tracking, and persistent disk thumbnail caching.
pub struct ImageCacheManager {
    full_cache: Arc<Mutex<ByteBudgetLru>>,
    thumb_cache: Arc<Mutex<ByteBudgetLru>>,
    raw_indices: Arc<RwLock<HashMap<usize, RawPreviewIndex>>>,
    disk_cache: Arc<DiskThumbnailCache>,
    request_epoch: Arc<AtomicU64>,
    extended_metadata_enabled: Arc<AtomicBool>,
    queue: Arc<(Mutex<JobQueueState>, Condvar)>,
    workers: Vec<JoinHandle<()>>,
}

/// Backward-compatible alias used across core and UI modules.
pub type ImageCache = ImageCacheManager;

impl ImageCacheManager {
    /// Creates a new `ImageCacheManager` with configurable byte budgets and worker threads.
    pub fn new(full_budget_bytes: usize, thumb_budget_bytes: usize, num_workers: usize) -> Self {
        Self::with_disk_cache(
            full_budget_bytes,
            thumb_budget_bytes,
            num_workers,
            Arc::new(DiskThumbnailCache::with_default_dir()),
        )
    }

    /// Creates a new `ImageCacheManager` backed by an explicit `DiskThumbnailCache`.
    pub fn with_disk_cache(
        full_budget_bytes: usize,
        thumb_budget_bytes: usize,
        num_workers: usize,
        disk_cache: Arc<DiskThumbnailCache>,
    ) -> Self {
        let full_cache = Arc::new(Mutex::new(ByteBudgetLru::new(full_budget_bytes)));
        let thumb_cache = Arc::new(Mutex::new(ByteBudgetLru::new(thumb_budget_bytes)));
        let raw_indices = Arc::new(RwLock::new(HashMap::new()));
        let request_epoch = Arc::new(AtomicU64::new(0));
        let extended_metadata_enabled = Arc::new(AtomicBool::new(false));
        let queue = Arc::new((
            Mutex::new(JobQueueState {
                heap: BinaryHeap::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));

        let worker_count = num_workers.max(1);
        let mut workers = Vec::with_capacity(worker_count);

        for _ in 0..worker_count {
            let full_c = Arc::clone(&full_cache);
            let thumb_c = Arc::clone(&thumb_cache);
            let indices_ref = Arc::clone(&raw_indices);
            let disk_ref = Arc::clone(&disk_cache);
            let epoch_ref = Arc::clone(&request_epoch);
            let queue_ref = Arc::clone(&queue);

            let handle = thread::spawn(move || loop {
                let job = {
                    let (lock, cvar) = &*queue_ref;
                    let Ok(mut state) = lock.lock() else {
                        return;
                    };
                    while state.heap.is_empty() && !state.shutdown {
                        state = match cvar.wait(state) {
                            Ok(s) => s,
                            Err(_) => return,
                        };
                    }
                    if state.shutdown {
                        return;
                    }
                    state.heap.pop()
                };

                let Some(job) = job else {
                    continue;
                };

                // 30 ms debounce before prefetching so rapid scrubbing skips stale decodes
                if job.epoch < epoch_ref.load(Ordering::Acquire) {
                    continue;
                }
                thread::sleep(Duration::from_millis(PREFETCH_DEBOUNCE_MS));

                // Cancel obsolete pre-fetch jobs immediately during fast scrolling
                let current_epoch = epoch_ref.load(Ordering::Acquire);
                if job.epoch < current_epoch {
                    continue;
                }

                let key = (job.asset.id, job.tier);
                let already_cached = match job.tier {
                    CacheTier::FullPreview => full_c
                        .lock()
                        .map(|mut c| c.get(&key).is_some())
                        .unwrap_or(false),
                    CacheTier::Thumbnail(_) => thumb_c
                        .lock()
                        .map(|mut c| c.get(&key).is_some())
                        .unwrap_or(false),
                };
                if already_cached {
                    continue;
                }

                let cached_index = indices_ref
                    .read()
                    .ok()
                    .and_then(|m| m.get(&job.asset.id).copied());

                let job_epoch = job.epoch;
                let epoch_check = || epoch_ref.load(Ordering::Acquire) != job_epoch;
                match job.tier {
                    // Prefetch always skips heavy histogram & raw fallback EXIF
                    CacheTier::FullPreview => {
                        if let Ok((img, new_idx)) = decode_full_preview_with_index(
                            &job.asset,
                            false,
                            cached_index.as_ref(),
                            &epoch_check,
                        ) {
                            if let Some(idx) = new_idx {
                                if let Ok(mut w) = indices_ref.write() {
                                    w.insert(job.asset.id, idx);
                                }
                            }
                            if job.epoch >= epoch_ref.load(Ordering::Acquire) {
                                if let Ok(mut c) = full_c.lock() {
                                    c.insert(key, Arc::new(img));
                                }
                            }
                        }
                    }
                    CacheTier::Thumbnail(edge) => {
                        if let Some(disk_key) = DiskThumbnailCache::cache_key_for_asset(&job.asset)
                        {
                            if let Some((w, h, rgba)) = disk_ref.get_rgba(&disk_key) {
                                if job.epoch >= epoch_ref.load(Ordering::Acquire) {
                                    let arc_img = Arc::new(DecodedImage {
                                        width: w,
                                        height: h,
                                        rgba_bytes: rgba,
                                        exif: ExifInfo::default(),
                                        histogram: RgbHistogram::default(),
                                        source_label: "DiskCache".to_string(),
                                        is_extended_metadata_ready: false,
                                    });
                                    if let Ok(mut c) = thumb_c.lock() {
                                        c.insert(key, arc_img);
                                    }
                                }
                                continue;
                            }
                        }

                        if let Ok((img, new_idx)) = decode_thumbnail_with_index(
                            &job.asset,
                            edge,
                            cached_index.as_ref(),
                            &epoch_check,
                        ) {
                            if let Some(idx) = new_idx {
                                if let Ok(mut w) = indices_ref.write() {
                                    w.insert(job.asset.id, idx);
                                }
                            }
                            if job.epoch >= epoch_ref.load(Ordering::Acquire) {
                                let arc_img = Arc::new(img);
                                if let Ok(mut c) = thumb_c.lock() {
                                    c.insert(key, Arc::clone(&arc_img));
                                }
                                if let Some(disk_key) =
                                    DiskThumbnailCache::cache_key_for_asset(&job.asset)
                                {
                                    let disk_c = Arc::clone(&disk_ref);
                                    let ep_c = Arc::clone(&epoch_ref);
                                    rayon::spawn(move || {
                                        if ep_c.load(Ordering::Acquire) == job_epoch {
                                            let _ = disk_c.put_rgba(
                                                &disk_key,
                                                arc_img.width,
                                                arc_img.height,
                                                &arc_img.rgba_bytes,
                                            );
                                        }
                                    });
                                }
                            }
                        }
                    }
                }
            });

            workers.push(handle);
        }

        Self {
            full_cache,
            thumb_cache,
            raw_indices,
            disk_cache,
            request_epoch,
            extended_metadata_enabled,
            queue,
            workers,
        }
    }

    /// Configures whether active single-view decodes should compute RGB histogram and slow RAW EXIF.
    pub fn set_extended_metadata_enabled(&self, enabled: bool) {
        self.extended_metadata_enabled
            .store(enabled, Ordering::Release);
    }

    /// Returns whether extended metadata/histogram computation is currently enabled.
    pub fn extended_metadata_enabled(&self) -> bool {
        self.extended_metadata_enabled.load(Ordering::Acquire)
    }

    /// Creates an `ImageCacheManager` with default budgets (768 MB full, 128 MB thumb, 512 MB disk).
    pub fn with_defaults() -> Self {
        let cpus = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 6);
        Self::new(DEFAULT_FULL_CACHE_BYTES, DEFAULT_THUMB_CACHE_BYTES, cpus)
    }

    /// Returns a reference to the persistent disk thumbnail cache.
    pub fn disk_cache(&self) -> &Arc<DiskThumbnailCache> {
        &self.disk_cache
    }

    /// Looks up a cached `RawPreviewIndex` for `asset_id`.
    pub fn get_raw_index(&self, asset_id: usize) -> Option<RawPreviewIndex> {
        self.raw_indices
            .read()
            .ok()
            .and_then(|m| m.get(&asset_id).copied())
    }

    /// Stores a discovered `RawPreviewIndex` for `asset_id`.
    pub fn insert_raw_index(&self, asset_id: usize, index: RawPreviewIndex) {
        if let Ok(mut m) = self.raw_indices.write() {
            m.insert(asset_id, index);
        }
    }

    /// Looks up a thumbnail on `DiskThumbnailCache` (must be called off the GTK main thread),
    /// populating the RAM thumbnail LRU on hit.
    pub fn get_disk_thumbnail(
        &self,
        asset: &PhotoAsset,
        max_edge: u32,
    ) -> Option<Arc<DecodedImage>> {
        let key = DiskThumbnailCache::cache_key_for_asset(asset)?;
        let (w, h, rgba) = self.disk_cache.get_rgba(&key)?;
        let img = Arc::new(DecodedImage {
            width: w,
            height: h,
            rgba_bytes: rgba,
            exif: ExifInfo::default(),
            histogram: RgbHistogram::default(),
            source_label: "DiskCache".to_string(),
            is_extended_metadata_ready: false,
        });
        self.insert_thumbnail(asset.id, max_edge, Arc::clone(&img));
        Some(img)
    }

    /// Persists a decoded thumbnail to `DiskThumbnailCache` asynchronously in the background.
    pub fn save_disk_thumbnail_async(
        &self,
        asset: &PhotoAsset,
        decoded: &Arc<DecodedImage>,
        expected_epoch: u64,
    ) {
        let Some(key) = DiskThumbnailCache::cache_key_for_asset(asset) else {
            return;
        };
        let disk_cache = Arc::clone(&self.disk_cache);
        let epoch_ref = Arc::clone(&self.request_epoch);
        let img = Arc::clone(decoded);
        rayon::spawn(move || {
            if epoch_ref.load(Ordering::Acquire) != expected_epoch {
                return;
            }
            let _ = disk_cache.put_rgba(&key, img.width, img.height, &img.rgba_bytes);
        });
    }

    /// Returns a cached full preview if present, or decodes synchronously and caches it.
    pub fn get_or_decode_full(&self, asset: &PhotoAsset) -> IrisResult<Arc<DecodedImage>> {
        let key = (asset.id, CacheTier::FullPreview);
        if let Ok(mut c) = self.full_cache.lock() {
            if let Some(hit) = c.get(&key) {
                return Ok(hit);
            }
        }

        let cached_index = self.get_raw_index(asset.id);
        let (decoded_img, new_idx) = decode_full_preview_with_index(
            asset,
            self.extended_metadata_enabled(),
            cached_index.as_ref(),
            &|| false,
        )?;
        if let Some(idx) = new_idx {
            self.insert_raw_index(asset.id, idx);
        }
        let decoded = Arc::new(decoded_img);
        if let Ok(mut c) = self.full_cache.lock() {
            c.insert(key, Arc::clone(&decoded));
        }
        Ok(decoded)
    }

    /// Checks whether a full preview is currently cached without triggering decode.
    pub fn peek_full(&self, asset_id: usize) -> Option<Arc<DecodedImage>> {
        self.full_cache
            .lock()
            .ok()
            .and_then(|mut c| c.get(&(asset_id, CacheTier::FullPreview)))
    }

    /// Checks whether a thumbnail is currently cached in RAM, or scales it in memory from a
    /// cached full preview if available (avoiding disk I/O).
    pub fn peek_or_scale_thumbnail(
        &self,
        asset_id: usize,
        max_edge: u32,
    ) -> Option<Arc<DecodedImage>> {
        if let Some(hit) = self.peek_thumbnail(asset_id, max_edge) {
            return Some(hit);
        }
        let full = self.peek_full(asset_id)?;
        let scaled = scale_thumbnail_from_decoded(&full, max_edge).ok()?;
        let arc_scaled = Arc::new(scaled);
        self.insert_thumbnail(asset_id, max_edge, Arc::clone(&arc_scaled));
        Some(arc_scaled)
    }

    /// Checks whether a thumbnail is currently cached in RAM.
    pub fn peek_thumbnail(&self, asset_id: usize, max_edge: u32) -> Option<Arc<DecodedImage>> {
        self.thumb_cache
            .lock()
            .ok()
            .and_then(|mut c| c.get(&(asset_id, CacheTier::Thumbnail(max_edge))))
    }

    /// Inserts a decoded thumbnail into the RAM thumbnail cache.
    pub fn insert_thumbnail(&self, asset_id: usize, max_edge: u32, img: Arc<DecodedImage>) {
        if let Ok(mut c) = self.thumb_cache.lock() {
            c.insert((asset_id, CacheTier::Thumbnail(max_edge)), img);
        }
    }

    /// Inserts a decoded full preview into the RAM cache.
    pub fn insert_full(&self, asset_id: usize, img: Arc<DecodedImage>) {
        if let Ok(mut c) = self.full_cache.lock() {
            c.insert((asset_id, CacheTier::FullPreview), img);
        }
    }

    /// Returns the current request epoch.
    pub fn current_epoch(&self) -> u64 {
        self.request_epoch.load(Ordering::Acquire)
    }

    /// Increments the request epoch to cancel obsolete background jobs and returns the new epoch.
    pub fn advance_epoch(&self) -> u64 {
        self.request_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Cancels pending jobs and clears RAM caches (`FullPreview`, `Thumbnail`, and `RawPreviewIndex`).
    pub fn clear(&self) {
        self.advance_epoch();
        if let Ok(mut state) = self.queue.0.lock() {
            state.heap.clear();
        }
        if let Ok(mut c) = self.full_cache.lock() {
            c.clear();
        }
        if let Ok(mut c) = self.thumb_cache.lock() {
            c.clear();
        }
        if let Ok(mut idx) = self.raw_indices.write() {
            idx.clear();
        }
    }

    /// Increments `request_epoch`, clears both RAM LRU caches (`FullPreview` + `Thumbnail`),
    /// clears `RawPreviewIndex` map, and removes all persisted disk thumbnails.
    pub fn clear_all_caches(&self) -> IrisResult<ClearCacheStats> {
        self.clear();
        self.disk_cache.clear_all()
    }

    /// Advances the request epoch (cancelling stale queued jobs) and schedules
    /// predictive pre-fetching for `N+1, N+2, N+3, N-1, N-2` in decreasing priority.
    pub fn prefetch_around(&self, assets: &[PhotoAsset], current_idx: usize) {
        let new_epoch = self.request_epoch.fetch_add(1, Ordering::AcqRel) + 1;

        let offsets: &[(isize, u8)] = &[(1, 100), (2, 80), (3, 60), (-1, 50), (-2, 30)];

        let (lock, cvar) = &*self.queue;
        if let Ok(mut state) = lock.lock() {
            for &(offset, priority) in offsets {
                let target = current_idx as isize + offset;
                if target >= 0 && (target as usize) < assets.len() {
                    let asset = assets[target as usize].clone();
                    state.heap.push(DecodeJob {
                        priority,
                        epoch: new_epoch,
                        asset,
                        tier: CacheTier::FullPreview,
                    });
                }
            }
            cvar.notify_all();
        }
    }

    /// Returns `(full_count, full_bytes, thumb_count, thumb_bytes)`.
    pub fn stats(&self) -> (usize, usize, usize, usize) {
        let (fc, fb) = self
            .full_cache
            .lock()
            .map(|c| (c.len(), c.current_bytes))
            .unwrap_or((0, 0));
        let (tc, tb) = self
            .thumb_cache
            .lock()
            .map(|c| (c.len(), c.current_bytes))
            .unwrap_or((0, 0));
        (fc, fb, tc, tb)
    }
}

impl Drop for ImageCacheManager {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut state) = lock.lock() {
            state.shutdown = true;
            cvar.notify_all();
        }
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("iris_cache_mgr_{name}_{nanos}"));
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    fn make_dummy_decoded(w: u32, h: u32) -> Arc<DecodedImage> {
        Arc::new(DecodedImage {
            width: w,
            height: h,
            rgba_bytes: Arc::new(vec![128u8; (w * h * 4) as usize]),
            exif: ExifInfo::default(),
            histogram: RgbHistogram::default(),
            source_label: "Test".to_string(),
            is_extended_metadata_ready: false,
        })
    }

    #[test]
    fn test_image_cache_manager_clear_all_caches() {
        let dir = make_temp_dir("clear_all");
        let disk_dir = dir.join("thumbs");
        let disk_cache = Arc::new(DiskThumbnailCache::with_dir(disk_dir, 64 * 1024 * 1024));
        let mgr = ImageCacheManager::with_disk_cache(
            16 * 1024 * 1024,
            8 * 1024 * 1024,
            1,
            Arc::clone(&disk_cache),
        );

        let full = make_dummy_decoded(800, 600);
        let thumb = make_dummy_decoded(360, 270);
        mgr.insert_full(42, Arc::clone(&full));
        mgr.insert_thumbnail(42, 360, Arc::clone(&thumb));
        mgr.insert_raw_index(
            42,
            RawPreviewIndex {
                small: Some((128, 4096)),
                full: Some((8192, 65536)),
                orientation: 6,
                source_label: "TIFF-FastPath",
            },
        );
        disk_cache
            .put_rgba(&"c".repeat(64), 360, 270, &thumb.rgba_bytes)
            .expect("put disk thumb");

        assert!(mgr.peek_full(42).is_some());
        assert!(mgr.peek_thumbnail(42, 360).is_some());
        assert!(mgr.get_raw_index(42).is_some());
        assert!(disk_cache.total_size_bytes() > 0);

        let epoch_before = mgr.current_epoch();
        let stats = mgr.clear_all_caches().expect("clear_all_caches");

        assert!(mgr.current_epoch() > epoch_before);
        assert!(mgr.peek_full(42).is_none());
        assert!(mgr.peek_thumbnail(42, 360).is_none());
        assert!(mgr.get_raw_index(42).is_none());
        assert_eq!(stats.deleted_files, 1);
        assert!(stats.freed_bytes > 0);
        assert_eq!(disk_cache.total_size_bytes(), 0);

        let _ = fs::remove_dir_all(&dir);
    }
}
