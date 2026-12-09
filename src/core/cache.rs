use std::collections::BinaryHeap;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use lru::LruCache;

use crate::core::decoder::{
    decode_full_preview_with_options, decode_thumbnail_cancellable, scale_thumbnail_from_decoded,
};
use crate::core::types::{DecodedImage, IrisResult, PhotoAsset};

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

/// Multi-threaded LRU cache with predictive pre-fetching and epoch-based cancellation.
pub struct ImageCache {
    full_cache: Arc<Mutex<ByteBudgetLru>>,
    thumb_cache: Arc<Mutex<ByteBudgetLru>>,
    request_epoch: Arc<AtomicU64>,
    extended_metadata_enabled: Arc<AtomicBool>,
    queue: Arc<(Mutex<JobQueueState>, Condvar)>,
    workers: Vec<JoinHandle<()>>,
}

impl ImageCache {
    /// Creates a new `ImageCache` with configurable byte budgets and worker threads.
    pub fn new(full_budget_bytes: usize, thumb_budget_bytes: usize, num_workers: usize) -> Self {
        let full_cache = Arc::new(Mutex::new(ByteBudgetLru::new(full_budget_bytes)));
        let thumb_cache = Arc::new(Mutex::new(ByteBudgetLru::new(thumb_budget_bytes)));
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

                let job_epoch = job.epoch;
                let epoch_check = || epoch_ref.load(Ordering::Acquire) != job_epoch;
                let decoded = match job.tier {
                    // Prefetch always skips heavy histogram & raw fallback EXIF
                    CacheTier::FullPreview => {
                        decode_full_preview_with_options(&job.asset, false, &epoch_check)
                    }
                    CacheTier::Thumbnail(edge) => {
                        decode_thumbnail_cancellable(&job.asset, edge, &epoch_check)
                    }
                };

                // Re-check epoch after decode before inserting
                if job.epoch < epoch_ref.load(Ordering::Acquire) {
                    continue;
                }

                if let Ok(img) = decoded {
                    let arc_img = Arc::new(img);
                    match job.tier {
                        CacheTier::FullPreview => {
                            if let Ok(mut c) = full_c.lock() {
                                c.insert(key, arc_img);
                            }
                        }
                        CacheTier::Thumbnail(_) => {
                            if let Ok(mut c) = thumb_c.lock() {
                                c.insert(key, arc_img);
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

    /// Creates an `ImageCache` with default budgets (768 MB full, 128 MB thumb).
    pub fn with_defaults() -> Self {
        let cpus = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 6);
        Self::new(DEFAULT_FULL_CACHE_BYTES, DEFAULT_THUMB_CACHE_BYTES, cpus)
    }

    /// Returns a cached full preview if present, or decodes synchronously and caches it.
    pub fn get_or_decode_full(&self, asset: &PhotoAsset) -> IrisResult<Arc<DecodedImage>> {
        let key = (asset.id, CacheTier::FullPreview);
        if let Ok(mut c) = self.full_cache.lock() {
            if let Some(hit) = c.get(&key) {
                return Ok(hit);
            }
        }

        let decoded = Arc::new(decode_full_preview_with_options(
            asset,
            self.extended_metadata_enabled(),
            &|| false,
        )?);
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

    /// Checks whether a thumbnail is currently cached, or scales it in memory from a cached
    /// full preview if available (avoiding disk I/O).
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

    /// Checks whether a thumbnail is currently cached.
    pub fn peek_thumbnail(&self, asset_id: usize, max_edge: u32) -> Option<Arc<DecodedImage>> {
        self.thumb_cache
            .lock()
            .ok()
            .and_then(|mut c| c.get(&(asset_id, CacheTier::Thumbnail(max_edge))))
    }

    /// Inserts a decoded thumbnail into the thumbnail cache.
    pub fn insert_thumbnail(&self, asset_id: usize, max_edge: u32, img: Arc<DecodedImage>) {
        if let Ok(mut c) = self.thumb_cache.lock() {
            c.insert((asset_id, CacheTier::Thumbnail(max_edge)), img);
        }
    }

    /// Inserts a decoded full preview into the cache.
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

    /// Cancels pending jobs and clears both full-preview and thumbnail caches.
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

impl Drop for ImageCache {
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
