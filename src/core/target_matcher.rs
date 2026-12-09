use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::core::types::{PhotoAsset, TargetAssetStatus, TargetFileRef, TargetSyncState};

/// Lightweight file entry in a Target directory used for backup verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetFileEntry {
    pub name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
}

impl TargetFileEntry {
    pub fn to_target_ref(&self) -> TargetFileRef {
        TargetFileRef {
            name: self.name.clone(),
            path: self.path.clone(),
            size_bytes: self.size_bytes,
        }
    }
}

/// Lists all non-hidden regular files in `target_dir` (non-recursive).
pub fn list_target_entries(target_dir: &Path) -> Vec<TargetFileEntry> {
    if !target_dir.exists() || !target_dir.is_dir() {
        return Vec::new();
    }
    let Ok(read_dir) = fs::read_dir(target_dir) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.is_empty() || name.starts_with('.') {
            continue;
        }
        let size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
        entries.push(TargetFileEntry {
            name: name.to_string(),
            path,
            size_bytes,
        });
    }
    entries
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StemExtKey {
    stem_lower: String,
    ext_lower: String,
}

/// Pure matcher that verifies which `PhotoAsset`s from the source folder already have
/// verified backups in the Target folder, matching by filename (including `_1.._9999`
/// collision suffixes) and exact byte size.
pub fn match_assets_against_target(
    assets: &[PhotoAsset],
    target_entries: &[TargetFileEntry],
) -> HashMap<usize, TargetAssetStatus> {
    let mut by_exact_name: HashMap<String, TargetFileRef> = HashMap::new();
    let mut by_base_stem_ext: HashMap<StemExtKey, Vec<TargetFileRef>> = HashMap::new();

    for entry in target_entries {
        if entry.name.is_empty() || entry.name.starts_with('.') {
            continue;
        }
        let tref = entry.to_target_ref();
        let name_lower = entry.name.to_ascii_lowercase();
        by_exact_name
            .entry(name_lower.clone())
            .or_insert_with(|| tref.clone());

        if let Some((stem_lower, ext_lower)) = split_stem_ext(&name_lower) {
            let base_stem = strip_collision_suffix(stem_lower).to_string();
            by_base_stem_ext
                .entry(StemExtKey {
                    stem_lower: base_stem,
                    ext_lower: ext_lower.to_string(),
                })
                .or_default()
                .push(tref);
        }
    }

    if by_exact_name.is_empty() {
        return HashMap::new();
    }

    let mut result = HashMap::new();
    for asset in assets {
        let Some(primary_src) = asset.raw_path.as_ref().or(asset.jpg_path.as_ref()) else {
            continue;
        };
        let Some(matched_primary) =
            find_matching_media_ref(primary_src, &by_exact_name, &by_base_stem_ext)
        else {
            continue;
        };

        let mut matched_refs = Vec::with_capacity(3);
        matched_refs.push(matched_primary.clone());

        if asset.raw_path.is_some() {
            if let Some(ref jpg_src) = asset.jpg_path {
                if let Some(matched_jpg) =
                    find_matching_media_ref(jpg_src, &by_exact_name, &by_base_stem_ext)
                {
                    if matched_jpg.path != matched_primary.path {
                        matched_refs.push(matched_jpg);
                    }
                }
            }
        }

        let primary_stem_lower = stem_without_extension(&matched_primary.name).to_ascii_lowercase();
        let matched_xmp = by_exact_name
            .get(&format!("{primary_stem_lower}.xmp"))
            .or_else(|| {
                by_exact_name.get(&format!(
                    "{}.xmp",
                    matched_primary.name.to_ascii_lowercase()
                ))
            });
        if let Some(xmp_ref) = matched_xmp {
            matched_refs.push(xmp_ref.clone());
        }

        result.insert(
            asset.id,
            TargetAssetStatus {
                state: TargetSyncState::Copied,
                target_refs: matched_refs,
                error_message: None,
            },
        );
    }

    result
}

fn find_matching_media_ref(
    source_path: &Path,
    by_exact_name: &HashMap<String, TargetFileRef>,
    by_base_stem_ext: &HashMap<StemExtKey, Vec<TargetFileRef>>,
) -> Option<TargetFileRef> {
    let source_name = source_path.file_name()?.to_str()?;
    let source_size = fs::metadata(source_path).map(|m| m.len()).ok()?;
    let name_lower = source_name.to_ascii_lowercase();

    if let Some(exact) = by_exact_name.get(&name_lower) {
        if sizes_match(source_size, exact.size_bytes) {
            return Some(exact.clone());
        }
    }

    let (stem_lower, ext_lower) = split_stem_ext(&name_lower)?;
    let candidates = by_base_stem_ext.get(&StemExtKey {
        stem_lower: stem_lower.to_string(),
        ext_lower: ext_lower.to_string(),
    })?;

    candidates
        .iter()
        .find(|cand| sizes_match(source_size, cand.size_bytes))
        .cloned()
}

fn sizes_match(source_bytes: u64, target_bytes: u64) -> bool {
    if source_bytes == 0 && target_bytes == 0 {
        return true;
    }
    source_bytes > 0 && target_bytes == source_bytes
}

fn split_stem_ext(name_lower: &str) -> Option<(&str, &str)> {
    let dot_idx = name_lower.rfind('.')?;
    if dot_idx == 0 || dot_idx + 1 >= name_lower.len() {
        return None;
    }
    Some((&name_lower[..dot_idx], &name_lower[dot_idx + 1..]))
}

fn strip_collision_suffix(stem_lower: &str) -> &str {
    let Some(underscore_idx) = stem_lower.rfind('_') else {
        return stem_lower;
    };
    if underscore_idx == 0 || underscore_idx + 1 >= stem_lower.len() {
        return stem_lower;
    }
    let suffix = &stem_lower[underscore_idx + 1..];
    if suffix.len() > 4 || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return stem_lower;
    }
    match suffix.parse::<u32>() {
        Ok(n) if (1..=9999).contains(&n) => &stem_lower[..underscore_idx],
        _ => stem_lower,
    }
}

fn stem_without_extension(file_name: &str) -> &str {
    match file_name.rfind('.') {
        Some(idx) if idx > 0 => &file_name[..idx],
        _ => file_name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::{AssetKind, CullingMetadata};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("iris_target_matcher_{name}_{nanos}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn test_target_backup_matcher_matches_by_size_and_collision_suffix_and_ignores_hidden_or_mismatch(
    ) {
        let dir = make_temp_dir("match");
        let src_dir = dir.join("src");
        let target_dir = dir.join("target");
        fs::create_dir_all(&src_dir).expect("mkdir src");
        fs::create_dir_all(&target_dir).expect("mkdir target");

        let p1_raw = src_dir.join("DSCF0001.RAF");
        let p1_jpg = src_dir.join("DSCF0001.JPG");
        let p2_raw = src_dir.join("DSCF0002.RAF");
        let p3_jpg = src_dir.join("DSCF0003.JPG");
        let p4_raw = src_dir.join("DSCF0004.RAF");

        fs::write(&p1_raw, vec![1u8; 500]).expect("write p1 raw");
        fs::write(&p1_jpg, vec![2u8; 120]).expect("write p1 jpg");
        fs::write(&p2_raw, vec![3u8; 400]).expect("write p2 raw");
        fs::write(&p3_jpg, vec![4u8; 90]).expect("write p3 jpg");
        fs::write(&p4_raw, vec![5u8; 330]).expect("write p4 raw");

        let assets = vec![
            PhotoAsset {
                id: 1,
                stem: "DSCF0001".to_string(),
                raw_path: Some(p1_raw),
                jpg_path: Some(p1_jpg),
                xmp_path: None,
                kind: AssetKind::RawPlusJpg,
                file_size_bytes: 620,
                modified_ts: 100,
                culling: CullingMetadata::default(),
            },
            PhotoAsset {
                id: 2,
                stem: "DSCF0002".to_string(),
                raw_path: Some(p2_raw),
                jpg_path: None,
                xmp_path: None,
                kind: AssetKind::RawOnly,
                file_size_bytes: 400,
                modified_ts: 101,
                culling: CullingMetadata::default(),
            },
            PhotoAsset {
                id: 3,
                stem: "DSCF0003".to_string(),
                raw_path: None,
                jpg_path: Some(p3_jpg),
                xmp_path: None,
                kind: AssetKind::JpgOnly,
                file_size_bytes: 90,
                modified_ts: 102,
                culling: CullingMetadata::default(),
            },
            PhotoAsset {
                id: 4,
                stem: "DSCF0004".to_string(),
                raw_path: Some(p4_raw),
                jpg_path: None,
                xmp_path: None,
                kind: AssetKind::RawOnly,
                file_size_bytes: 330,
                modified_ts: 103,
                culling: CullingMetadata::default(),
            },
        ];

        // a1: only RAW + XMP copied (copy_include_jpg = false)
        fs::write(target_dir.join("DSCF0001.RAF"), vec![1u8; 500]).expect("t1 raw");
        fs::write(target_dir.join("DSCF0001.xmp"), b"<xmp/>").expect("t1 xmp");
        // a2: different size collision on DSCF0002.RAF, real match on DSCF0002_1.RAF + _1.xmp
        fs::write(target_dir.join("DSCF0002.RAF"), vec![9u8; 999]).expect("t2 collide");
        fs::write(target_dir.join("DSCF0002_1.RAF"), vec![3u8; 400]).expect("t2 real");
        fs::write(target_dir.join("DSCF0002_1.xmp"), b"<xmp/>").expect("t2 xmp");
        // a3: different byte size -> must NOT match
        fs::write(target_dir.join("DSCF0003.JPG"), vec![4u8; 11]).expect("t3 mismatch");
        // a4: temp file only -> must be ignored
        fs::write(target_dir.join(".DSCF0004.RAF.iris_tmp"), vec![5u8; 330]).expect("t4 tmp");

        let entries = list_target_entries(&target_dir);
        assert_eq!(entries.len(), 6);

        let matched = match_assets_against_target(&assets, &entries);
        assert_eq!(matched.len(), 2);

        let s1 = matched.get(&1).expect("s1 matched");
        assert_eq!(s1.state, TargetSyncState::Copied);
        let names1: Vec<&str> = s1.target_refs.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names1, vec!["DSCF0001.RAF", "DSCF0001.xmp"]);

        let s2 = matched.get(&2).expect("s2 matched");
        assert_eq!(s2.state, TargetSyncState::Copied);
        let names2: Vec<&str> = s2.target_refs.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names2, vec!["DSCF0002_1.RAF", "DSCF0002_1.xmp"]);

        assert!(!matched.contains_key(&3));
        assert!(!matched.contains_key(&4));

        let _ = fs::remove_dir_all(&dir);
    }
}
