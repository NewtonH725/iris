use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::core::types::{CullingMetadata, IrisError, IrisResult, PhotoAsset};

pub const SELECTED_DIR_NAME: &str = "Selezionate";
const MAX_UNDO_STACK: usize = 30;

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
                CollisionOutcome::SkipIdentical => continue,
                CollisionOutcome::UsePath(p) => p,
            };

            if move_files {
                move_file_cross_fs(&src, &target_dest)?;
            } else {
                fs::copy(&src, &target_dest)?;
            }

            report.transferred_files += 1;
            report.file_pairs.push((src, target_dest));
            asset_touched = true;
        }

        if asset_touched {
            report.transferred_assets += 1;
            if move_files {
                report.moved_asset_ids.push(asset.id);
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
        created_paths: Vec<PathBuf>,
    },
    MovedToSelected {
        entries: Vec<(usize, PhotoAsset)>,
        moved_pairs: Vec<(PathBuf, PathBuf)>,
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
}
