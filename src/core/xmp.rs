use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use quick_xml::events::Event;
use quick_xml::Reader;

use crate::core::types::{CullingMetadata, IrisError, IrisResult, PhotoAsset, PickFlag};

/// Upper bound for `.xmp` sidecar files to prevent memory exhaustion on malformed/untrusted files.
const MAX_XMP_FILE_BYTES: u64 = 2 * 1024 * 1024;
static XMP_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn read_bounded_xmp_string(path: &Path) -> IrisResult<String> {
    let meta = fs::metadata(path)?;
    if meta.len() > MAX_XMP_FILE_BYTES {
        return Err(IrisError::Xmp(format!(
            "XMP sidecar exceeds max size ({} bytes > {MAX_XMP_FILE_BYTES}): {}",
            meta.len(),
            path.display()
        )));
    }
    Ok(fs::read_to_string(path)?)
}

/// Reads `xmp:Rating` and `digiKam:PickLabel` from an `.xmp` sidecar file.
/// Supports both XML attribute form (`xmp:Rating="4"`) and element form (`<xmp:Rating>4</xmp:Rating>`).
pub fn read_xmp(path: &Path) -> IrisResult<CullingMetadata> {
    let content = read_bounded_xmp_string(path)?;
    parse_xmp_str(&content)
}

pub fn parse_xmp_str(content: &str) -> IrisResult<CullingMetadata> {
    let mut reader = Reader::from_str(content);
    reader.config_mut().trim_text(true);

    let mut meta = CullingMetadata::default();
    let mut current_tag: Option<String> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                read_xmp_attrs(&e, &mut meta);
                current_tag = Some(name);
            }
            Ok(Event::Empty(e)) => {
                read_xmp_attrs(&e, &mut meta);
                current_tag = None;
            }
            Ok(Event::Text(e)) => {
                if let Some(ref tag) = current_tag {
                    let text = String::from_utf8_lossy(e.as_ref());
                    let trimmed = text.trim();
                    if tag == "xmp:Rating" {
                        if let Ok(r) = trimmed.parse::<i32>() {
                            meta.rating = r.clamp(0, 5) as u8;
                        }
                    } else if tag == "digiKam:PickLabel" {
                        if let Ok(p) = trimmed.parse::<u8>() {
                            meta.pick = PickFlag::from_u8(p);
                        }
                    }
                }
            }
            Ok(Event::End(_)) => {
                current_tag = None;
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(IrisError::Xmp(format!("XML parse error: {e}")));
            }
            _ => {}
        }
    }

    Ok(meta)
}

fn read_xmp_attrs(e: &quick_xml::events::BytesStart<'_>, meta: &mut CullingMetadata) {
    for attr in e.attributes().flatten() {
        let key = String::from_utf8_lossy(attr.key.as_ref());
        let val = String::from_utf8_lossy(&attr.value);
        if key == "xmp:Rating" {
            if let Ok(r) = val.trim().parse::<i32>() {
                meta.rating = r.clamp(0, 5) as u8;
            }
        } else if key == "digiKam:PickLabel" {
            if let Ok(p) = val.trim().parse::<u8>() {
                meta.pick = PickFlag::from_u8(p);
            }
        }
    }
}

/// Generates or updates XMP XML content non-destructively from optional existing XML.
pub fn update_or_create_xmp_xml(
    existing_xml: Option<&str>,
    metadata: CullingMetadata,
) -> IrisResult<String> {
    match existing_xml {
        Some(xml) if !xml.trim().is_empty() => update_existing_xmp_xml(xml, metadata),
        _ => Ok(generate_minimal_xmp_xml(metadata)),
    }
}

/// Writes XML content atomically (`temp` + `sync_all` + `rename`) to `target_path`.
pub fn write_xml_atomic_to_path(target_path: &Path, updated_xml: &str) -> IrisResult<()> {
    let parent = target_path
        .parent()
        .ok_or_else(|| IrisError::InvalidPath(target_path.display().to_string()))?;
    if !parent.exists() {
        fs::create_dir_all(parent)?;
    }
    let file_name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sidecar.xmp");
    let pid = std::process::id();
    let seq = XMP_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.iris-tmp-{pid}-{seq}"));

    let write_res = (|| -> IrisResult<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        f.write_all(updated_xml.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, target_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

/// Non-destructively writes `xmp:Rating` and `digiKam:PickLabel` to the asset's `.xmp` sidecar
/// using an atomic temp-file + `rename` in the same directory.
/// Preserves all existing tags (`crs:*`, `darktable:*`, etc.) if the `.xmp` already exists.
pub fn write_xmp_atomic(asset: &PhotoAsset, metadata: CullingMetadata) -> IrisResult<PathBuf> {
    let target_path = if let Some(ref existing) = asset.xmp_path {
        existing.clone()
    } else {
        let primary = asset
            .primary_path()
            .ok_or_else(|| IrisError::UnsupportedAsset(asset.stem.clone()))?;
        let parent = primary
            .parent()
            .ok_or_else(|| IrisError::InvalidPath(primary.display().to_string()))?;
        parent.join(format!("{}.xmp", asset.stem))
    };

    let existing_xml = if target_path.exists() {
        Some(read_bounded_xmp_string(&target_path)?)
    } else {
        None
    };
    let updated_xml = update_or_create_xmp_xml(existing_xml.as_deref(), metadata)?;
    write_xml_atomic_to_path(&target_path, &updated_xml)?;
    Ok(target_path)
}

fn generate_minimal_xmp_xml(meta: CullingMetadata) -> String {
    let rating = meta.rating.min(5);
    let pick = meta.pick.as_digikam_label();
    format!(
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/" x:xmptk="Iris">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
    xmlns:xmp="http://ns.adobe.com/xap/1.0/"
    xmlns:digiKam="http://www.digikam.org/ns/1.0/"
    xmp:Rating="{rating}"
    digiKam:PickLabel="{pick}"/>
 </rdf:RDF>
</x:xmpmeta>
"#
    )
}

/// Updates `xmp:Rating` and `digiKam:PickLabel` in an existing XMP document while preserving
/// all other namespaces, elements, and attributes verbatim.
fn update_existing_xmp_xml(xml: &str, meta: CullingMetadata) -> IrisResult<String> {
    let rating = meta.rating.min(5);
    let pick = meta.pick.as_digikam_label();

    let mut out = xml.to_string();

    // Ensure xmlns:xmp is present before adding/updating xmp:Rating
    if !out.contains("xmlns:xmp=") {
        out = inject_rdf_description_attr(&out, "xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\"")?;
    }
    // Update or inject xmp:Rating
    out = upsert_xmp_field(&out, "xmp:Rating", &rating.to_string())?;
    // Ensure xmlns:digiKam is present if we are adding digiKam:PickLabel
    if !out.contains("xmlns:digiKam=") {
        out =
            inject_rdf_description_attr(&out, "xmlns:digiKam=\"http://www.digikam.org/ns/1.0/\"")?;
    }
    out = upsert_xmp_field(&out, "digiKam:PickLabel", &pick.to_string())?;

    Ok(out)
}

fn upsert_xmp_field(xml: &str, key: &str, value: &str) -> IrisResult<String> {
    // 1. Check attribute form: `key="old"`
    let attr_prefix = format!("{key}=\"");
    if let Some(start) = xml.find(&attr_prefix) {
        let val_start = start + attr_prefix.len();
        if let Some(rel_end) = xml[val_start..].find('"') {
            let mut result = String::with_capacity(xml.len() + 8);
            result.push_str(&xml[..val_start]);
            result.push_str(value);
            result.push_str(&xml[val_start + rel_end..]);
            return Ok(result);
        }
    }

    // 2. Check element form: `<key>old</key>`
    let open_tag = format!("<{key}>");
    let close_tag = format!("</{key}>");
    if let Some(start) = xml.find(&open_tag) {
        let val_start = start + open_tag.len();
        if let Some(rel_end) = xml[val_start..].find(&close_tag) {
            let mut result = String::with_capacity(xml.len() + 8);
            result.push_str(&xml[..val_start]);
            result.push_str(value);
            result.push_str(&xml[val_start + rel_end..]);
            return Ok(result);
        }
    }

    // 3. Inject as attribute on `<rdf:Description ...>`
    inject_rdf_description_attr(xml, &format!("{key}=\"{value}\""))
}

fn inject_rdf_description_attr(xml: &str, attr_kv: &str) -> IrisResult<String> {
    let tag_start = xml
        .find("<rdf:Description")
        .ok_or_else(|| IrisError::Xmp("Missing <rdf:Description> in XMP sidecar".to_string()))?;

    let rel_gt = xml[tag_start..]
        .find('>')
        .ok_or_else(|| IrisError::Xmp("Malformed <rdf:Description> tag".to_string()))?;
    let gt_pos = tag_start + rel_gt;

    let insert_pos = if gt_pos > 0 && xml.as_bytes()[gt_pos - 1] == b'/' {
        gt_pos - 1
    } else {
        gt_pos
    };

    let mut result = String::with_capacity(xml.len() + attr_kv.len() + 2);
    result.push_str(&xml[..insert_pos]);
    result.push(' ');
    result.push_str(attr_kv);
    result.push_str(&xml[insert_pos..]);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::AssetKind;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("iris_xmp_test_{name}_{nanos}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn test_atomic_new_xmp_generation_and_read() {
        let dir = make_temp_dir("new_xmp");
        let raw_path = dir.join("DSCF0123.RAF");
        fs::write(&raw_path, b"raw").expect("write raw");

        let asset = PhotoAsset {
            id: 0,
            stem: "DSCF0123".to_string(),
            raw_path: Some(raw_path),
            jpg_path: None,
            xmp_path: None,
            kind: AssetKind::RawOnly,
            file_size_bytes: 3,
            modified_ts: 0,
            culling: CullingMetadata::default(),
        };

        let meta = CullingMetadata {
            rating: 4,
            pick: PickFlag::Picked,
        };
        let xmp_path = write_xmp_atomic(&asset, meta).expect("write xmp");
        assert!(xmp_path.exists());

        let parsed = read_xmp(&xmp_path).expect("read xmp");
        assert_eq!(parsed, meta);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_non_destructive_xmp_update_preserves_lightroom_darktable_tags() {
        let dir = make_temp_dir("preserve_xmp");
        let xmp_path = dir.join("IMG_0001.xmp");
        let original = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
    xmlns:xmp="http://ns.adobe.com/xap/1.0/"
    xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/"
    xmlns:darktable="http://darktable.sf.net/"
    xmp:Rating="2"
    crs:Exposure2012="+0.50"
    darktable:xmp_version="5">
   <crs:ToneCurve>0, 0, 255, 255</crs:ToneCurve>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
"#;
        fs::write(&xmp_path, original).expect("write original xmp");

        let asset = PhotoAsset {
            id: 0,
            stem: "IMG_0001".to_string(),
            raw_path: Some(dir.join("IMG_0001.CR3")),
            jpg_path: None,
            xmp_path: Some(xmp_path.clone()),
            kind: AssetKind::RawOnly,
            file_size_bytes: 0,
            modified_ts: 0,
            culling: CullingMetadata::default(),
        };

        let new_meta = CullingMetadata {
            rating: 5,
            pick: PickFlag::Rejected,
        };
        write_xmp_atomic(&asset, new_meta).expect("update xmp");

        let updated = fs::read_to_string(&xmp_path).expect("read updated");
        assert!(updated.contains(r#"crs:Exposure2012="+0.50""#));
        assert!(updated.contains(r#"darktable:xmp_version="5""#));
        assert!(updated.contains("<crs:ToneCurve>0, 0, 255, 255</crs:ToneCurve>"));

        let parsed = read_xmp(&xmp_path).expect("parse updated");
        assert_eq!(parsed, new_meta);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_xmp_empty_tag_and_missing_xmp_ns() {
        let dir = make_temp_dir("empty_and_ns");
        let xmp_path = dir.join("DSCF0099.xmp");
        let original = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about="" xmlns:darktable="http://darktable.sf.net/">
   <xmp:Rating/>5
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>"#;
        fs::write(&xmp_path, original).expect("write xmp");

        // Self-closing <xmp:Rating/> must not leak into subsequent Text("5")
        let initial = read_xmp(&xmp_path).expect("read initial");
        assert_eq!(initial.rating, 0);

        let asset = PhotoAsset {
            id: 0,
            stem: "DSCF0099".to_string(),
            raw_path: Some(dir.join("DSCF0099.RAF")),
            jpg_path: None,
            xmp_path: Some(xmp_path.clone()),
            kind: AssetKind::RawOnly,
            file_size_bytes: 0,
            modified_ts: 0,
            culling: CullingMetadata::default(),
        };
        let meta = CullingMetadata {
            rating: 3,
            pick: PickFlag::Picked,
        };
        write_xmp_atomic(&asset, meta).expect("write");

        let updated = fs::read_to_string(&xmp_path).expect("read");
        assert!(updated.contains("xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\""));
        assert!(updated.contains("xmlns:digiKam=\"http://www.digikam.org/ns/1.0/\""));
        assert_eq!(read_xmp(&xmp_path).expect("re-read"), meta);

        let _ = fs::remove_dir_all(&dir);
    }
}
