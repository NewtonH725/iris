use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::core::cache::ImageCache;
use crate::core::decoder::{decode_thumbnail_with_index, SHARED_THUMB_DECODE_EDGE};
use crate::core::disk_cache::DiskThumbnailCache;
use crate::core::types::{DecodedImage, IrisError, PhotoAsset};

/// Maximum queued thumbnail requests kept in the LIFO viewport buffer.
const MAX_PENDING_THUMB_JOBS: usize = 96;

#[derive(Debug, Clone)]
pub struct ThumbResult {
    pub asset_id: usize,
    pub epoch: u64,
    pub decoded: Option<Arc<DecodedImage>>,
}

struct ThumbSubscriber {
    cancel: Arc<AtomicBool>,
    tx: async_channel::Sender<ThumbResult>,
}

struct ThumbRequest {
    asset: PhotoAsset,
    max_edge: u32,
    epoch: u64,
    cache_only: bool,
    subscribers: Vec<ThumbSubscriber>,
}

impl ThumbRequest {
    fn all_cancelled(&self) -> bool {
        self.subscribers
            .iter()
            .all(|sub| sub.cancel.load(Ordering::Relaxed))
    }

    fn notify_all(&self, decoded: Option<Arc<DecodedImage>>) {
        for sub in &self.subscribers {
            let _ = sub.tx.try_send(ThumbResult {
                asset_id: self.asset.id,
                epoch: self.epoch,
                decoded: decoded.as_ref().map(Arc::clone),
            });
        }
    }
}

struct QueueState {
    /// LIFO stack bounded to `MAX_PENDING_THUMB_JOBS` so visible cards decode first.
    stack: VecDeque<ThumbRequest>,
    shutdown: bool,
}

/// Bounded worker pool dedicated to viewport thumbnail decoding.
///
/// Caps concurrent decodes to 2-3 threads (bounding peak transient JPEG/RAW RAM)
/// and evicts stale offscreen requests during rapid scrolling or folder switches.
pub struct ThumbnailWorkerPool {
    cache: Arc<ImageCache>,
    folder_epoch: Arc<AtomicU64>,
    state: Arc<(Mutex<QueueState>, Condvar)>,
    workers: Vec<JoinHandle<()>>,
}

impl ThumbnailWorkerPool {
    pub fn new(cache: Arc<ImageCache>) -> Self {
        let cores = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        // Keep concurrent thumbnail decodes low (1..=2): each 26-47MP intermediate decode
        // temporarily allocates 100-374MB before shrinking to 360px.
        let worker_count = (cores / 4).clamp(1, 2);
        Self::with_workers(cache, worker_count)
    }

    pub fn with_workers(cache: Arc<ImageCache>, worker_count: usize) -> Self {
        let worker_count = worker_count.clamp(1, 4);
        let folder_epoch = Arc::new(AtomicU64::new(1));
        let state = Arc::new((
            Mutex::new(QueueState {
                stack: VecDeque::with_capacity(MAX_PENDING_THUMB_JOBS),
                shutdown: false,
            }),
            Condvar::new(),
        ));

        let mut workers = Vec::with_capacity(worker_count);
        for idx in 0..worker_count {
            let cache_w = Arc::clone(&cache);
            let epoch_w = Arc::clone(&folder_epoch);
            let state_w = Arc::clone(&state);
            if let Ok(handle) = thread::Builder::new()
                .name(format!("iris-thumb-{idx}"))
                .spawn(move || worker_loop(cache_w, epoch_w, state_w))
            {
                workers.push(handle);
            }
        }

        Self {
            cache,
            folder_epoch,
            state,
            workers,
        }
    }

    pub fn cache(&self) -> &Arc<ImageCache> {
        &self.cache
    }

    pub fn current_folder_epoch(&self) -> u64 {
        self.folder_epoch.load(Ordering::Relaxed)
    }

    /// Returns true when the viewport thumbnail queue currently has pending requests.
    pub fn has_pending_jobs(&self) -> bool {
        let (lock, _) = &*self.state;
        lock.lock().map(|g| !g.stack.is_empty()).unwrap_or(false)
    }

    /// Advances the folder epoch and discards all queued requests from previous folders.
    pub fn advance_folder_epoch(&self) -> u64 {
        let next = self.folder_epoch.fetch_add(1, Ordering::Relaxed) + 1;
        let (lock, _) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.stack.clear();
        }
        next
    }

    /// Enqueues a cancellable thumbnail decode for `asset` on the LIFO viewport stack.
    pub fn enqueue(
        &self,
        asset: PhotoAsset,
        max_edge: u32,
        epoch: u64,
        cancel: Arc<AtomicBool>,
        tx: async_channel::Sender<ThumbResult>,
    ) {
        self.enqueue_with_mode(asset, max_edge, epoch, false, cancel, tx);
    }

    /// Enqueues a fast cache-only lookup (RAM + `DiskThumbnailCache`) without decoding RAW/JPEG
    /// files on a miss, ideal for rapid scroll frames.
    pub fn enqueue_cache_only(
        &self,
        asset: PhotoAsset,
        max_edge: u32,
        epoch: u64,
        cancel: Arc<AtomicBool>,
        tx: async_channel::Sender<ThumbResult>,
    ) {
        self.enqueue_with_mode(asset, max_edge, epoch, true, cancel, tx);
    }

    fn enqueue_with_mode(
        &self,
        asset: PhotoAsset,
        max_edge: u32,
        epoch: u64,
        cache_only: bool,
        cancel: Arc<AtomicBool>,
        tx: async_channel::Sender<ThumbResult>,
    ) {
        if self.current_folder_epoch() != epoch || cancel.load(Ordering::Relaxed) {
            let _ = tx.try_send(ThumbResult {
                asset_id: asset.id,
                epoch,
                decoded: None,
            });
            return;
        }

        let (lock, cvar) = &*self.state;
        let Ok(mut guard) = lock.lock() else {
            return;
        };
        if guard.shutdown {
            return;
        }

        // Coalesce duplicate requests (e.g. GridView + Filmstrip) and move to LIFO top.
        if let Some(pos) = guard
            .stack
            .iter()
            .position(|r| r.epoch == epoch && r.asset.id == asset.id && r.max_edge == max_edge)
        {
            if let Some(mut existing) = guard.stack.remove(pos) {
                if !cache_only {
                    existing.cache_only = false;
                }
                existing.subscribers.push(ThumbSubscriber { cancel, tx });
                guard.stack.push_back(existing);
                cvar.notify_one();
                return;
            }
        }

        // Prune cancelled/stale requests from the oldest end first when nearing capacity.
        while guard.stack.len() >= MAX_PENDING_THUMB_JOBS {
            if let Some(evicted) = guard.stack.pop_front() {
                evicted.notify_all(None);
            } else {
                break;
            }
        }

        guard.stack.push_back(ThumbRequest {
            asset,
            max_edge,
            epoch,
            cache_only,
            subscribers: vec![ThumbSubscriber { cancel, tx }],
        });
        cvar.notify_one();
    }
}

impl Drop for ThumbnailWorkerPool {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.state;
            if let Ok(mut guard) = lock.lock() {
                guard.shutdown = true;
                while let Some(evicted) = guard.stack.pop_front() {
                    evicted.notify_all(None);
                }
            }
            cvar.notify_all();
        }
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

fn worker_loop(
    cache: Arc<ImageCache>,
    folder_epoch: Arc<AtomicU64>,
    state: Arc<(Mutex<QueueState>, Condvar)>,
) {
    loop {
        let req = {
            let (lock, cvar) = &*state;
            let Ok(mut guard) = lock.lock() else {
                return;
            };
            while guard.stack.is_empty() && !guard.shutdown {
                guard = match cvar.wait(guard) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
            if guard.shutdown {
                return;
            }
            // Pop newest (LIFO) so cards currently on screen finish before scrolled-past ones.
            let Some(req) = guard.stack.pop_back() else {
                continue;
            };
            req
        };

        if req.all_cancelled() || folder_epoch.load(Ordering::Relaxed) != req.epoch {
            req.notify_all(None);
            continue;
        }

        if let Some(cached) = cache.peek_or_scale_thumbnail(req.asset.id, req.max_edge) {
            req.notify_all(Some(cached));
            continue;
        }

        if let Some(disk_cached) = cache.get_disk_thumbnail(&req.asset, req.max_edge) {
            req.notify_all(Some(disk_cached));
            continue;
        }

        if req.cache_only {
            req.notify_all(None);
            continue;
        }

        let cached_index = cache.get_raw_index(req.asset.id);
        let decoded =
            decode_thumbnail_with_index(&req.asset, req.max_edge, cached_index.as_ref(), &|| {
                req.all_cancelled() || folder_epoch.load(Ordering::Relaxed) != req.epoch
            });

        match decoded {
            Ok((img, new_idx)) => {
                if let Some(idx) = new_idx {
                    cache.insert_raw_index(req.asset.id, idx);
                }
                if folder_epoch.load(Ordering::Relaxed) == req.epoch {
                    let arc_img = Arc::new(img);
                    cache.insert_thumbnail(req.asset.id, req.max_edge, Arc::clone(&arc_img));
                    cache.save_disk_thumbnail_async(&req.asset, &arc_img, cache.current_epoch());
                    req.notify_all(Some(arc_img));
                } else {
                    req.notify_all(None);
                }
            }
            Err(_) => {
                req.notify_all(None);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThumbProgress {
    pub epoch: u64,
    pub completed: usize,
    pub total: usize,
}

struct PrewarmJob {
    assets: Vec<PhotoAsset>,
    epoch: u64,
    tx: async_channel::Sender<ThumbProgress>,
}

struct PrewarmState {
    pending: Option<PrewarmJob>,
    shutdown: bool,
}

/// Single-thread background pre-warmer that populates `DiskThumbnailCache`
/// for the opened folder without competing with active viewport decodes or growing RAM.
pub struct ThumbPrewarmer {
    state: Arc<(Mutex<PrewarmState>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl ThumbPrewarmer {
    pub fn new(thumb_pool: Arc<ThumbnailWorkerPool>) -> Self {
        let state = Arc::new((
            Mutex::new(PrewarmState {
                pending: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let state_w = Arc::clone(&state);
        let handle = thread::Builder::new()
            .name("iris-thumb-prewarm".to_string())
            .spawn(move || prewarm_loop(thumb_pool, state_w))
            .ok();

        Self { state, handle }
    }

    pub fn start(
        &self,
        assets: Vec<PhotoAsset>,
        epoch: u64,
        tx: async_channel::Sender<ThumbProgress>,
    ) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            if !guard.shutdown {
                guard.pending = Some(PrewarmJob { assets, epoch, tx });
                cvar.notify_one();
            }
        }
    }

    pub fn cancel(&self) {
        let (lock, _) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.pending = None;
        }
    }
}

impl Drop for ThumbPrewarmer {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.shutdown = true;
            guard.pending = None;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn is_prewarm_aborted(
    thumb_pool: &ThumbnailWorkerPool,
    state: &(Mutex<PrewarmState>, Condvar),
    epoch: u64,
) -> bool {
    if thumb_pool.current_folder_epoch() != epoch {
        return true;
    }
    state
        .0
        .lock()
        .map(|g| g.shutdown || g.pending.is_some())
        .unwrap_or(true)
}

fn prewarm_loop(thumb_pool: Arc<ThumbnailWorkerPool>, state: Arc<(Mutex<PrewarmState>, Condvar)>) {
    loop {
        let job = {
            let (lock, cvar) = &*state;
            let Ok(mut guard) = lock.lock() else {
                return;
            };
            while guard.pending.is_none() && !guard.shutdown {
                guard = match cvar.wait(guard) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
            if guard.shutdown {
                return;
            }
            guard.pending.take()
        };

        let Some(job) = job else {
            continue;
        };

        let total = job.assets.len();
        if total == 0 {
            let _ = job.tx.try_send(ThumbProgress {
                epoch: job.epoch,
                completed: 0,
                total: 0,
            });
            continue;
        }

        let cache = thumb_pool.cache();
        let disk_cache = cache.disk_cache();

        let mut completed = 0usize;
        let mut missing = Vec::new();

        for asset in job.assets {
            if is_prewarm_aborted(&thumb_pool, &state, job.epoch) {
                break;
            }
            let in_ram = cache
                .peek_thumbnail(asset.id, SHARED_THUMB_DECODE_EDGE)
                .is_some();
            let on_disk = !in_ram
                && DiskThumbnailCache::cache_key_for_asset(&asset)
                    .is_some_and(|k| disk_cache.contains_key(&k));
            if in_ram || on_disk {
                completed += 1;
            } else {
                missing.push(asset);
            }
        }

        if is_prewarm_aborted(&thumb_pool, &state, job.epoch) {
            continue;
        }

        let _ = job.tx.try_send(ThumbProgress {
            epoch: job.epoch,
            completed,
            total,
        });

        if missing.is_empty() {
            continue;
        }

        let mut last_sent = Instant::now();
        for asset in missing {
            if is_prewarm_aborted(&thumb_pool, &state, job.epoch) {
                break;
            }

            // Yield briefly to viewport thumbnail requests so visible cards always decode first.
            let mut yields = 0u8;
            while thumb_pool.has_pending_jobs() && yields < 8 {
                if is_prewarm_aborted(&thumb_pool, &state, job.epoch) {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
                yields += 1;
            }
            if is_prewarm_aborted(&thumb_pool, &state, job.epoch) {
                break;
            }

            let disk_key = DiskThumbnailCache::cache_key_for_asset(&asset);
            let already_ready = cache
                .peek_thumbnail(asset.id, SHARED_THUMB_DECODE_EDGE)
                .is_some()
                || disk_key
                    .as_deref()
                    .is_some_and(|k| disk_cache.contains_key(k));

            if !already_ready {
                let cached_index = cache.get_raw_index(asset.id);
                let decoded = decode_thumbnail_with_index(
                    &asset,
                    SHARED_THUMB_DECODE_EDGE,
                    cached_index.as_ref(),
                    &|| is_prewarm_aborted(&thumb_pool, &state, job.epoch),
                );
                match decoded {
                    Ok((img, new_idx)) => {
                        if let Some(idx) = new_idx {
                            cache.insert_raw_index(asset.id, idx);
                        }
                        if let Some(key) = disk_key {
                            let _ =
                                disk_cache.put_rgba(&key, img.width, img.height, &img.rgba_bytes);
                        }
                        drop(img);
                    }
                    Err(IrisError::Cancelled) => break,
                    Err(_) => {}
                }
            }

            completed += 1;
            let now = Instant::now();
            if completed >= total || now.duration_since(last_sent) >= Duration::from_millis(50) {
                let _ = job.tx.try_send(ThumbProgress {
                    epoch: job.epoch,
                    completed: completed.min(total),
                    total,
                });
                last_sent = now;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::scanner::{scan_path, SortOrder};
    use crate::core::types::{AssetKind, CullingMetadata};
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn make_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("iris_thumb_pool_{name}_{nanos}"));
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn stress_1200_mixed_corrupt_files_and_rapid_epoch_switch() {
        let dir = make_temp_dir("stress_1200");
        let mut valid_jpeg = Vec::new();
        let img = image::RgbImage::from_pixel(16, 16, image::Rgb([120, 160, 200]));
        img.write_to(
            &mut std::io::Cursor::new(&mut valid_jpeg),
            image::ImageFormat::Jpeg,
        )
        .expect("encode test jpeg");

        for i in 0..1200usize {
            let stem = format!("DSC_{i:04}");
            match i % 5 {
                0 => {
                    fs::write(dir.join(format!("{stem}.JPG")), &valid_jpeg).expect("jpg");
                }
                1 => {
                    // 0-byte corrupt JPEG
                    fs::write(dir.join(format!("{stem}.JPG")), b"").expect("empty jpg");
                }
                2 => {
                    // Truncated JPEG
                    fs::write(dir.join(format!("{stem}.JPG")), [0xFF, 0xD8, 0xFF, 0xE0])
                        .expect("trunc jpg");
                }
                3 => {
                    // Corrupt bad-magic 0-byte RAF
                    fs::write(dir.join(format!("{stem}.RAF")), b"NOT_RAF").expect("bad raf");
                }
                _ => {
                    // RAW+JPG pair with truncated data
                    fs::write(dir.join(format!("{stem}.RAF")), vec![0u8; 64]).expect("raf");
                    fs::write(dir.join(format!("{stem}.JPG")), b"badjpeg").expect("jpg");
                }
            }
        }

        let scan = scan_path(&dir, SortOrder::NaturalName).expect("scan 1200 files");
        assert_eq!(scan.assets.len(), 1200);

        let disk_cache = Arc::new(crate::core::disk_cache::DiskThumbnailCache::with_dir(
            dir.join("disk_cache"),
            64 * 1024 * 1024,
        ));
        let cache = Arc::new(ImageCache::with_disk_cache(
            16 * 1024 * 1024,
            8 * 1024 * 1024,
            3,
            disk_cache,
        ));
        let pool = ThumbnailWorkerPool::new(Arc::clone(&cache));
        let (tx, rx) = async_channel::bounded(256);

        let epoch1 = pool.current_folder_epoch();
        // Enqueue 300 rapidly (far exceeding MAX_PENDING_THUMB_JOBS=96)
        for asset in scan.assets.iter().take(300) {
            pool.enqueue(
                asset.clone(),
                320,
                epoch1,
                Arc::new(AtomicBool::new(false)),
                tx.clone(),
            );
        }

        // Rapid folder switch mid-flight must discard stale queue cleanly without panic
        let epoch2 = pool.advance_folder_epoch();
        assert_ne!(epoch1, epoch2);

        // Enqueue 20 valid JPEG jobs on epoch2 (stems divisible by 5 -> i % 5 == 0)
        let mut expected_valid = 0usize;
        for asset in scan
            .assets
            .iter()
            .filter(|a| {
                a.stem
                    .strip_prefix("DSC_")
                    .and_then(|s| s.parse::<usize>().ok())
                    .is_some_and(|idx| idx % 5 == 0)
            })
            .take(20)
        {
            expected_valid += 1;
            pool.enqueue(
                PhotoAsset {
                    id: asset.id,
                    stem: asset.stem.clone(),
                    raw_path: asset.raw_path.clone(),
                    jpg_path: asset.jpg_path.clone(),
                    xmp_path: None,
                    kind: AssetKind::JpgOnly,
                    file_size_bytes: valid_jpeg.len() as u64,
                    modified_ts: 0,
                    culling: CullingMetadata::default(),
                },
                320,
                epoch2,
                Arc::new(AtomicBool::new(false)),
                tx.clone(),
            );
        }
        drop(tx);

        let mut ok_epoch2 = 0usize;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while ok_epoch2 < expected_valid && std::time::Instant::now() < deadline {
            match rx.try_recv() {
                Ok(msg) => {
                    if msg.epoch == epoch2 && msg.decoded.is_some() {
                        ok_epoch2 += 1;
                    }
                }
                Err(async_channel::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(async_channel::TryRecvError::Closed) => break,
            }
        }
        assert_eq!(ok_epoch2, expected_valid);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_thumb_prewarmer_reports_realtime_progress_and_populates_disk_cache() {
        let dir = make_temp_dir("prewarmer");
        let mut valid_jpeg = Vec::new();
        let img = image::RgbImage::from_pixel(32, 24, image::Rgb([80, 140, 200]));
        img.write_to(
            &mut std::io::Cursor::new(&mut valid_jpeg),
            image::ImageFormat::Jpeg,
        )
        .expect("encode test jpeg");

        for i in 0..8usize {
            fs::write(dir.join(format!("IMG_{i:04}.JPG")), &valid_jpeg).expect("write jpg");
        }

        let scan = scan_path(&dir, SortOrder::NaturalName).expect("scan 8 files");
        assert_eq!(scan.assets.len(), 8);

        let disk_cache = Arc::new(DiskThumbnailCache::with_dir(
            dir.join("disk_cache"),
            64 * 1024 * 1024,
        ));
        let cache = Arc::new(ImageCache::with_disk_cache(
            8 * 1024 * 1024,
            4 * 1024 * 1024,
            1,
            Arc::clone(&disk_cache),
        ));
        let pool = Arc::new(ThumbnailWorkerPool::with_workers(Arc::clone(&cache), 1));
        let prewarmer = ThumbPrewarmer::new(Arc::clone(&pool));
        let (tx, rx) = async_channel::bounded::<ThumbProgress>(64);

        let epoch = pool.current_folder_epoch();
        prewarmer.start(scan.assets.clone(), epoch, tx);

        let mut last = None;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match rx.try_recv() {
                Ok(p) => {
                    assert_eq!(p.epoch, epoch);
                    assert_eq!(p.total, 8);
                    last = Some(p);
                    if p.completed >= p.total {
                        break;
                    }
                }
                Err(async_channel::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(async_channel::TryRecvError::Closed) => break,
            }
        }

        let final_p = last.expect("progress updates");
        assert_eq!(final_p.completed, 8);
        assert_eq!(final_p.total, 8);

        for asset in &scan.assets {
            let key = DiskThumbnailCache::cache_key_for_asset(asset).expect("disk key");
            assert!(disk_cache.contains_key(&key));
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
