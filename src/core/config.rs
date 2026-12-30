use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::core::types::{IrisError, IrisResult};

static CFG_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Sentinel stored in `selected_target_dir` when the user explicitly selects `<source_dir>/Selezionate`.
pub const LOCAL_SELEZIONATE_SENTINEL: &str = "__LOCAL_SELEZIONATE__";

/// Persistent user preferences stored at `~/.config/iris/config.json` on Linux
/// and `%APPDATA%\iris\config.json` on Windows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub window_width: i32,
    pub window_height: i32,
    pub is_maximized: bool,
    pub exif_panel_open: bool,
    pub filmstrip_open: bool,
    pub grid_thumb_size: u32,
    pub check_updates_on_startup: bool,
    pub selected_target_dir: Option<PathBuf>,
    pub auto_hide_headerbar_fullscreen: bool,
    pub copy_include_jpg: bool,
    pub auto_advance_on_pick: bool,
    pub quick_cull_mode: bool,
    pub evaluation_mode: bool,
    pub last_opened_folder: Option<PathBuf>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            window_width: 1360,
            window_height: 860,
            is_maximized: false,
            exif_panel_open: false,
            filmstrip_open: true,
            grid_thumb_size: 210,
            check_updates_on_startup: true,
            selected_target_dir: None,
            auto_hide_headerbar_fullscreen: false,
            copy_include_jpg: true,
            auto_advance_on_pick: false,
            quick_cull_mode: false,
            evaluation_mode: false,
            last_opened_folder: None,
        }
    }
}

/// Returns true if `dir` represents the explicit local `Selezionate/` sentinel.
pub fn is_local_selected_sentinel(dir: Option<&Path>) -> bool {
    dir.and_then(|p| p.to_str()) == Some(LOCAL_SELEZIONATE_SENTINEL)
}

/// Resolves the target directory for "Selezionate" copy/move actions.
/// Returns `custom_dir` when set, non-empty, and not the local sentinel;
/// otherwise `<source_dir>/Selezionate`.
pub fn resolve_selected_target_dir(source_dir: &Path, custom_dir: Option<&Path>) -> PathBuf {
    match custom_dir {
        Some(p) if !p.as_os_str().is_empty() && !is_local_selected_sentinel(Some(p)) => {
            p.to_path_buf()
        }
        _ => source_dir.join(crate::core::culling::SELECTED_DIR_NAME),
    }
}

/// Resolves the configured Target directory strictly for automatic Target backup/sync.
/// Returns `None` when `selected_target_dir` is unset (`None` or empty).
pub fn resolve_configured_target_dir(
    source_dir: Option<&Path>,
    selected_target_dir: Option<&Path>,
) -> Option<PathBuf> {
    let target = selected_target_dir?;
    if target.as_os_str().is_empty() {
        return None;
    }
    if is_local_selected_sentinel(Some(target)) {
        source_dir.map(|s| s.join(crate::core::culling::SELECTED_DIR_NAME))
    } else {
        Some(target.to_path_buf())
    }
}

impl AppConfig {
    /// Resolves `%APPDATA%\iris\config.json` on Windows, or
    /// `$XDG_CONFIG_HOME/iris/config.json` / `$HOME/.config/iris/config.json` on Linux.
    pub fn default_path() -> Option<PathBuf> {
        #[cfg(target_os = "windows")]
        {
            let base = std::env::var_os("APPDATA")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("USERPROFILE")
                        .filter(|v| !v.is_empty())
                        .map(|u| PathBuf::from(u).join("AppData").join("Roaming"))
                });
            return base.map(|b| b.join("iris").join("config.json"));
        }

        #[cfg(not(target_os = "windows"))]
        {
            let base = std::env::var_os("XDG_CONFIG_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
            base.map(|b| b.join("iris").join("config.json"))
        }
    }

    /// Loads config from the default path, falling back to `Default` if missing or invalid.
    pub fn load_or_default() -> Self {
        Self::default_path()
            .map(|p| Self::load_from_path(&p))
            .unwrap_or_default()
    }

    /// Loads config from a specific path, falling back to `Default` on any error.
    pub fn load_from_path(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    /// Saves config atomically to the default path (`temp + rename`).
    pub fn save(&self) -> IrisResult<()> {
        let path = Self::default_path()
            .ok_or_else(|| IrisError::InvalidPath("Cannot resolve config directory".to_string()))?;
        self.save_to_path(&path)
    }

    /// Saves config atomically to a specific path (`temp + rename`).
    pub fn save_to_path(&self, path: &Path) -> IrisResult<()> {
        let parent = path
            .parent()
            .ok_or_else(|| IrisError::InvalidPath(path.display().to_string()))?;
        if !parent.exists() {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }

        let json = serde_json::to_string_pretty(self)
            .map_err(|e| IrisError::InvalidPath(format!("JSON serialize error: {e}")))?;

        let pid = std::process::id();
        let seq = CFG_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".config.json.iris-tmp-{pid}-{seq}"));
        let write_res = (|| -> IrisResult<()> {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            opts.mode(0o600);
            let mut f = opts.open(&tmp_path)?;
            f.write_all(json.as_bytes())?;
            f.write_all(b"\n")?;
            f.sync_all()?;
            Ok(())
        })();

        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err.into());
        }
        Ok(())
    }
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
        let dir = std::env::temp_dir().join(format!("iris_cfg_test_{name}_{nanos}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn test_config_roundtrip_and_corrupt_fallback() {
        let dir = make_temp_dir("roundtrip");
        let cfg_path = dir.join("iris").join("config.json");

        // Missing file -> defaults
        let missing = AppConfig::load_from_path(&cfg_path);
        assert_eq!(missing, AppConfig::default());

        // Save & reload
        let custom = AppConfig {
            window_width: 1600,
            window_height: 980,
            is_maximized: true,
            exif_panel_open: true,
            filmstrip_open: true,
            grid_thumb_size: 260,
            check_updates_on_startup: false,
            selected_target_dir: Some(PathBuf::from("/tmp/iris_custom_selected")),
            auto_hide_headerbar_fullscreen: true,
            copy_include_jpg: false,
            auto_advance_on_pick: true,
            quick_cull_mode: true,
            evaluation_mode: true,
            last_opened_folder: Some(PathBuf::from("/tmp/iris_last_folder")),
        };
        custom.save_to_path(&cfg_path).expect("save config");
        let loaded = AppConfig::load_from_path(&cfg_path);
        assert_eq!(loaded, custom);

        // Legacy JSON missing new v1.1+ fields -> sensible defaults
        let legacy_json = r#"{
            "window_width": 1200,
            "window_height": 800,
            "is_maximized": false,
            "exif_panel_open": true,
            "filmstrip_open": false,
            "grid_thumb_size": 210,
            "check_updates_on_startup": true
        }"#;
        fs::write(&cfg_path, legacy_json).expect("write legacy");
        let legacy_loaded = AppConfig::load_from_path(&cfg_path);
        assert_eq!(legacy_loaded.selected_target_dir, None);
        assert!(!legacy_loaded.auto_hide_headerbar_fullscreen);
        assert!(legacy_loaded.copy_include_jpg);
        assert!(!legacy_loaded.auto_advance_on_pick);
        assert!(!legacy_loaded.quick_cull_mode);
        assert!(!legacy_loaded.evaluation_mode);
        assert_eq!(legacy_loaded.last_opened_folder, None);
        assert!(legacy_loaded.exif_panel_open);

        // Corrupt JSON -> defaults
        fs::write(&cfg_path, b"{corrupt json").expect("write corrupt");
        let fallback = AppConfig::load_from_path(&cfg_path);
        assert_eq!(fallback, AppConfig::default());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_filmstrip_open_default_and_serde_overrides() {
        assert!(AppConfig::default().filmstrip_open);

        let empty_json: AppConfig = serde_json::from_str("{}").expect("deserialize empty json");
        assert!(empty_json.filmstrip_open);

        let partial_json: AppConfig =
            serde_json::from_str(r#"{"window_width": 1280}"#).expect("deserialize partial json");
        assert!(partial_json.filmstrip_open);

        let explicit_false: AppConfig = serde_json::from_str(r#"{"filmstrip_open": false}"#)
            .expect("deserialize explicit false");
        assert!(!explicit_false.filmstrip_open);
    }

    #[test]
    fn test_resolve_selected_target_dir() {
        let src = Path::new("/photos/session_1");
        assert_eq!(
            resolve_selected_target_dir(src, None),
            src.join(crate::core::culling::SELECTED_DIR_NAME)
        );
        assert_eq!(
            resolve_selected_target_dir(src, Some(Path::new(""))),
            src.join(crate::core::culling::SELECTED_DIR_NAME)
        );
        assert_eq!(
            resolve_selected_target_dir(src, Some(Path::new(LOCAL_SELEZIONATE_SENTINEL))),
            src.join(crate::core::culling::SELECTED_DIR_NAME)
        );
        assert_eq!(
            resolve_selected_target_dir(src, Some(Path::new("/mnt/backup/picks"))),
            PathBuf::from("/mnt/backup/picks")
        );

        assert_eq!(resolve_configured_target_dir(Some(src), None), None);
        assert_eq!(
            resolve_configured_target_dir(Some(src), Some(Path::new(LOCAL_SELEZIONATE_SENTINEL))),
            Some(src.join(crate::core::culling::SELECTED_DIR_NAME))
        );
        assert_eq!(
            resolve_configured_target_dir(None, Some(Path::new(LOCAL_SELEZIONATE_SENTINEL))),
            None
        );
        assert_eq!(
            resolve_configured_target_dir(Some(src), Some(Path::new("/mnt/backup/picks"))),
            Some(PathBuf::from("/mnt/backup/picks"))
        );
    }
}
