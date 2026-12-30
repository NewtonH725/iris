use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use crate::core::culling::{
    copy_single_asset_to_target_verified, remove_target_refs_verified, restore_from_trash,
    sync_xmp_in_target, trash_asset, undo_selected_transfer, TrashedRecord, UndoAction,
};
use crate::core::types::{CullingMetadata, IrisError, IrisResult, PhotoAsset, TargetFileRef};
use crate::core::xmp::write_xmp_atomic;

/// Events emitted by `IoSyncQueue` back to the UI main context.
#[derive(Debug, Clone)]
pub enum SyncQueueEvent {
    PendingCopyCountChanged(usize),
    SourceXmpWritten {
        asset_id: usize,
        xmp_path: PathBuf,
    },
    SourceXmpFailed {
        asset_id: usize,
        error: String,
    },
    TargetXmpSynced {
        asset_id: usize,
        xmp_ref: TargetFileRef,
    },
    CopyStarted {
        asset_id: usize,
    },
    CopySucceeded {
        asset_id: usize,
        stem: String,
        previous_meta: CullingMetadata,
        updated_meta: CullingMetadata,
        record_combined_undo: bool,
        target_refs: Vec<TargetFileRef>,
    },
    CopyFailed {
        asset_id: usize,
        stem: String,
        error: String,
    },
    RemoveTargetFinished {
        result: Result<usize, String>,
    },
    TrashFinished {
        index: usize,
        asset: PhotoAsset,
        result: Result<TrashedRecord, String>,
    },
    UndoFileOpFinished {
        action: UndoAction,
        result: Result<(), String>,
    },
}

#[derive(Clone)]
struct XmpWriteTask {
    asset: PhotoAsset,
    updated_meta: CullingMetadata,
    target_dir: Option<PathBuf>,
    target_refs_for_sync: Option<Vec<TargetFileRef>>,
}

#[derive(Clone)]
struct CopyTask {
    asset: PhotoAsset,
    include_jpg: bool,
    write_xmp: bool,
    previous_meta: CullingMetadata,
    latest_meta: CullingMetadata,
    record_combined_undo: bool,
    dest_dir: PathBuf,
}

enum GeneralTask {
    RemoveFromTarget { target_refs: Vec<TargetFileRef> },
    Trash { index: usize, asset: PhotoAsset },
    UndoFileOp { action: UndoAction },
}

#[derive(Default)]
struct QueueState {
    xmp_order: VecDeque<usize>,
    xmp_by_asset: HashMap<usize, XmpWriteTask>,
    copy_queue: VecDeque<CopyTask>,
    pending_copy_ids: HashSet<usize>,
    active_copy: Option<(usize, Arc<AtomicBool>)>,
    general_tasks: VecDeque<GeneralTask>,
    shutdown: bool,
}

impl QueueState {
    fn pending_copy_count(&self) -> usize {
        self.copy_queue.len() + usize::from(self.active_copy.is_some())
    }
}

/// Serialized, non-blocking background I/O queue for:
/// - Coalesced source `.xmp` writes (+ optional Target `.xmp` re-sync)
/// - Cancellable direct copies to Target (`Queued -> Copying -> Copied / Error`)
/// - Verified Target copy removals, Trash moves, and Undo file operations
pub struct IoSyncQueue {
    shared: Arc<(Mutex<QueueState>, Condvar)>,
    event_tx: async_channel::Sender<SyncQueueEvent>,
    worker: Option<JoinHandle<()>>,
}

impl IoSyncQueue {
    pub fn new(event_tx: async_channel::Sender<SyncQueueEvent>) -> Self {
        let shared = Arc::new((Mutex::new(QueueState::default()), Condvar::new()));
        let shared_worker = Arc::clone(&shared);
        let tx_worker = event_tx.clone();

        let worker = thread::spawn(move || {
            worker_loop(&shared_worker, &tx_worker);
        });

        Self {
            shared,
            event_tx,
            worker: Some(worker),
        }
    }

    pub fn enqueue_xmp_write(
        &self,
        asset: PhotoAsset,
        updated_meta: CullingMetadata,
        target_dir: Option<PathBuf>,
        target_refs_for_sync: Option<Vec<TargetFileRef>>,
    ) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut state) = lock.lock() {
            let id = asset.id;
            if !state.xmp_by_asset.contains_key(&id) {
                state.xmp_order.push_back(id);
            }
            state.xmp_by_asset.insert(
                id,
                XmpWriteTask {
                    asset,
                    updated_meta,
                    target_dir,
                    target_refs_for_sync,
                },
            );
            cvar.notify_all();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_copy(
        &self,
        asset: PhotoAsset,
        include_jpg: bool,
        write_xmp: bool,
        previous_meta: CullingMetadata,
        latest_meta: CullingMetadata,
        record_combined_undo: bool,
        dest_dir: PathBuf,
    ) {
        let count_after = {
            let (lock, cvar) = &*self.shared;
            let Ok(mut state) = lock.lock() else {
                return;
            };
            let is_active = state
                .active_copy
                .as_ref()
                .is_some_and(|(id, _)| *id == asset.id);
            if state.pending_copy_ids.contains(&asset.id) || is_active {
                return;
            }
            state.pending_copy_ids.insert(asset.id);
            state.copy_queue.push_back(CopyTask {
                asset,
                include_jpg,
                write_xmp,
                previous_meta,
                latest_meta,
                record_combined_undo,
                dest_dir,
            });
            let cnt = state.pending_copy_count();
            cvar.notify_all();
            cnt
        };
        let _ = self
            .event_tx
            .send_blocking(SyncQueueEvent::PendingCopyCountChanged(count_after));
    }

    pub fn cancel_pending_or_running_copy(&self, asset_id: usize) -> bool {
        let (cancelled, count_after) = {
            let (lock, _) = &*self.shared;
            let Ok(mut state) = lock.lock() else {
                return false;
            };
            let mut cancelled = false;
            if state.pending_copy_ids.remove(&asset_id) {
                state.copy_queue.retain(|t| t.asset.id != asset_id);
                cancelled = true;
            }
            if let Some((active_id, ref cancel_flag)) = state.active_copy {
                if active_id == asset_id {
                    cancel_flag.store(true, Ordering::Release);
                    cancelled = true;
                }
            }
            (cancelled, state.pending_copy_count())
        };
        if cancelled {
            let _ = self
                .event_tx
                .send_blocking(SyncQueueEvent::PendingCopyCountChanged(count_after));
        }
        cancelled
    }

    pub fn enqueue_remove_from_target(&self, target_refs: Vec<TargetFileRef>) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut state) = lock.lock() {
            state
                .general_tasks
                .push_back(GeneralTask::RemoveFromTarget { target_refs });
            cvar.notify_all();
        }
    }

    pub fn enqueue_trash(&self, index: usize, asset: PhotoAsset) {
        let asset_id = asset.id;
        let count_after = {
            let (lock, cvar) = &*self.shared;
            let Ok(mut state) = lock.lock() else {
                return;
            };
            if state.pending_copy_ids.remove(&asset_id) {
                state.copy_queue.retain(|t| t.asset.id != asset_id);
            }
            if let Some((active_id, ref cancel_flag)) = state.active_copy {
                if active_id == asset_id {
                    cancel_flag.store(true, Ordering::Release);
                }
            }
            state.xmp_by_asset.remove(&asset_id);
            state
                .general_tasks
                .push_back(GeneralTask::Trash { index, asset });
            let cnt = state.pending_copy_count();
            cvar.notify_all();
            cnt
        };
        let _ = self
            .event_tx
            .send_blocking(SyncQueueEvent::PendingCopyCountChanged(count_after));
    }

    pub fn enqueue_undo_file_op(&self, action: UndoAction) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut state) = lock.lock() {
            state
                .general_tasks
                .push_back(GeneralTask::UndoFileOp { action });
            cvar.notify_all();
        }
    }

    pub fn clear_all_pending(&self) {
        let (lock, _) = &*self.shared;
        if let Ok(mut state) = lock.lock() {
            state.xmp_order.clear();
            state.xmp_by_asset.clear();
            state.copy_queue.clear();
            state.pending_copy_ids.clear();
            if let Some((_, ref cancel_flag)) = state.active_copy {
                cancel_flag.store(true, Ordering::Release);
            }
            state.general_tasks.clear();
        }
        let _ = self
            .event_tx
            .send_blocking(SyncQueueEvent::PendingCopyCountChanged(0));
    }
}

impl Drop for IoSyncQueue {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            if let Ok(mut state) = lock.lock() {
                state.shutdown = true;
                if let Some((_, ref cancel_flag)) = state.active_copy {
                    cancel_flag.store(true, Ordering::Release);
                }
                cvar.notify_all();
            }
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

enum NextWork {
    General(GeneralTask),
    Xmp(XmpWriteTask),
    Copy(CopyTask, Arc<AtomicBool>, usize),
}

fn worker_loop(
    shared: &Arc<(Mutex<QueueState>, Condvar)>,
    tx: &async_channel::Sender<SyncQueueEvent>,
) {
    loop {
        let next = {
            let (lock, cvar) = &**shared;
            let Ok(mut state) = lock.lock() else {
                return;
            };
            loop {
                if state.shutdown {
                    return;
                }
                if let Some(g) = state.general_tasks.pop_front() {
                    break NextWork::General(g);
                }
                let mut popped_xmp = None;
                while let Some(id) = state.xmp_order.pop_front() {
                    if let Some(task) = state.xmp_by_asset.remove(&id) {
                        popped_xmp = Some(task);
                        break;
                    }
                }
                if let Some(xmp_task) = popped_xmp {
                    break NextWork::Xmp(xmp_task);
                }
                if let Some(copy_task) = state.copy_queue.pop_front() {
                    state.pending_copy_ids.remove(&copy_task.asset.id);
                    let cancel_flag = Arc::new(AtomicBool::new(false));
                    state.active_copy = Some((copy_task.asset.id, Arc::clone(&cancel_flag)));
                    let count = state.pending_copy_count();
                    break NextWork::Copy(copy_task, cancel_flag, count);
                }
                state = match cvar.wait(state) {
                    Ok(s) => s,
                    Err(_) => return,
                };
            }
        };

        match next {
            NextWork::General(task) => handle_general_task(task, tx),
            NextWork::Xmp(task) => handle_xmp_task(task, tx),
            NextWork::Copy(task, cancel_flag, count_during) => {
                let _ = tx.send_blocking(SyncQueueEvent::PendingCopyCountChanged(count_during));
                handle_copy_task(task, &cancel_flag, tx);

                let count_after = {
                    let (lock, _) = &**shared;
                    if let Ok(mut state) = lock.lock() {
                        state.active_copy = None;
                        state.pending_copy_count()
                    } else {
                        0
                    }
                };
                let _ = tx.send_blocking(SyncQueueEvent::PendingCopyCountChanged(count_after));
            }
        }
    }
}

fn handle_general_task(task: GeneralTask, tx: &async_channel::Sender<SyncQueueEvent>) {
    match task {
        GeneralTask::RemoveFromTarget { target_refs } => {
            let res = remove_target_refs_verified(&target_refs).map_err(|e| e.to_string());
            let _ = tx.send_blocking(SyncQueueEvent::RemoveTargetFinished { result: res });
        }
        GeneralTask::Trash { index, asset } => {
            let res = trash_asset(&asset).map_err(|e| e.to_string());
            let _ = tx.send_blocking(SyncQueueEvent::TrashFinished {
                index,
                asset,
                result: res,
            });
        }
        GeneralTask::UndoFileOp { action } => {
            let res = execute_undo_file_op(&action).map_err(|e| e.to_string());
            let _ = tx.send_blocking(SyncQueueEvent::UndoFileOpFinished {
                action,
                result: res,
            });
        }
    }
}

fn execute_undo_file_op(action: &UndoAction) -> IrisResult<()> {
    match action {
        UndoAction::Trashed { trashed_paths, .. } => restore_from_trash(trashed_paths),
        UndoAction::CopiedToSelected { created_paths, .. } => {
            let pairs: Vec<(PathBuf, PathBuf)> = created_paths
                .iter()
                .map(|p| (PathBuf::new(), p.clone()))
                .collect();
            undo_selected_transfer(&pairs, false)
        }
        UndoAction::MovedToSelected { moved_pairs, .. } => {
            undo_selected_transfer(moved_pairs, true)
        }
        UndoAction::DirectPickAndCopy { copied_refs, .. } => {
            remove_target_refs_verified(copied_refs)?;
            Ok(())
        }
        UndoAction::MetadataChange { .. } | UndoAction::RemovedFromTarget { .. } => Ok(()),
    }
}

fn handle_xmp_task(task: XmpWriteTask, tx: &async_channel::Sender<SyncQueueEvent>) {
    match write_xmp_atomic(&task.asset, task.updated_meta) {
        Ok(xmp_path) => {
            let _ = tx.send_blocking(SyncQueueEvent::SourceXmpWritten {
                asset_id: task.asset.id,
                xmp_path,
            });
        }
        Err(e) => {
            let _ = tx.send_blocking(SyncQueueEvent::SourceXmpFailed {
                asset_id: task.asset.id,
                error: e.to_string(),
            });
        }
    }

    if let (Some(dest_dir), Some(target_refs)) = (task.target_dir, task.target_refs_for_sync) {
        if !target_refs.is_empty() {
            if let Ok(Some(synced_ref)) =
                sync_xmp_in_target(&task.asset, task.updated_meta, &target_refs, &dest_dir)
            {
                let _ = tx.send_blocking(SyncQueueEvent::TargetXmpSynced {
                    asset_id: task.asset.id,
                    xmp_ref: synced_ref,
                });
            }
        }
    }
}

fn handle_copy_task(
    task: CopyTask,
    cancel_flag: &Arc<AtomicBool>,
    tx: &async_channel::Sender<SyncQueueEvent>,
) {
    if cancel_flag.load(Ordering::Acquire) {
        return;
    }

    let asset_id = task.asset.id;
    let _ = tx.send_blocking(SyncQueueEvent::CopyStarted { asset_id });

    let is_cancelled = || cancel_flag.load(Ordering::Acquire);
    match copy_single_asset_to_target_verified(
        &task.asset,
        task.include_jpg,
        task.write_xmp,
        task.latest_meta,
        &task.dest_dir,
        &is_cancelled,
    ) {
        Ok(target_refs) => {
            if cancel_flag.load(Ordering::Acquire) {
                let _ = remove_target_refs_verified(&target_refs);
                return;
            }
            let _ = tx.send_blocking(SyncQueueEvent::CopySucceeded {
                asset_id,
                stem: task.asset.stem,
                previous_meta: task.previous_meta,
                updated_meta: task.latest_meta,
                record_combined_undo: task.record_combined_undo,
                target_refs,
            });
        }
        Err(IrisError::Cancelled) => {}
        Err(err) => {
            if !cancel_flag.load(Ordering::Acquire) {
                let _ = tx.send_blocking(SyncQueueEvent::CopyFailed {
                    asset_id,
                    stem: task.asset.stem,
                    error: err.to_string(),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::{AssetKind, PickFlag};
    use crate::core::xmp::read_xmp;
    use std::fs;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn make_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("iris_sync_queue_{name}_{nanos}"));
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn test_sync_queue_coalesces_xmp_and_runs_verified_copy() {
        let dir = make_temp_dir("coalesce_copy");
        let src_dir = dir.join("src");
        let target_dir = dir.join("target");
        fs::create_dir_all(&src_dir).expect("mkdir src");

        let raw = src_dir.join("DSCF5001.RAF");
        fs::write(&raw, vec![3u8; 1024]).expect("write raw");

        let asset = PhotoAsset {
            id: 50,
            stem: "DSCF5001".to_string(),
            raw_path: Some(raw),
            jpg_path: None,
            xmp_path: None,
            kind: AssetKind::RawOnly,
            file_size_bytes: 1024,
            modified_ts: 0,
            culling: CullingMetadata::default(),
        };

        let (tx, rx) = async_channel::unbounded();
        let queue = IoSyncQueue::new(tx);

        // Enqueue 3 rapid XMP updates for the same asset -> latest wins
        for rating in [1u8, 2u8, 5u8] {
            queue.enqueue_xmp_write(
                asset.clone(),
                CullingMetadata {
                    rating,
                    pick: PickFlag::Picked,
                },
                None,
                None,
            );
        }

        // Enqueue direct copy
        let final_meta = CullingMetadata {
            rating: 5,
            pick: PickFlag::Picked,
        };
        queue.enqueue_copy(
            asset.clone(),
            false,
            true,
            CullingMetadata::default(),
            final_meta,
            true,
            target_dir.clone(),
        );

        let mut got_copy_ok = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if let Ok(SyncQueueEvent::CopySucceeded { target_refs, .. }) = rx.try_recv() {
                assert_eq!(target_refs.len(), 2);
                got_copy_ok = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        assert!(got_copy_ok, "expected CopySucceeded event");
        assert_eq!(
            read_xmp(&src_dir.join("DSCF5001.xmp")).expect("src xmp"),
            final_meta
        );
        assert_eq!(
            read_xmp(&target_dir.join("DSCF5001.xmp")).expect("target xmp"),
            final_meta
        );

        drop(queue);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_sync_queue_cancel_queued_copy() {
        let dir = make_temp_dir("cancel_copy");
        let src_dir = dir.join("src");
        let target_dir = dir.join("target");
        fs::create_dir_all(&src_dir).expect("mkdir src");

        let raw1 = src_dir.join("DSCF6001.RAF");
        let raw2 = src_dir.join("DSCF6002.RAF");
        fs::write(&raw1, vec![1u8; 512]).expect("write raw1");
        fs::write(&raw2, vec![2u8; 512]).expect("write raw2");

        let asset1 = PhotoAsset {
            id: 61,
            stem: "DSCF6001".to_string(),
            raw_path: Some(raw1),
            jpg_path: None,
            xmp_path: None,
            kind: AssetKind::RawOnly,
            file_size_bytes: 512,
            modified_ts: 0,
            culling: CullingMetadata::default(),
        };
        let asset2 = PhotoAsset {
            id: 62,
            stem: "DSCF6002".to_string(),
            raw_path: Some(raw2),
            jpg_path: None,
            xmp_path: None,
            kind: AssetKind::RawOnly,
            file_size_bytes: 512,
            modified_ts: 0,
            culling: CullingMetadata::default(),
        };

        let (tx, rx) = async_channel::unbounded();
        let queue = IoSyncQueue::new(tx);
        let meta = CullingMetadata {
            rating: 0,
            pick: PickFlag::Picked,
        };

        queue.enqueue_copy(
            asset1,
            false,
            true,
            CullingMetadata::default(),
            meta,
            true,
            target_dir.clone(),
        );
        queue.enqueue_copy(
            asset2,
            false,
            true,
            CullingMetadata::default(),
            meta,
            true,
            target_dir.clone(),
        );
        let _ = queue.cancel_pending_or_running_copy(62);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut seen_61 = false;
        let mut seen_62 = false;
        while std::time::Instant::now() < deadline {
            while let Ok(ev) = rx.try_recv() {
                if let SyncQueueEvent::CopySucceeded { asset_id, .. } = ev {
                    if asset_id == 61 {
                        seen_61 = true;
                    } else if asset_id == 62 {
                        seen_62 = true;
                    }
                }
            }
            if seen_61 {
                thread::sleep(Duration::from_millis(60));
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        assert!(seen_61);
        assert!(!seen_62);
        assert!(!target_dir.join("DSCF6002.RAF").exists());

        drop(queue);
        let _ = fs::remove_dir_all(&dir);
    }
}
