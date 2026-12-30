use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::time::UNIX_EPOCH;

use rayon::prelude::*;

use crate::core::types::{AssetKind, CullingMetadata, IrisError, IrisResult, PhotoAsset};
use crate::core::xmp::read_xmp;

pub const DEFAULT_DEFER_XMP_THRESHOLD: usize = 8;
const MAX_SCAN_DEPTH: usize = 32;
const MAX_SCANNED_GROUPS: usize = 200_000;

static NEXT_ASSET_ID: AtomicUsize = AtomicUsize::new(1);

const RAW_EXTENSIONS: &[&str] = &[
    "raf", "dng", "arw", "nef", "cr2", "cr3", "orf", "rw2", "pef", "srw", "rwl", "3fr",
];

const STANDARD_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp"];

/// Sorting mode for scanned photo assets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortOrder {
    #[default]
    NaturalName,
    ModifiedTime,
}

/// Result of scanning a directory or single file path.
#[derive(Debug, Clone)]
pub struct ScanResult {
    pub directory: PathBuf,
    pub assets: Vec<PhotoAsset>,
    pub selected_index: Option<usize>,
    pub needs_background_xmp_hydration: bool,
}

/// Returns true if the extension (case-insensitive) is a supported RAW format.
pub fn is_raw_extension(ext: &str) -> bool {
    let lower = ext.to_ascii_lowercase();
    RAW_EXTENSIONS.contains(&lower.as_str())
}

/// Returns true if the extension (case-insensitive) is a supported standard image format.
pub fn is_standard_extension(ext: &str) -> bool {
    let lower = ext.to_ascii_lowercase();
    STANDARD_EXTENSIONS.contains(&lower.as_str())
}

/// Scans a directory or a single file (scanning its parent directory and returning its index).
pub fn scan_path(target: &Path, sort_order: SortOrder) -> IrisResult<ScanResult> {
    scan_path_with_options(target, sort_order, None)
}

/// Scans a directory or a single file immediately without reading `.xmp` sidecar contents.
/// Sets `needs_background_xmp_hydration = true` whenever any asset has an associated `.xmp`.
pub fn scan_path_fast(
    target: &Path,
    sort_order: SortOrder,
    excluded_dir: Option<&Path>,
) -> IrisResult<ScanResult> {
    scan_path_with_exclusions(target, sort_order, Some(0), excluded_dir)
}

/// Scans a directory (recursively) or a single file, optionally deferring XMP parsing when
/// the scan contains more than `defer_xmp_threshold` `.xmp` sidecars so opening large sessions is instant.
pub fn scan_path_with_options(
    target: &Path,
    sort_order: SortOrder,
    defer_xmp_threshold: Option<usize>,
) -> IrisResult<ScanResult> {
    scan_path_with_exclusions(target, sort_order, defer_xmp_threshold, None)
}

/// Scans a directory (recursively) or a single file (non-recursively), optionally deferring XMP
/// parsing and excluding a specific directory (e.g., an active Target subfolder).
pub fn scan_path_with_exclusions(
    target: &Path,
    sort_order: SortOrder,
    defer_xmp_threshold: Option<usize>,
    excluded_dir: Option<&Path>,
) -> IrisResult<ScanResult> {
    if !target.exists() {
        return Err(IrisError::InvalidPath(target.display().to_string()));
    }

    let (dir, target_file, recursive) = if target.is_file() {
        let parent = target
            .parent()
            .ok_or_else(|| IrisError::InvalidPath(target.display().to_string()))?;
        (parent.to_path_buf(), Some(target.to_path_buf()), false)
    } else if target.is_dir() {
        (target.to_path_buf(), None, true)
    } else {
        return Err(IrisError::InvalidPath(target.display().to_string()));
    };

    struct PendingGroup {
        stem: String,
        raw_path: Option<PathBuf>,
        jpg_path: Option<PathBuf>,
        xmp_path: Option<PathBuf>,
        file_size_bytes: u64,
        modified_ts: i64,
    }

    let root_canon = fs::canonicalize(&dir).ok();
    let excluded_canon = excluded_dir
        .and_then(|p| fs::canonicalize(p).ok())
        .filter(|c| root_canon.as_ref() != Some(c));
    let excluded_raw = excluded_dir.filter(|p| {
        if let Some(ref rc) = root_canon {
            fs::canonicalize(p).ok().as_ref() != Some(rc)
        } else {
            *p != dir
        }
    });

    let mut all_groups: Vec<PendingGroup> = Vec::new();
    let mut total_xmp_sidecars: usize = 0;
    let mut dir_stack: Vec<(PathBuf, usize)> = vec![(dir.clone(), 0)];

    while let Some((current_dir, depth)) = dir_stack.pop() {
        if all_groups.len() >= MAX_SCANNED_GROUPS {
            break;
        }
        let read_dir = match fs::read_dir(&current_dir) {
            Ok(rd) => rd,
            Err(err) => {
                if current_dir == dir {
                    return Err(err.into());
                }
                continue;
            }
        };

        let mut groups: HashMap<String, PendingGroup> = HashMap::new();
        let mut xmp_sidecars: HashMap<String, PathBuf> = HashMap::new();

        for entry_res in read_dir {
            let entry = match entry_res {
                Ok(e) => e,
                Err(_) => continue,
            };
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };

            if ft.is_dir() {
                if !recursive || depth >= MAX_SCAN_DEPTH {
                    continue;
                }
                let is_hidden = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with('.'))
                    .unwrap_or(false);
                if is_hidden {
                    continue;
                }
                let is_excluded = excluded_raw.map(|ex| ex == path).unwrap_or(false)
                    || excluded_canon
                        .as_ref()
                        .and_then(|ec| fs::canonicalize(&path).ok().map(|pc| &pc == ec))
                        .unwrap_or(false);
                if !is_excluded {
                    dir_stack.push((path, depth + 1));
                }
                continue;
            }

            if ft.is_symlink() {
                // Only allow file symlinks whose canonical target stays strictly inside the scanned root.
                if !path.is_file() {
                    continue;
                }
                let allowed_symlink = match (&root_canon, fs::canonicalize(&path)) {
                    (Some(rc), Ok(target_canon)) => target_canon.starts_with(rc),
                    _ => false,
                };
                if !allowed_symlink {
                    continue;
                }
            } else if !ft.is_file() {
                continue;
            }

            let ext = match path.extension().and_then(|e| e.to_str()) {
                Some(e) => e.to_ascii_lowercase(),
                None => continue,
            };

            let stem = match path.file_stem().and_then(|s| s.to_str()) {
                Some(s) if !s.is_empty() => s.to_string(),
                _ => continue,
            };
            let key = stem.to_ascii_lowercase();

            if ext == "xmp" {
                let inner_path = Path::new(&stem);
                if let (Some(inner_ext), Some(inner_stem)) = (
                    inner_path.extension().and_then(|e| e.to_str()),
                    inner_path.file_stem().and_then(|s| s.to_str()),
                ) {
                    if !inner_stem.is_empty()
                        && (is_raw_extension(inner_ext) || is_standard_extension(inner_ext))
                    {
                        let base_key = inner_stem.to_ascii_lowercase();
                        xmp_sidecars.entry(base_key).or_insert(path);
                        continue;
                    }
                }
                xmp_sidecars.insert(key, path);
                continue;
            }

            let is_raw = is_raw_extension(&ext);
            let is_std = is_standard_extension(&ext);
            if !is_raw && !is_std {
                continue;
            }

            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            let size = meta.len();
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);

            let group = groups.entry(key).or_insert_with(|| PendingGroup {
                stem: stem.clone(),
                raw_path: None,
                jpg_path: None,
                xmp_path: None,
                file_size_bytes: 0,
                modified_ts: mtime,
            });

            group.file_size_bytes = group.file_size_bytes.saturating_add(size);
            if mtime > group.modified_ts {
                group.modified_ts = mtime;
            }

            if is_raw {
                group.raw_path = Some(path);
            } else if is_std {
                // Prefer jpg/jpeg over png/webp if multiple standard files share a stem
                let replace_std = match &group.jpg_path {
                    None => true,
                    Some(existing) => {
                        let existing_ext = existing
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.to_ascii_lowercase())
                            .unwrap_or_default();
                        (ext == "jpg" || ext == "jpeg")
                            && existing_ext != "jpg"
                            && existing_ext != "jpeg"
                    }
                };
                if replace_std {
                    group.jpg_path = Some(path);
                }
            }
        }

        total_xmp_sidecars = total_xmp_sidecars.saturating_add(xmp_sidecars.len());

        // Attach XMP sidecars scoped to this directory
        for (key, xmp_path) in xmp_sidecars {
            if let Some(group) = groups.get_mut(&key) {
                group.xmp_path = Some(xmp_path);
            }
        }

        all_groups.extend(groups.into_values());
    }

    let defer_xmp = defer_xmp_threshold
        .map(|thresh| total_xmp_sidecars > thresh)
        .unwrap_or(false);

    let mut has_any_attached_xmp = false;
    let mut assets: Vec<PhotoAsset> = all_groups
        .into_iter()
        .filter_map(|g| {
            let kind = match (&g.raw_path, &g.jpg_path) {
                (Some(_), Some(_)) => AssetKind::RawPlusJpg,
                (Some(_), None) => AssetKind::RawOnly,
                (None, Some(_)) => AssetKind::JpgOnly,
                (None, None) => return None,
            };
            if g.xmp_path.is_some() {
                has_any_attached_xmp = true;
            }
            let culling = if defer_xmp {
                CullingMetadata::default()
            } else {
                g.xmp_path
                    .as_deref()
                    .and_then(|p| read_xmp(p).ok())
                    .unwrap_or_default()
            };

            Some(PhotoAsset {
                id: 0,
                stem: g.stem,
                raw_path: g.raw_path,
                jpg_path: g.jpg_path,
                xmp_path: g.xmp_path,
                kind,
                file_size_bytes: g.file_size_bytes,
                modified_ts: g.modified_ts,
                culling,
            })
        })
        .collect();

    sort_assets(&dir, &mut assets, sort_order);

    for asset in &mut assets {
        asset.id = NEXT_ASSET_ID.fetch_add(1, AtomicOrdering::Relaxed);
    }

    let selected_index = target_file.and_then(|tf| {
        let canonical_target = fs::canonicalize(&tf).unwrap_or(tf);
        assets.iter().position(|a| {
            a.raw_path
                .as_ref()
                .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()) == canonical_target)
                .unwrap_or(false)
                || a.jpg_path
                    .as_ref()
                    .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()) == canonical_target)
                    .unwrap_or(false)
        })
    });

    Ok(ScanResult {
        directory: dir,
        assets,
        selected_index,
        needs_background_xmp_hydration: defer_xmp && has_any_attached_xmp,
    })
}

/// Sorts an asset slice in-place by `SortOrder` relative to `root_dir`.
pub fn sort_assets(root_dir: &Path, assets: &mut [PhotoAsset], sort_order: SortOrder) {
    match sort_order {
        SortOrder::NaturalName => {
            assets.sort_by(|a, b| {
                let rel_a = relative_parent_key(root_dir, a);
                let rel_b = relative_parent_key(root_dir, b);
                natural_cmp(&rel_a, &rel_b).then_with(|| natural_cmp(&a.stem, &b.stem))
            });
        }
        SortOrder::ModifiedTime => {
            assets.sort_by(|a, b| {
                let rel_a = relative_parent_key(root_dir, a);
                let rel_b = relative_parent_key(root_dir, b);
                a.modified_ts
                    .cmp(&b.modified_ts)
                    .then_with(|| natural_cmp(&rel_a, &rel_b))
                    .then_with(|| natural_cmp(&a.stem, &b.stem))
            });
        }
    }
}

/// Sorts an asset slice in-place by `SortOrder` relative to `root_dir` (ascending or descending).
pub fn sort_assets_with_direction(
    root_dir: &Path,
    assets: &mut [PhotoAsset],
    sort_order: SortOrder,
    descending: bool,
) {
    sort_assets(root_dir, assets, sort_order);
    if descending {
        assets.reverse();
    }
}

/// Returns the normalized relative subfolder path (`""` if in root) for display.
pub fn relative_parent_display(root_dir: &Path, asset: &PhotoAsset) -> String {
    relative_parent_key(root_dir, asset)
}

fn relative_parent_key(root: &Path, asset: &PhotoAsset) -> String {
    let Some(parent) = asset.primary_path().and_then(|p| p.parent()) else {
        return String::new();
    };
    let Ok(rel) = parent.strip_prefix(root) else {
        return String::new();
    };
    let s = rel.to_string_lossy();
    if std::path::MAIN_SEPARATOR != '/' {
        s.replace(std::path::MAIN_SEPARATOR, "/")
    } else {
        s.into_owned()
    }
}

/// Reads `.xmp` sidecars in parallel using a bounded 4-thread pool for background hydration.
pub fn read_xmp_batch(assets: &[PhotoAsset]) -> Vec<(usize, CullingMetadata)> {
    let with_xmp: Vec<(usize, &Path)> = assets
        .iter()
        .filter_map(|a| a.xmp_path.as_deref().map(|p| (a.id, p)))
        .collect();
    if with_xmp.is_empty() {
        return Vec::new();
    }

    let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build();
    match pool {
        Ok(p) => p.install(|| {
            with_xmp
                .par_iter()
                .map(|&(id, path)| (id, read_xmp(path).unwrap_or_default()))
                .collect()
        }),
        Err(_) => with_xmp
            .iter()
            .map(|&(id, path)| (id, read_xmp(path).unwrap_or_default()))
            .collect(),
    }
}

/// Reads `.xmp` sidecars in parallel batches of `batch_size` using a single bounded 4-thread pool,
/// invoking `on_batch` after each chunk so the UI can update progressively.
pub fn read_xmp_batch_stream<F>(assets: &[PhotoAsset], batch_size: usize, mut on_batch: F)
where
    F: FnMut(Vec<(usize, CullingMetadata)>) -> bool,
{
    let with_xmp: Vec<(usize, &Path)> = assets
        .iter()
        .filter_map(|a| a.xmp_path.as_deref().map(|p| (a.id, p)))
        .collect();
    if with_xmp.is_empty() {
        return;
    }

    let chunk_size = batch_size.max(1);
    let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build();
    for chunk in with_xmp.chunks(chunk_size) {
        let batch = match pool {
            Ok(ref p) => p.install(|| {
                chunk
                    .par_iter()
                    .map(|&(id, path)| (id, read_xmp(path).unwrap_or_default()))
                    .collect::<Vec<_>>()
            }),
            Err(_) => chunk
                .iter()
                .map(|&(id, path)| (id, read_xmp(path).unwrap_or_default()))
                .collect::<Vec<_>>(),
        };
        if !on_batch(batch) {
            break;
        }
    }
}

/// Natural case-insensitive comparison (`IMG_2` before `IMG_10`).
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut it_a = a.bytes().peekable();
    let mut it_b = b.bytes().peekable();

    loop {
        match (it_a.peek().copied(), it_b.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ca), Some(cb)) => {
                if ca.is_ascii_digit() && cb.is_ascii_digit() {
                    let (num_a, len_a) = take_number(&mut it_a);
                    let (num_b, len_b) = take_number(&mut it_b);
                    match num_a.cmp(&num_b) {
                        Ordering::Equal => {
                            // Shorter zero-padded representation sorts first if numerically equal
                            match len_a.cmp(&len_b) {
                                Ordering::Equal => continue,
                                non_eq => return non_eq,
                            }
                        }
                        non_eq => return non_eq,
                    }
                } else {
                    it_a.next();
                    it_b.next();
                    let la = ca.to_ascii_lowercase();
                    let lb = cb.to_ascii_lowercase();
                    match la.cmp(&lb) {
                        Ordering::Equal => continue,
                        non_eq => return non_eq,
                    }
                }
            }
        }
    }
}

fn take_number<I>(iter: &mut std::iter::Peekable<I>) -> (u128, usize)
where
    I: Iterator<Item = u8>,
{
    let mut val: u128 = 0;
    let mut len: usize = 0;
    while let Some(&c) = iter.peek() {
        if c.is_ascii_digit() {
            iter.next();
            len += 1;
            val = val.saturating_mul(10).saturating_add((c - b'0') as u128);
        } else {
            break;
        }
    }
    (val, len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("iris_test_{name}_{nanos}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn test_natural_ordering() {
        let mut names = vec!["IMG_10", "IMG_2", "IMG_1", "img_20", "IMG_3"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, vec!["IMG_1", "IMG_2", "IMG_3", "IMG_10", "img_20"]);
    }

    #[test]
    fn test_raw_plus_jpg_grouping_and_xmp() {
        let dir = make_temp_dir("grouping");
        fs::write(dir.join("DSCF0002.RAF"), b"raw2").expect("write raf");
        fs::write(dir.join("dscf0002.jpg"), b"jpg2").expect("write jpg");
        fs::write(dir.join("DSCF0002.xmp"), b"xmp2").expect("write xmp");
        fs::write(dir.join("DSCF0010.NEF"), b"raw10").expect("write nef");
        fs::write(dir.join("DSCF0001.JPG"), b"jpg1").expect("write jpg1");
        fs::write(dir.join("notes.txt"), b"ignore").expect("write txt");

        let res = scan_path(&dir.join("dscf0002.jpg"), SortOrder::NaturalName).expect("scan");
        assert_eq!(res.assets.len(), 3);
        assert_eq!(res.assets[0].stem, "DSCF0001");
        assert_eq!(res.assets[0].kind, AssetKind::JpgOnly);
        assert_eq!(res.assets[1].kind, AssetKind::RawPlusJpg);
        assert!(res.assets[1].raw_path.is_some());
        assert!(res.assets[1].jpg_path.is_some());
        assert!(res.assets[1].xmp_path.is_some());
        assert_eq!(res.selected_index, Some(1));
        assert_eq!(res.assets[2].stem, "DSCF0010");
        assert_eq!(res.assets[2].kind, AssetKind::RawOnly);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_darktable_double_extension_xmp_sidecar() {
        use crate::core::types::PickFlag;

        let dir = make_temp_dir("darktable_xmp");
        fs::write(dir.join("DSCF0005.RAF"), b"raw5").expect("write raf");
        fs::write(
            dir.join("DSCF0005.RAF.xmp"),
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
    xmlns:xmp="http://ns.adobe.com/xap/1.0/"
    xmlns:digiKam="http://www.digikam.org/ns/1.0/"
    xmp:Rating="4"
    digiKam:PickLabel="3"/>
 </rdf:RDF>
</x:xmpmeta>"#,
        )
        .expect("write darktable xmp");

        let res = scan_path(&dir, SortOrder::NaturalName).expect("scan");
        assert_eq!(res.assets.len(), 1);
        assert_eq!(
            res.assets[0].xmp_path.as_deref(),
            Some(dir.join("DSCF0005.RAF.xmp").as_path())
        );
        assert_eq!(res.assets[0].culling.rating, 4);
        assert_eq!(res.assets[0].culling.pick, PickFlag::Picked);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_deferred_xmp_hydration_and_batch_read() {
        use crate::core::types::PickFlag;

        let dir = make_temp_dir("deferred_xmp");
        for i in 1..=10 {
            let stem = format!("DSCF{:04}", i);
            fs::write(dir.join(format!("{stem}.RAF")), b"raw").expect("write raw");
            let rating = (i % 5) + 1;
            let pick_val = if i % 2 == 0 { 3 } else { 1 };
            fs::write(
                dir.join(format!("{stem}.xmp")),
                format!(
                    r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
    xmlns:xmp="http://ns.adobe.com/xap/1.0/"
    xmlns:digiKam="http://www.digikam.org/ns/1.0/"
    xmp:Rating="{rating}"
    digiKam:PickLabel="{pick_val}"/>
 </rdf:RDF>
</x:xmpmeta>"#
                ),
            )
            .expect("write xmp");
        }

        // With threshold = 8 and 10 XMPs, initial scan must defer XMP parsing
        let fast_scan = scan_path_with_options(
            &dir,
            SortOrder::NaturalName,
            Some(DEFAULT_DEFER_XMP_THRESHOLD),
        )
        .expect("fast scan");
        assert!(fast_scan.needs_background_xmp_hydration);
        assert_eq!(fast_scan.assets.len(), 10);
        assert!(fast_scan
            .assets
            .iter()
            .all(|a| a.culling == CullingMetadata::default()));

        // Background batch reader loads exact metadata for all 10 assets
        let hydrated = read_xmp_batch(&fast_scan.assets);
        assert_eq!(hydrated.len(), 10);
        for (idx, asset) in fast_scan.assets.iter().enumerate() {
            let (_, meta) = hydrated
                .iter()
                .find(|(id, _)| *id == asset.id)
                .expect("hydrated entry");
            let i = idx + 1;
            assert_eq!(meta.rating, ((i % 5) + 1) as u8);
            assert_eq!(
                meta.pick,
                if i % 2 == 0 {
                    PickFlag::Picked
                } else {
                    PickFlag::Rejected
                }
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_recursive_subdirectory_scan_and_ordering() {
        let dir = make_temp_dir("recursive_scan");
        fs::create_dir_all(dir.join("sub_10")).expect("mkdir sub_10");
        fs::create_dir_all(dir.join("sub_2/nested")).expect("mkdir sub_2/nested");
        fs::create_dir_all(dir.join("empty_dir")).expect("mkdir empty_dir");
        fs::create_dir_all(dir.join("docs_only")).expect("mkdir docs_only");

        fs::write(dir.join("root_img.jpg"), b"root").expect("write root");
        fs::write(dir.join("sub_2/a.raf"), b"sub2a").expect("write sub2a");
        fs::write(dir.join("sub_2/nested/b.jpg"), b"nestedb").expect("write nestedb");
        fs::write(dir.join("sub_10/c.dng"), b"sub10c").expect("write sub10c");
        fs::write(dir.join("docs_only/readme.txt"), b"txt").expect("write txt");

        let res = scan_path(&dir, SortOrder::NaturalName).expect("scan");
        let stems: Vec<&str> = res.assets.iter().map(|a| a.stem.as_str()).collect();
        assert_eq!(stems, vec!["root_img", "a", "b", "c"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_same_stem_across_subdirectories_not_merged() {
        let dir = make_temp_dir("same_stem_subdirs");
        fs::create_dir_all(dir.join("day1")).expect("mkdir day1");
        fs::create_dir_all(dir.join("day2")).expect("mkdir day2");

        fs::write(dir.join("day1/IMG_0001.RAF"), b"raw1").expect("write raw1");
        fs::write(dir.join("day2/IMG_0001.JPG"), b"jpg2").expect("write jpg2");
        fs::write(
            dir.join("day2/IMG_0001.xmp"),
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
    xmlns:xmp="http://ns.adobe.com/xap/1.0/"
    xmp:Rating="5"/>
 </rdf:RDF>
</x:xmpmeta>"#,
        )
        .expect("write xmp2");

        let res = scan_path(&dir, SortOrder::NaturalName).expect("scan");
        assert_eq!(res.assets.len(), 2);
        assert_eq!(res.assets[0].kind, AssetKind::RawOnly);
        assert!(res.assets[0].xmp_path.is_none());
        assert_eq!(res.assets[1].kind, AssetKind::JpgOnly);
        assert!(res.assets[1].xmp_path.is_some());
        assert_eq!(res.assets[1].culling.rating, 5);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_hidden_and_excluded_subdirectories_skipped() {
        let dir = make_temp_dir("hidden_excluded");
        let hidden = dir.join(".hidden");
        let selected = dir.join("Selezionate");
        fs::create_dir_all(&hidden).expect("mkdir hidden");
        fs::create_dir_all(&selected).expect("mkdir selected");

        fs::write(dir.join("IMG_01.JPG"), b"root").expect("write root");
        fs::write(hidden.join("IMG_02.JPG"), b"hid").expect("write hidden");
        fs::write(selected.join("IMG_03.JPG"), b"sel").expect("write selected");

        let res = scan_path_with_exclusions(&dir, SortOrder::NaturalName, None, Some(&selected))
            .expect("scan with exclusion");
        assert_eq!(res.assets.len(), 1);
        assert_eq!(res.assets[0].stem, "IMG_01");

        // Opening the excluded folder directly as target must still scan it
        let res_direct =
            scan_path_with_exclusions(&selected, SortOrder::NaturalName, None, Some(&selected))
                .expect("scan direct");
        assert_eq!(res_direct.assets.len(), 1);
        assert_eq!(res_direct.assets[0].stem, "IMG_03");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_single_file_scan_is_non_recursive() {
        let dir = make_temp_dir("single_file_non_rec");
        fs::create_dir_all(dir.join("sub")).expect("mkdir sub");
        let root_file = dir.join("IMG_01.JPG");
        fs::write(&root_file, b"root").expect("write root");
        fs::write(dir.join("sub/IMG_02.JPG"), b"sub").expect("write sub");

        let res = scan_path(&root_file, SortOrder::NaturalName).expect("scan single file");
        assert_eq!(res.assets.len(), 1);
        assert_eq!(res.assets[0].stem, "IMG_01");
        assert_eq!(res.selected_index, Some(0));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_symlink_directory_cycle_ignored() {
        use std::os::unix::fs::symlink;

        let dir = make_temp_dir("symlink_cycle");
        let sub = dir.join("sub");
        fs::create_dir_all(&sub).expect("mkdir sub");
        fs::write(dir.join("IMG_01.JPG"), b"root").expect("write root");
        fs::write(sub.join("IMG_02.JPG"), b"sub").expect("write sub");
        symlink(&dir, sub.join("loop_to_root")).expect("create symlink cycle");

        let res = scan_path(&dir, SortOrder::NaturalName).expect("scan with symlink cycle");
        assert_eq!(res.assets.len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_scan_path_fast_defers_all_xmp() {
        let dir = make_temp_dir("scan_fast");
        fs::write(dir.join("L1000001.DNG"), b"dng").expect("write dng");
        fs::write(
            dir.join("L1000001.xmp"),
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
    xmlns:xmp="http://ns.adobe.com/xap/1.0/"
    xmp:Rating="5"/>
 </rdf:RDF>
</x:xmpmeta>"#,
        )
        .expect("write xmp");

        let fast = scan_path_fast(&dir, SortOrder::NaturalName, None).expect("scan_path_fast");
        assert!(fast.needs_background_xmp_hydration);
        assert_eq!(fast.assets.len(), 1);
        assert_eq!(fast.assets[0].culling, CullingMetadata::default());

        let hydrated = read_xmp_batch(&fast.assets);
        assert_eq!(hydrated.len(), 1);
        assert_eq!(hydrated[0].1.rating, 5);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_sort_assets_with_direction() {
        let root = Path::new("/photos");
        let make_asset = |id: usize, stem: &str, ts: i64| PhotoAsset {
            id,
            stem: stem.to_string(),
            raw_path: Some(root.join(format!("{stem}.RAF"))),
            jpg_path: None,
            xmp_path: None,
            kind: AssetKind::RawOnly,
            file_size_bytes: 100,
            modified_ts: ts,
            culling: CullingMetadata::default(),
        };

        let mut assets = vec![
            make_asset(1, "IMG_10", 200),
            make_asset(2, "IMG_2", 300),
            make_asset(3, "IMG_1", 100),
        ];

        sort_assets_with_direction(root, &mut assets, SortOrder::NaturalName, false);
        assert_eq!(
            assets.iter().map(|a| a.stem.as_str()).collect::<Vec<_>>(),
            vec!["IMG_1", "IMG_2", "IMG_10"]
        );

        sort_assets_with_direction(root, &mut assets, SortOrder::NaturalName, true);
        assert_eq!(
            assets.iter().map(|a| a.stem.as_str()).collect::<Vec<_>>(),
            vec!["IMG_10", "IMG_2", "IMG_1"]
        );

        sort_assets_with_direction(root, &mut assets, SortOrder::ModifiedTime, false);
        assert_eq!(
            assets.iter().map(|a| a.stem.as_str()).collect::<Vec<_>>(),
            vec!["IMG_1", "IMG_10", "IMG_2"]
        );

        sort_assets_with_direction(root, &mut assets, SortOrder::ModifiedTime, true);
        assert_eq!(
            assets.iter().map(|a| a.stem.as_str()).collect::<Vec<_>>(),
            vec!["IMG_2", "IMG_10", "IMG_1"]
        );
    }
}
