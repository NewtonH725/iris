use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::core::types::{
    AssetKind, CullingMetadata, IrisError, IrisResult, PhotoAsset, TargetFileRef,
};
use crate::core::xmp::{update_or_create_xmp_xml, write_xml_atomic_to_path};

pub const SELECTED_DIR_NAME: &str = "Selezionate";
const MAX_UNDO_STACK: usize = 30;
static COPY_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Record of a trashed asset for Undo.
#[derive(Debug, Clone)]
pub struct TrashedRecord {
    pub trashed_paths: Vec<PathBuf>,
    pub timestamp_secs: i64,
}

/// Report returned by `copy_to_selected` / `move_to_selected`.
#[derive(Debug, Clone, Default)]
pub struct SelectedTransferReport {
    pub transferred_assets: usize,
    pub transferred_files: usize,
    /// `(source_path, destination_path)` for every file actually copied or moved.
    pub file_pairs: Vec<(PathBuf, PathBuf)>,
    /// Asset indices/IDs that were moved (empty for copy).
    pub moved_asset_ids: Vec<usize>,
    /// Per-asset Target references created or verified during copy (`empty` for move).
    pub asset_target_refs: Vec<(usize, Vec<TargetFileRef>)>,
}

/// Moves all associated files (`RAW + JPG + XMP`) of `asset` to the FreeDesktop Trash.
pub fn trash_asset(asset: &PhotoAsset) -> IrisResult<TrashedRecord> {
    let paths = asset.all_associated_paths();
    if paths.is_empty() {
        return Err(IrisError::UnsupportedAsset(asset.stem.clone()));
    }

    trash::delete_all(&paths)
        .map_err(|e| IrisError::Culling(format!("Impossibile spostare nel Cestino: {e}")))?;

    let timestamp_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    Ok(TrashedRecord {
        trashed_paths: paths,
        timestamp_secs,
    })
}

/// Normalizes a path string for Windows Recycle Bin matching (case-insensitive, unified backslashes).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn normalize_windows_trash_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('/', "\\");
    let trimmed = raw.strip_prefix("\\\\?\\").unwrap_or(&raw);
    trimmed.to_lowercase()
}

fn trash_paths_match(a: &Path, b: &Path) -> bool {
    #[cfg(target_os = "windows")]
    {
        normalize_windows_trash_path(a) == normalize_windows_trash_path(b)
    }
    #[cfg(not(target_os = "windows"))]
    {
        a == b
    }
}

/// Restores trashed files from the system Trash matching `original_paths` (most recent first).
pub fn restore_from_trash(original_paths: &[PathBuf]) -> IrisResult<()> {
    let items = trash::os_limited::list()
        .map_err(|e| IrisError::Culling(format!("Impossibile leggere il Cestino: {e}")))?;

    let mut to_restore = Vec::new();
    for orig in original_paths {
        let mut best: Option<trash::TrashItem> = None;
        for item in &items {
            if trash_paths_match(&item.original_path(), orig) {
                let replace = match &best {
                    None => true,
                    Some(prev) => item.time_deleted >= prev.time_deleted,
                };
                if replace {
                    best = Some(item.clone());
                }
            }
        }
        if let Some(found) = best {
            to_restore.push(found);
        }
    }

    if to_restore.is_empty() {
        return Err(IrisError::Culling(
            "File non trovati nel Cestino per il ripristino".to_string(),
        ));
    }

    trash::os_limited::restore_all(to_restore)
        .map_err(|e| IrisError::Culling(format!("Ripristino dal Cestino fallito: {e}")))?;
    Ok(())
}

/// Copies all associated files (`RAW + JPG + XMP`) of `assets` into `<folder>/Selezionate/`.
pub fn copy_to_selected(
    assets: &[PhotoAsset],
    folder: &Path,
) -> IrisResult<SelectedTransferReport> {
    copy_to_target_dir(assets, &folder.join(SELECTED_DIR_NAME))
}

/// Moves all associated files (`RAW + JPG + XMP`) of `assets` into `<folder>/Selezionate/`.
pub fn move_to_selected(
    assets: &[PhotoAsset],
    folder: &Path,
) -> IrisResult<SelectedTransferReport> {
    move_to_target_dir(assets, &folder.join(SELECTED_DIR_NAME))
}

/// Copies all associated files (`RAW + JPG + XMP`) of `assets` into an arbitrary `dest_dir`.
pub fn copy_to_target_dir(
    assets: &[PhotoAsset],
    dest_dir: &Path,
) -> IrisResult<SelectedTransferReport> {
    transfer_to_dir(assets, dest_dir, false)
}

/// Moves all associated files (`RAW + JPG + XMP`) of `assets` into an arbitrary `dest_dir`.
pub fn move_to_target_dir(
    assets: &[PhotoAsset],
    dest_dir: &Path,
) -> IrisResult<SelectedTransferReport> {
    transfer_to_dir(assets, dest_dir, true)
}

fn transfer_to_dir(
    assets: &[PhotoAsset],
    dest_dir: &Path,
    move_files: bool,
) -> IrisResult<SelectedTransferReport> {
    if !dest_dir.exists() {
        fs::create_dir_all(dest_dir)?;
    }
    let canon_dest = fs::canonicalize(dest_dir).ok();

    let mut report = SelectedTransferReport::default();

    for asset in assets {
        let paths = asset.all_associated_paths();
        if paths.is_empty() {
            continue;
        }
        let mut asset_touched = false;
        let mut per_asset_refs = Vec::with_capacity(paths.len());

        for src in paths {
            if let (Some(ref c_dest), Some(src_parent)) = (&canon_dest, src.parent()) {
                if let Ok(c_src_parent) = fs::canonicalize(src_parent) {
                    if &c_src_parent == c_dest {
                        return Err(IrisError::Culling(
                            "La cartella di destinazione SELEZIONATE coincide con la cartella sorgente delle foto."
                                .to_string(),
                        ));
                    }
                }
            }

            let Some(file_name) = src.file_name() else {
                continue;
            };
            let initial_dest = dest_dir.join(file_name);

            let target_dest = match resolve_collision(&src, &initial_dest)? {
                CollisionOutcome::SkipIdentical => {
                    if !move_files {
                        if let Some(name) = initial_dest.file_name().and_then(|n| n.to_str()) {
                            let size_bytes =
                                fs::metadata(&initial_dest).map(|m| m.len()).unwrap_or(0);
                            per_asset_refs.push(TargetFileRef {
                                name: name.to_string(),
                                path: initial_dest,
                                size_bytes,
                            });
                        }
                    }
                    continue;
                }
                CollisionOutcome::UsePath(p) => p,
            };

            if move_files {
                move_file_cross_fs(&src, &target_dest)?;
            } else {
                fs::copy(&src, &target_dest)?;
                if let Some(name) = target_dest.file_name().and_then(|n| n.to_str()) {
                    let size_bytes = fs::metadata(&target_dest).map(|m| m.len()).unwrap_or(0);
                    per_asset_refs.push(TargetFileRef {
                        name: name.to_string(),
                        path: target_dest.clone(),
                        size_bytes,
                    });
                }
            }

            report.transferred_files += 1;
            report.file_pairs.push((src, target_dest));
            asset_touched = true;
        }

        if asset_touched {
            report.transferred_assets += 1;
            if move_files {
                report.moved_asset_ids.push(asset.id);
            } else if !per_asset_refs.is_empty() {
                report.asset_target_refs.push((asset.id, per_asset_refs));
            }
        }
    }

    Ok(report)
}

enum CollisionOutcome {
    SkipIdentical,
    UsePath(PathBuf),
}

fn resolve_collision(src: &Path, dest: &Path) -> IrisResult<CollisionOutcome> {
    if !dest.exists() {
        return Ok(CollisionOutcome::UsePath(dest.to_path_buf()));
    }

    let src_len = fs::metadata(src)?.len();
    let dst_len = fs::metadata(dest)?.len();
    if src_len == dst_len {
        return Ok(CollisionOutcome::SkipIdentical);
    }

    let stem = dest.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = dest.extension().and_then(|e| e.to_str());
    let parent = dest
        .parent()
        .ok_or_else(|| IrisError::InvalidPath(dest.display().to_string()))?;

    for idx in 1u32..=9999 {
        let candidate_name = match ext {
            Some(e) => format!("{stem}_{idx}.{e}"),
            None => format!("{stem}_{idx}"),
        };
        let candidate = parent.join(candidate_name);
        if !candidate.exists() {
            return Ok(CollisionOutcome::UsePath(candidate));
        }
        if fs::metadata(&candidate)?.len() == src_len {
            return Ok(CollisionOutcome::SkipIdentical);
        }
    }

    Err(IrisError::Culling(format!(
        "Troppe collisioni di file per {}",
        dest.display()
    )))
}

fn move_file_cross_fs(src: &Path, dest: &Path) -> IrisResult<()> {
    match fs::rename(src, dest) {
        Ok(()) => Ok(()),
        Err(_) => {
            fs::copy(src, dest)?;
            fs::remove_file(src)?;
            Ok(())
        }
    }
}

/// Copies a single asset directly into `dest_dir` with chunked atomic writes,
/// exact byte-size verification, cooperative cancellation + rollback on failure,
/// optional JPG inclusion, and synchronized `.xmp` sidecar generation.
pub fn copy_single_asset_to_target_verified(
    asset: &PhotoAsset,
    include_jpg: bool,
    write_xmp: bool,
    latest_metadata: CullingMetadata,
    dest_dir: &Path,
    is_cancelled: &dyn Fn() -> bool,
) -> IrisResult<Vec<TargetFileRef>> {
    if is_cancelled() {
        return Err(IrisError::Cancelled);
    }

    let media_paths: Vec<&Path> = match asset.kind {
        AssetKind::RawOnly => asset.raw_path.as_deref().into_iter().collect(),
        AssetKind::JpgOnly => asset.jpg_path.as_deref().into_iter().collect(),
        AssetKind::RawPlusJpg => {
            if include_jpg {
                asset
                    .raw_path
                    .as_deref()
                    .into_iter()
                    .chain(asset.jpg_path.as_deref())
                    .collect()
            } else {
                asset.raw_path.as_deref().into_iter().collect()
            }
        }
    };
    if media_paths.is_empty() {
        return Err(IrisError::UnsupportedAsset(asset.stem.clone()));
    }

    if !dest_dir.exists() {
        fs::create_dir_all(dest_dir)?;
    }
    let canon_dest = fs::canonicalize(dest_dir).ok();

    let mut created_paths: Vec<PathBuf> = Vec::with_capacity(3);
    let mut all_target_refs: Vec<TargetFileRef> = Vec::with_capacity(3);
    let mut primary_target_stem = asset.stem.clone();

    let result = (|| -> IrisResult<()> {
        for (idx, src) in media_paths.iter().enumerate() {
            if is_cancelled() {
                return Err(IrisError::Cancelled);
            }
            if !src.exists() {
                return Err(IrisError::Culling(format!(
                    "File sorgente non trovato: {}",
                    src.display()
                )));
            }
            if let (Some(ref c_dest), Some(src_parent)) = (&canon_dest, src.parent()) {
                if let Ok(c_src_parent) = fs::canonicalize(src_parent) {
                    if &c_src_parent == c_dest {
                        return Err(IrisError::Culling(
                            "La cartella Target coincide con la cartella sorgente delle foto."
                                .to_string(),
                        ));
                    }
                }
            }

            let Some(file_name) = src.file_name() else {
                continue;
            };
            let initial_dest = dest_dir.join(file_name);
            let src_size = fs::metadata(src)?.len();

            let target_ref = match resolve_collision(src, &initial_dest)? {
                CollisionOutcome::SkipIdentical => {
                    let existing_size = fs::metadata(&initial_dest).map(|m| m.len()).unwrap_or(0);
                    let name = initial_dest
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("")
                        .to_string();
                    let tref = TargetFileRef {
                        name,
                        path: initial_dest,
                        size_bytes: existing_size,
                    };
                    all_target_refs.push(tref.clone());
                    Some(tref)
                }
                CollisionOutcome::UsePath(dst_path) => {
                    copy_file_atomic_verified(src, &dst_path, src_size, is_cancelled)?;
                    created_paths.push(dst_path.clone());
                    let final_size = fs::metadata(&dst_path)?.len();
                    let name = dst_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("")
                        .to_string();
                    let tref = TargetFileRef {
                        name,
                        path: dst_path,
                        size_bytes: final_size,
                    };
                    all_target_refs.push(tref.clone());
                    Some(tref)
                }
            };

            if idx == 0 {
                if let Some(ref tref) = target_ref {
                    if let Some(stem) = Path::new(&tref.name).file_stem().and_then(|s| s.to_str()) {
                        primary_target_stem = stem.to_string();
                    }
                }
            }
        }

        if write_xmp && (asset.xmp_path.is_some() || latest_metadata != CullingMetadata::default())
        {
            if is_cancelled() {
                return Err(IrisError::Cancelled);
            }
            let existing_xml = asset
                .xmp_path
                .as_ref()
                .filter(|p| p.exists())
                .and_then(|p| fs::read_to_string(p).ok());
            let xmp_content = update_or_create_xmp_xml(existing_xml.as_deref(), latest_metadata)?;
            let xmp_name = format!("{primary_target_stem}.xmp");
            let xmp_dst = dest_dir.join(&xmp_name);
            let xmp_existed = xmp_dst.exists();
            write_xml_atomic_to_path(&xmp_dst, &xmp_content)?;
            if !xmp_existed {
                created_paths.push(xmp_dst.clone());
            }
            let size_bytes = fs::metadata(&xmp_dst).map(|m| m.len()).unwrap_or(0);
            all_target_refs.push(TargetFileRef {
                name: xmp_name,
                path: xmp_dst,
                size_bytes,
            });
        }

        Ok(())
    })();

    if let Err(err) = result {
        for created in created_paths {
            let _ = fs::remove_file(created);
        }
        return Err(err);
    }

    Ok(all_target_refs)
}

fn copy_file_atomic_verified(
    src: &Path,
    dst: &Path,
    expected_size: u64,
    is_cancelled: &dyn Fn() -> bool,
) -> IrisResult<()> {
    let parent = dst
        .parent()
        .ok_or_else(|| IrisError::InvalidPath(dst.display().to_string()))?;
    if !parent.exists() {
        fs::create_dir_all(parent)?;
    }
    let file_name = dst
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("copy.bin");
    let pid = std::process::id();
    let seq = COPY_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.iris_tmp-{pid}-{seq}"));

    let write_res = (|| -> IrisResult<()> {
        let mut input = File::open(src)?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        let mut buf = [0u8; 64 * 1024];
        let mut total: u64 = 0;

        loop {
            if is_cancelled() {
                return Err(IrisError::Cancelled);
            }
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            output.write_all(&buf[..n])?;
            total = total.saturating_add(n as u64);
        }
        output.flush()?;
        output.sync_all()?;

        if expected_size > 0 && total != expected_size {
            return Err(IrisError::Culling(format!(
                "Verifica dimensione fallita per {} ({total} != {expected_size})",
                src.display()
            )));
        }

        fs::rename(&tmp_path, dst)?;
        let final_len = fs::metadata(dst)?.len();
        if expected_size > 0 && final_len != expected_size {
            return Err(IrisError::Culling(format!(
                "Verifica finale su disco fallita per {} ({final_len} != {expected_size})",
                dst.display()
            )));
        }
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// Re-synchronizes the `.xmp` sidecar inside `dest_dir` for an asset already backed up in Target.
pub fn sync_xmp_in_target(
    asset: &PhotoAsset,
    updated_meta: CullingMetadata,
    current_target_refs: &[TargetFileRef],
    dest_dir: &Path,
) -> IrisResult<Option<TargetFileRef>> {
    if !dest_dir.exists() {
        return Ok(None);
    }

    let existing_xmp_ref = current_target_refs
        .iter()
        .find(|r| r.name.to_ascii_lowercase().ends_with(".xmp"));

    let existing_xml = existing_xmp_ref
        .and_then(|r| fs::read_to_string(&r.path).ok())
        .or_else(|| {
            asset
                .xmp_path
                .as_ref()
                .and_then(|p| fs::read_to_string(p).ok())
        });

    let new_xml = update_or_create_xmp_xml(existing_xml.as_deref(), updated_meta)?;

    let primary_stem = current_target_refs
        .iter()
        .find(|r| !r.name.to_ascii_lowercase().ends_with(".xmp"))
        .and_then(|r| Path::new(&r.name).file_stem().and_then(|s| s.to_str()))
        .unwrap_or(&asset.stem);

    let target_xmp_name = existing_xmp_ref
        .map(|r| r.name.clone())
        .unwrap_or_else(|| format!("{primary_stem}.xmp"));
    let target_xmp_path = existing_xmp_ref
        .map(|r| r.path.clone())
        .unwrap_or_else(|| dest_dir.join(&target_xmp_name));

    write_xml_atomic_to_path(&target_xmp_path, &new_xml)?;
    let size_bytes = fs::metadata(&target_xmp_path).map(|m| m.len()).unwrap_or(0);
    Ok(Some(TargetFileRef {
        name: target_xmp_name,
        path: target_xmp_path,
        size_bytes,
    }))
}

/// Removes verified Target copies (`media` + `.xmp`), checking exact byte size for media files
/// so unrelated files with modified contents are never deleted silently.
pub fn remove_target_refs_verified(target_refs: &[TargetFileRef]) -> IrisResult<usize> {
    let mut removed = 0usize;
    for tref in target_refs {
        if !tref.path.exists() {
            continue;
        }
        let is_xmp = tref.name.to_ascii_lowercase().ends_with(".xmp");
        let current_len = fs::metadata(&tref.path).map(|m| m.len()).unwrap_or(0);
        if is_xmp || current_len == tref.size_bytes {
            fs::remove_file(&tref.path)?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Reversible culling action stored in `UndoManager`.
#[derive(Debug, Clone)]
pub enum UndoAction {
    MetadataChange {
        asset_id: usize,
        previous: CullingMetadata,
    },
    Trashed {
        index: usize,
        asset: PhotoAsset,
        trashed_paths: Vec<PathBuf>,
    },
    CopiedToSelected {
        asset_ids: Vec<usize>,
        created_paths: Vec<PathBuf>,
    },
    MovedToSelected {
        entries: Vec<(usize, PhotoAsset)>,
        moved_pairs: Vec<(PathBuf, PathBuf)>,
    },
    DirectPickAndCopy {
        asset_id: usize,
        stem: String,
        previous: CullingMetadata,
        updated: CullingMetadata,
        copied_refs: Vec<TargetFileRef>,
    },
    RemovedFromTarget {
        asset_id: usize,
        stem: String,
        removed_refs: Vec<TargetFileRef>,
    },
}

/// Bounded LIFO undo stack (last 30 culling actions).
#[derive(Debug, Default)]
pub struct UndoManager {
    stack: VecDeque<UndoAction>,
}

impl UndoManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, action: UndoAction) {
        if self.stack.len() >= MAX_UNDO_STACK {
            self.stack.pop_front();
        }
        self.stack.push_back(action);
    }

    pub fn pop(&mut self) -> Option<UndoAction> {
        self.stack.pop_back()
    }

    pub fn is_empty(&self) -> bool {
        self.stack.is_empty()
    }

    pub fn clear(&mut self) {
        self.stack.clear();
    }
}

/// Reverses a `CopiedToSelected` or `MovedToSelected` filesystem operation.
pub fn undo_selected_transfer(moved_pairs: &[(PathBuf, PathBuf)], is_move: bool) -> IrisResult<()> {
    if is_move {
        for (orig_src, dest_path) in moved_pairs {
            if dest_path.exists() {
                move_file_cross_fs(dest_path, orig_src)?;
            }
        }
    } else {
        for (_, created_path) in moved_pairs {
            if created_path.exists() {
                fs::remove_file(created_path)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::AssetKind;

    fn make_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("iris_culling_test_{name}_{nanos}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn test_copy_and_move_to_selected_with_collisions() {
        let dir = make_temp_dir("selected");
        let raw = dir.join("DSCF1001.RAF");
        let jpg = dir.join("DSCF1001.JPG");
        let xmp = dir.join("DSCF1001.xmp");

        fs::write(&raw, b"raw-bytes-12345").expect("write raw");
        fs::write(&jpg, b"jpg-bytes-12345").expect("write jpg");
        fs::write(&xmp, b"<xmp/>").expect("write xmp");

        let asset = PhotoAsset {
            id: 0,
            stem: "DSCF1001".to_string(),
            raw_path: Some(raw.clone()),
            jpg_path: Some(jpg.clone()),
            xmp_path: Some(xmp.clone()),
            kind: AssetKind::RawPlusJpg,
            file_size_bytes: 36,
            modified_ts: 0,
            culling: CullingMetadata::default(),
        };

        // 1. Copy pair into Selezionate/
        let report1 = copy_to_selected(std::slice::from_ref(&asset), &dir).expect("copy 1");
        assert_eq!(report1.transferred_assets, 1);
        assert_eq!(report1.transferred_files, 3);
        let sel_dir = dir.join(SELECTED_DIR_NAME);
        assert!(sel_dir.join("DSCF1001.RAF").exists());
        assert!(sel_dir.join("DSCF1001.JPG").exists());
        assert!(sel_dir.join("DSCF1001.xmp").exists());

        // 2. Identical copy should skip without overwriting
        let report2 = copy_to_selected(std::slice::from_ref(&asset), &dir).expect("copy 2 skip");
        assert_eq!(report2.transferred_files, 0);

        // 3. Different size at source should create suffixed _1 copy
        fs::write(&jpg, b"jpg-modified-different-size").expect("modify jpg");
        let report3 = copy_to_selected(std::slice::from_ref(&asset), &dir).expect("copy 3 suffix");
        assert_eq!(report3.transferred_files, 1);
        assert!(sel_dir.join("DSCF1001_1.JPG").exists());

        // 4. Move a fresh RAW+JPG+XMP pair removes originals
        let raw2 = dir.join("DSCF1002.RAF");
        let jpg2 = dir.join("DSCF1002.JPG");
        let xmp2 = dir.join("DSCF1002.xmp");
        fs::write(&raw2, b"raw2").expect("write raw2");
        fs::write(&jpg2, b"jpg2").expect("write jpg2");
        fs::write(&xmp2, b"<xmp/>").expect("write xmp2");
        let asset2 = PhotoAsset {
            id: 1,
            stem: "DSCF1002".to_string(),
            raw_path: Some(raw2.clone()),
            jpg_path: Some(jpg2.clone()),
            xmp_path: Some(xmp2.clone()),
            kind: AssetKind::RawPlusJpg,
            file_size_bytes: 14,
            modified_ts: 0,
            culling: CullingMetadata::default(),
        };
        let report4 = move_to_selected(std::slice::from_ref(&asset2), &dir).expect("move");
        assert_eq!(report4.moved_asset_ids, vec![1]);
        assert!(!raw2.exists());
        assert!(!jpg2.exists());
        assert!(!xmp2.exists());
        assert!(sel_dir.join("DSCF1002.RAF").exists());
        assert!(sel_dir.join("DSCF1002.JPG").exists());
        assert!(sel_dir.join("DSCF1002.xmp").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_copy_to_custom_target_dir_and_same_dir_guard() {
        let dir = make_temp_dir("custom_target");
        let custom_dest = dir.join("custom_picks");
        let raw = dir.join("DSCF2001.RAF");
        let xmp = dir.join("DSCF2001.xmp");
        fs::write(&raw, b"raw-custom").expect("write raw");
        fs::write(&xmp, b"<xmp/>").expect("write xmp");

        let asset = PhotoAsset {
            id: 0,
            stem: "DSCF2001".to_string(),
            raw_path: Some(raw.clone()),
            jpg_path: None,
            xmp_path: Some(xmp.clone()),
            kind: AssetKind::RawOnly,
            file_size_bytes: 16,
            modified_ts: 0,
            culling: CullingMetadata::default(),
        };

        let report = copy_to_target_dir(std::slice::from_ref(&asset), &custom_dest)
            .expect("copy to custom dir");
        assert_eq!(report.transferred_files, 2);
        assert!(custom_dest.join("DSCF2001.RAF").exists());
        assert!(custom_dest.join("DSCF2001.xmp").exists());
        assert!(raw.exists());

        // Same directory guard must reject self-copy
        let err = copy_to_target_dir(std::slice::from_ref(&asset), &dir)
            .expect_err("same dir should error");
        assert!(err.to_string().contains("sorgente"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_windows_trash_path_normalization() {
        assert_eq!(
            normalize_windows_trash_path(Path::new(r"\\?\C:\Users\Marco\Foto\DSCF0001.RAF")),
            normalize_windows_trash_path(Path::new("c:/users/marco/foto/dscf0001.raf"))
        );
    }

    #[test]
    fn test_direct_target_copy_sync_xmp_and_verified_removal() {
        use crate::core::types::PickFlag;
        use crate::core::xmp::read_xmp;
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = make_temp_dir("direct_target");
        let src_dir = dir.join("src");
        let target_dir = dir.join("target");
        fs::create_dir_all(&src_dir).expect("mkdir src");

        let raw = src_dir.join("DSCF3001.RAF");
        let jpg = src_dir.join("DSCF3001.JPG");
        fs::write(&raw, vec![7u8; 2048]).expect("write raw");
        fs::write(&jpg, vec![8u8; 512]).expect("write jpg");

        let asset = PhotoAsset {
            id: 10,
            stem: "DSCF3001".to_string(),
            raw_path: Some(raw.clone()),
            jpg_path: Some(jpg.clone()),
            xmp_path: None,
            kind: AssetKind::RawPlusJpg,
            file_size_bytes: 2560,
            modified_ts: 0,
            culling: CullingMetadata::default(),
        };

        // 1. Direct copy with include_jpg = false copies only RAW + XMP
        let meta = CullingMetadata {
            rating: 4,
            pick: PickFlag::Picked,
        };
        let refs =
            copy_single_asset_to_target_verified(&asset, false, true, meta, &target_dir, &|| false)
                .expect("direct copy");
        assert!(target_dir.join("DSCF3001.RAF").exists());
        assert!(!target_dir.join("DSCF3001.JPG").exists());
        assert!(target_dir.join("DSCF3001.xmp").exists());
        assert_eq!(
            read_xmp(&target_dir.join("DSCF3001.xmp")).expect("read target xmp"),
            meta
        );

        // 2. Sync XMP updates target XMP in place
        let updated_meta = CullingMetadata {
            rating: 5,
            pick: PickFlag::Picked,
        };
        let synced = sync_xmp_in_target(&asset, updated_meta, &refs, &target_dir)
            .expect("sync xmp")
            .expect("synced ref");
        assert_eq!(synced.name, "DSCF3001.xmp");
        assert_eq!(
            read_xmp(&target_dir.join("DSCF3001.xmp")).expect("re-read target xmp"),
            updated_meta
        );

        // 3. Verified removal refuses to delete media whose size changed, deletes matching refs
        let mut refs_with_tamper = refs.clone();
        fs::write(target_dir.join("DSCF3001.RAF"), b"tampered-different-size").expect("tamper");
        let removed_count = remove_target_refs_verified(&refs_with_tamper).expect("remove");
        // Only XMP was deleted because RAF size changed
        assert_eq!(removed_count, 1);
        assert!(target_dir.join("DSCF3001.RAF").exists());
        assert!(!target_dir.join("DSCF3001.xmp").exists());

        // Restore exact size and verify full removal
        fs::write(target_dir.join("DSCF3001.RAF"), vec![7u8; 2048]).expect("restore size");
        refs_with_tamper.retain(|r| r.name == "DSCF3001.RAF");
        assert_eq!(
            remove_target_refs_verified(&refs_with_tamper).expect("remove matching"),
            1
        );
        assert!(!target_dir.join("DSCF3001.RAF").exists());

        // 4. Cancellation during copy cleans up temp & created files
        let cancel_flag = AtomicBool::new(true);
        let cancel_err =
            copy_single_asset_to_target_verified(&asset, true, true, meta, &target_dir, &|| {
                cancel_flag.load(Ordering::Relaxed)
            })
            .expect_err("cancelled copy must err");
        assert!(matches!(cancel_err, IrisError::Cancelled));
        assert!(!target_dir.join("DSCF3001.RAF").exists());
        assert!(!target_dir.join("DSCF3001.JPG").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_direct_target_copy_collision_propagates_suffix_to_xmp() {
        use crate::core::types::PickFlag;

        let dir = make_temp_dir("target_collision_xmp");
        let src_dir = dir.join("src");
        let target_dir = dir.join("target");
        fs::create_dir_all(&src_dir).expect("mkdir src");
        fs::create_dir_all(&target_dir).expect("mkdir target");

        let raw = src_dir.join("DSCF4001.RAF");
        fs::write(&raw, vec![1u8; 1024]).expect("write raw");
        // Existing file with same name but different size
        fs::write(target_dir.join("DSCF4001.RAF"), vec![2u8; 500]).expect("existing collide");

        let asset = PhotoAsset {
            id: 11,
            stem: "DSCF4001".to_string(),
            raw_path: Some(raw),
            jpg_path: None,
            xmp_path: None,
            kind: AssetKind::RawOnly,
            file_size_bytes: 1024,
            modified_ts: 0,
            culling: CullingMetadata::default(),
        };

        let meta = CullingMetadata {
            rating: 3,
            pick: PickFlag::Picked,
        };
        let refs =
            copy_single_asset_to_target_verified(&asset, false, true, meta, &target_dir, &|| false)
                .expect("copy with collision");
        let names: Vec<&str> = refs.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["DSCF4001_1.RAF", "DSCF4001_1.xmp"]);
        assert!(target_dir.join("DSCF4001_1.RAF").exists());
        assert!(target_dir.join("DSCF4001_1.xmp").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_direct_target_copy_backup_first_skips_xmp() {
        use crate::core::types::PickFlag;

        let dir = make_temp_dir("backup_first_no_xmp");
        let src_dir = dir.join("src");
        let target_dir = dir.join("target");
        fs::create_dir_all(&src_dir).expect("mkdir src");

        let raw = src_dir.join("DSCF5001.RAF");
        let xmp = src_dir.join("DSCF5001.xmp");
        fs::write(&raw, vec![4u8; 1024]).expect("write raw");
        fs::write(&xmp, b"<x:xmpmeta/>").expect("write xmp");

        let asset = PhotoAsset {
            id: 12,
            stem: "DSCF5001".to_string(),
            raw_path: Some(raw),
            jpg_path: None,
            xmp_path: Some(xmp),
            kind: AssetKind::RawOnly,
            file_size_bytes: 1024,
            modified_ts: 0,
            culling: CullingMetadata::default(),
        };

        let meta = CullingMetadata {
            rating: 5,
            pick: PickFlag::Picked,
        };
        let refs =
            copy_single_asset_to_target_verified(&asset, false, false, meta, &target_dir, &|| {
                false
            })
            .expect("backup-first copy");
        let names: Vec<&str> = refs.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["DSCF5001.RAF"]);
        assert!(target_dir.join("DSCF5001.RAF").exists());
        assert!(!target_dir.join("DSCF5001.xmp").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
