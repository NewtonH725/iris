use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::time::UNIX_EPOCH;

use crate::core::types::{AssetKind, IrisError, IrisResult, PhotoAsset};
use crate::core::xmp::read_xmp;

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
    if !target.exists() {
        return Err(IrisError::InvalidPath(target.display().to_string()));
    }

    let (dir, target_file) = if target.is_file() {
        let parent = target
            .parent()
            .ok_or_else(|| IrisError::InvalidPath(target.display().to_string()))?;
        (parent.to_path_buf(), Some(target.to_path_buf()))
    } else if target.is_dir() {
        (target.to_path_buf(), None)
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

    let mut groups: HashMap<String, PendingGroup> = HashMap::new();
    let mut xmp_sidecars: HashMap<String, PathBuf> = HashMap::new();

    for entry_res in fs::read_dir(&dir)? {
        let entry = match entry_res {
            Ok(e) => e,
            Err(_) => continue,
        };
        let path = entry.path();
        if !path.is_file() {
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

        let meta = entry.metadata()?;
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

    // Attach XMP sidecars
    for (key, xmp_path) in xmp_sidecars {
        if let Some(group) = groups.get_mut(&key) {
            group.xmp_path = Some(xmp_path);
        }
    }

    let mut assets: Vec<PhotoAsset> = groups
        .into_values()
        .filter_map(|g| {
            let kind = match (&g.raw_path, &g.jpg_path) {
                (Some(_), Some(_)) => AssetKind::RawPlusJpg,
                (Some(_), None) => AssetKind::RawOnly,
                (None, Some(_)) => AssetKind::JpgOnly,
                (None, None) => return None,
            };
            let culling = g
                .xmp_path
                .as_deref()
                .and_then(|p| read_xmp(p).ok())
                .unwrap_or_default();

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

    match sort_order {
        SortOrder::NaturalName => {
            assets.sort_by(|a, b| natural_cmp(&a.stem, &b.stem));
        }
        SortOrder::ModifiedTime => {
            assets.sort_by(|a, b| {
                a.modified_ts
                    .cmp(&b.modified_ts)
                    .then_with(|| natural_cmp(&a.stem, &b.stem))
            });
        }
    }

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
    })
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
}
