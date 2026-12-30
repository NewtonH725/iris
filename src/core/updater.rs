use std::fs::{self, File};
use std::io::{Read, Write};
#[cfg(not(target_os = "windows"))]
use std::os::unix::fs::PermissionsExt;
#[cfg(not(target_os = "windows"))]
use std::os::unix::process::CommandExt;
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt as WinCommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(target_os = "windows")]
use std::process::Stdio;
use std::time::Duration;

#[cfg(not(target_os = "windows"))]
use flate2::read::GzDecoder;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
#[cfg(not(target_os = "windows"))]
use tar::Archive;

use crate::core::types::{IrisError, IrisResult};

pub const GITHUB_REPO: &str = "NewtonH725/iris";

pub const LINUX_ASSET_NAME: &str = "iris-linux-x86_64.tar.gz";
pub const LINUX_CHECKSUM_NAME: &str = "iris-linux-x86_64.tar.gz.sha256";
pub const LINUX_SIGNATURE_NAME: &str = "iris-linux-x86_64.tar.gz.minisig";
pub const WINDOWS_ASSET_NAME: &str = "Iris-Setup-x86_64.exe";
pub const WINDOWS_CHECKSUM_NAME: &str = "Iris-Setup-x86_64.exe.sha256";
pub const WINDOWS_SIGNATURE_NAME: &str = "Iris-Setup-x86_64.exe.minisig";

/// Minisign Ed25519 public key (single base64 line starting with `RW...`) used to authenticate
/// official GitHub Release binaries. Leave empty until generated with `minisign -G`; once set,
/// `.minisig` signature verification becomes mandatory on every update.
pub const RELEASE_SIGNING_PUBLIC_KEY: &str = "";

#[cfg(not(target_os = "windows"))]
pub const ASSET_NAME: &str = LINUX_ASSET_NAME;
#[cfg(not(target_os = "windows"))]
pub const CHECKSUM_NAME: &str = LINUX_CHECKSUM_NAME;
#[cfg(not(target_os = "windows"))]
pub const SIGNATURE_NAME: &str = LINUX_SIGNATURE_NAME;

#[cfg(target_os = "windows")]
pub const ASSET_NAME: &str = WINDOWS_ASSET_NAME;
#[cfg(target_os = "windows")]
pub const CHECKSUM_NAME: &str = WINDOWS_CHECKSUM_NAME;
#[cfg(target_os = "windows")]
pub const SIGNATURE_NAME: &str = WINDOWS_SIGNATURE_NAME;

const CHECK_TIMEOUT_SECS: u64 = 5;
const MAX_REDIRECTS: u32 = 5;
const MAX_API_JSON_BYTES: u64 = 1024 * 1024;
const MAX_CHECKSUM_DOWNLOAD_BYTES: u64 = 16 * 1024;
const MAX_UPDATE_DOWNLOAD_BYTES: u64 = 200 * 1024 * 1024;
#[cfg(not(target_os = "windows"))]
const MAX_EXTRACTED_FILE_BYTES: u64 = 150 * 1024 * 1024;

fn build_http_agent(timeout_secs: u64) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .redirects(MAX_REDIRECTS)
        .timeout(Duration::from_secs(timeout_secs))
        .build()
}

/// Returns true when a Minisign Ed25519 public key has been embedded into the binary.
pub fn is_signing_key_configured() -> bool {
    !RELEASE_SIGNING_PUBLIC_KEY.trim().is_empty()
}

/// Validates that a release download URL uses HTTPS and points exclusively to GitHub's official
/// release/CDN domains (`github.com` or `*.githubusercontent.com`), blocking HTTP downgrade
/// and open-redirect / userinfo tricks.
pub fn validate_github_download_url(url: &str) -> IrisResult<()> {
    let rest = url.strip_prefix("https://").ok_or_else(|| {
        IrisError::Updater(format!("Download URL must use https:// (got '{url}')"))
    })?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(IrisError::Updater(format!(
            "Invalid download URL authority: '{url}'"
        )));
    }
    let host = authority
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let allowed = host == "github.com"
        || host == "api.github.com"
        || host == "githubusercontent.com"
        || host.ends_with(".githubusercontent.com");
    if !allowed {
        return Err(IrisError::Updater(format!(
            "Untrusted download host '{host}' in URL '{url}'"
        )));
    }
    Ok(())
}

/// Returns `(asset_name, checksum_name)` for the given target OS.
pub const fn release_asset_names(is_windows: bool) -> (&'static str, &'static str) {
    if is_windows {
        (WINDOWS_ASSET_NAME, WINDOWS_CHECKSUM_NAME)
    } else {
        (LINUX_ASSET_NAME, LINUX_CHECKSUM_NAME)
    }
}

/// Metadata for an available GitHub Release update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag: String,
    pub release_notes: String,
    pub download_url: String,
    pub checksum_url: String,
    pub signature_url: Option<String>,
    pub html_url: String,
}

#[derive(Debug, Deserialize)]
struct GitHubReleaseDto {
    tag_name: String,
    body: Option<String>,
    html_url: String,
    assets: Vec<GitHubAssetDto>,
}

#[derive(Debug, Deserialize)]
struct GitHubAssetDto {
    name: String,
    browser_download_url: String,
}

/// Removes leftover temporary update artifacts from previous update runs.
/// On Windows, cleans `%TEMP%\iris-update*`.
pub fn cleanup_old_update_files() {
    #[cfg(target_os = "windows")]
    {
        cleanup_dir_if_exists(&std::env::temp_dir().join("iris-update"));
        if let Ok(rd) = fs::read_dir(std::env::temp_dir()) {
            for entry in rd.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().starts_with("iris-update-") {
                    cleanup_dir_if_exists(&entry.path());
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn windows_update_dir() -> PathBuf {
    std::env::temp_dir().join(format!("iris-update-{}", std::process::id()))
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn cleanup_dir_if_exists(dir: &Path) {
    if dir.exists() {
        let _ = fs::remove_dir_all(dir);
    }
}

/// Checks GitHub Releases for a newer version than `env!("CARGO_PKG_VERSION")`.
/// Uses a 5-second timeout so offline launches are never blocked.
pub fn check_for_updates() -> IrisResult<Option<ReleaseInfo>> {
    let url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
    validate_github_download_url(&url)?;
    let user_agent = format!("iris/{}", env!("CARGO_PKG_VERSION"));
    let agent = build_http_agent(CHECK_TIMEOUT_SECS);

    let resp = agent
        .get(&url)
        .set("User-Agent", &user_agent)
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| IrisError::Updater(format!("GitHub API request failed: {e}")))?;
    validate_github_download_url(resp.get_url())?;

    let mut body_bytes = Vec::new();
    resp.into_reader()
        .take(MAX_API_JSON_BYTES + 1)
        .read_to_end(&mut body_bytes)
        .map_err(|e| IrisError::Updater(format!("Failed reading GitHub API response: {e}")))?;
    if body_bytes.len() as u64 > MAX_API_JSON_BYTES {
        return Err(IrisError::Updater(format!(
            "GitHub API response exceeds max allowed {MAX_API_JSON_BYTES} bytes"
        )));
    }

    let dto: GitHubReleaseDto = serde_json::from_slice(&body_bytes)
        .map_err(|e| IrisError::Updater(format!("Invalid GitHub JSON response: {e}")))?;

    parse_release_if_newer(env!("CARGO_PKG_VERSION"), dto)
}

#[cfg_attr(not(test), allow(dead_code))]
fn parse_release_if_newer(
    current_version_str: &str,
    dto: GitHubReleaseDto,
) -> IrisResult<Option<ReleaseInfo>> {
    parse_release_for_assets(
        current_version_str,
        dto,
        ASSET_NAME,
        CHECKSUM_NAME,
        SIGNATURE_NAME,
    )
}

fn parse_release_for_assets(
    current_version_str: &str,
    dto: GitHubReleaseDto,
    asset_name: &str,
    checksum_name: &str,
    signature_name: &str,
) -> IrisResult<Option<ReleaseInfo>> {
    let current = Version::parse(current_version_str)
        .map_err(|e| IrisError::Updater(format!("Invalid local SemVer: {e}")))?;
    let remote_str = dto.tag_name.trim_start_matches('v');
    let remote = Version::parse(remote_str).map_err(|e| {
        IrisError::Updater(format!("Invalid remote SemVer '{}': {e}", dto.tag_name))
    })?;

    if remote <= current {
        return Ok(None);
    }

    let download_url = dto
        .assets
        .iter()
        .find(|a| a.name == asset_name)
        .map(|a| a.browser_download_url.clone())
        .ok_or_else(|| IrisError::Updater(format!("Release missing asset '{asset_name}'")))?;
    validate_github_download_url(&download_url)?;

    let checksum_url = dto
        .assets
        .iter()
        .find(|a| a.name == checksum_name)
        .map(|a| a.browser_download_url.clone())
        .ok_or_else(|| IrisError::Updater(format!("Release missing asset '{checksum_name}'")))?;
    validate_github_download_url(&checksum_url)?;

    let signature_url = dto
        .assets
        .iter()
        .find(|a| a.name == signature_name)
        .map(|a| a.browser_download_url.clone());

    if let Some(ref sig_url) = signature_url {
        validate_github_download_url(sig_url)?;
    } else if is_signing_key_configured() {
        return Err(IrisError::Updater(format!(
            "Release missing mandatory Ed25519 signature '{signature_name}'"
        )));
    }

    Ok(Some(ReleaseInfo {
        version: remote.to_string(),
        tag: dto.tag_name,
        release_notes: dto.body.unwrap_or_default(),
        download_url,
        checksum_url,
        signature_url,
        html_url: dto.html_url,
    }))
}

/// Downloads and applies the update for the current platform, reporting status messages.
pub fn download_and_install_update<F>(info: &ReleaseInfo, mut progress_cb: F) -> IrisResult<()>
where
    F: FnMut(&str),
{
    download_and_install_update_with_progress(info, |_, msg| progress_cb(msg))
}

/// Downloads and applies the update, reporting `(fraction_0_to_1, status_message)`:
/// - **Linux**: downloads `.tar.gz` + `.sha256` into `<exe_dir>/.iris-update-staging`, verifies
///   SHA256, extracts `iris` + icons, and atomically replaces the executable via `rename`.
/// - **Windows**: downloads `Iris-Setup-x86_64.exe` + `.sha256` into `%TEMP%\iris-update\`,
///   verifies SHA256 (deleting the file on mismatch), and launches the silent in-place installer
///   with `/AUTOUPDATE=1`.
#[cfg(not(target_os = "windows"))]
pub fn download_and_install_update_with_progress<F>(
    info: &ReleaseInfo,
    mut progress_cb: F,
) -> IrisResult<()>
where
    F: FnMut(f64, &str),
{
    let current_exe = std::env::current_exe()
        .map_err(|e| IrisError::Updater(format!("Cannot locate current_exe: {e}")))?;
    let exe_dir = current_exe
        .parent()
        .ok_or_else(|| IrisError::InvalidPath(current_exe.display().to_string()))?;

    let staging_dir = exe_dir.join(format!(".iris-update-staging-{}", std::process::id()));
    cleanup_dir_if_exists(&staging_dir);
    fs::create_dir_all(&staging_dir)?;
    let _ = fs::set_permissions(&staging_dir, fs::Permissions::from_mode(0o700));

    let res = install_into_target(&staging_dir, &current_exe, info, &mut progress_cb);
    let _ = fs::remove_dir_all(&staging_dir);
    res
}

#[cfg(target_os = "windows")]
pub fn download_and_install_update_with_progress<F>(
    info: &ReleaseInfo,
    mut progress_cb: F,
) -> IrisResult<()>
where
    F: FnMut(f64, &str),
{
    let update_dir = windows_update_dir();
    cleanup_dir_if_exists(&update_dir);
    fs::create_dir_all(&update_dir)?;

    let installer_path = update_dir.join(ASSET_NAME);
    let checksum_path = update_dir.join(CHECKSUM_NAME);

    progress_cb(0.05, "Download checksum SHA256...");
    download_to_file_with_progress(
        &info.checksum_url,
        &checksum_path,
        MAX_CHECKSUM_DOWNLOAD_BYTES,
        |_| {},
    )?;
    let expected_sha = parse_sha256_file(&fs::read_to_string(&checksum_path)?)?;

    progress_cb(0.15, "Download installer Iris...");
    download_to_file_with_progress(
        &info.download_url,
        &installer_path,
        MAX_UPDATE_DOWNLOAD_BYTES,
        |frac| {
            if let Some(f) = frac {
                let scaled = 0.15 + f.clamp(0.0, 1.0) * 0.65;
                let pct = (f.clamp(0.0, 1.0) * 100.0).round() as u32;
                progress_cb(scaled, &format!("Download installer Iris... {pct}%"));
            }
        },
    )?;

    progress_cb(0.85, "Verifica integrità SHA256...");
    verify_file_sha256_or_delete(&installer_path, &expected_sha)?;

    if is_signing_key_configured() {
        let sig_url = info.signature_url.as_deref().ok_or_else(|| {
            let _ = fs::remove_file(&installer_path);
            IrisError::Updater("Missing mandatory Ed25519 signature URL".to_string())
        })?;
        progress_cb(0.90, "Verifica firma crittografica Ed25519...");
        let sig_path = update_dir.join(SIGNATURE_NAME);
        download_to_file_with_progress(sig_url, &sig_path, MAX_CHECKSUM_DOWNLOAD_BYTES, |_| {})?;
        let sig_contents = fs::read_to_string(&sig_path)?;
        verify_file_minisign_or_delete(&installer_path, &sig_contents, RELEASE_SIGNING_PUBLIC_KEY)?;
    }

    progress_cb(0.95, "Avvio installer di aggiornamento...");
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let log_path = std::env::temp_dir().join("iris-update.log");
    let log_arg = format!("/LOG={}", log_path.display());

    Command::new(&installer_path)
        .args([
            "/SILENT",
            "/NOCANCEL",
            "/SP-",
            "/CLOSEAPPLICATIONS",
            "/FORCECLOSEAPPLICATIONS",
            "/NORESTART",
            "/AUTOUPDATE=1",
            &log_arg,
        ])
        .current_dir(&update_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .map_err(|e| IrisError::Updater(format!("Impossibile avviare l'installer: {e}")))?;

    progress_cb(1.0, "Installer avviato. Riavvio di Iris in corso...");
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn install_into_target<F>(
    staging_dir: &Path,
    target_exe: &Path,
    info: &ReleaseInfo,
    progress_cb: &mut F,
) -> IrisResult<()>
where
    F: FnMut(f64, &str),
{
    let archive_path = staging_dir.join(ASSET_NAME);
    let checksum_path = staging_dir.join(CHECKSUM_NAME);

    progress_cb(0.10, "Download checksum SHA256...");
    download_to_file_with_progress(
        &info.checksum_url,
        &checksum_path,
        MAX_CHECKSUM_DOWNLOAD_BYTES,
        |_| {},
    )?;
    let expected_sha = parse_sha256_file(&fs::read_to_string(&checksum_path)?)?;

    progress_cb(0.20, "Download archivio release...");
    download_to_file_with_progress(
        &info.download_url,
        &archive_path,
        MAX_UPDATE_DOWNLOAD_BYTES,
        |frac| {
            if let Some(f) = frac {
                let scaled = 0.20 + f.clamp(0.0, 1.0) * 0.50;
                let pct = (f.clamp(0.0, 1.0) * 100.0).round() as u32;
                progress_cb(scaled, &format!("Download archivio release... {pct}%"));
            }
        },
    )?;

    progress_cb(0.75, "Verifica integrità SHA256...");
    verify_file_sha256_or_delete(&archive_path, &expected_sha)?;

    if is_signing_key_configured() {
        let sig_url = info.signature_url.as_deref().ok_or_else(|| {
            let _ = fs::remove_file(&archive_path);
            IrisError::Updater("Missing mandatory Ed25519 signature URL".to_string())
        })?;
        progress_cb(0.82, "Verifica firma crittografica Ed25519...");
        let sig_path = staging_dir.join(SIGNATURE_NAME);
        download_to_file_with_progress(sig_url, &sig_path, MAX_CHECKSUM_DOWNLOAD_BYTES, |_| {})?;
        let sig_contents = fs::read_to_string(&sig_path)?;
        verify_file_minisign_or_delete(&archive_path, &sig_contents, RELEASE_SIGNING_PUBLIC_KEY)?;
    }

    progress_cb(0.88, "Estrazione binario...");
    let extracted = extract_release_assets_from_tar_gz(&archive_path, staging_dir)?;
    let mut perms = fs::metadata(&extracted.binary)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&extracted.binary, perms)?;

    progress_cb(0.96, "Sostituzione atomica eseguibile...");
    fs::rename(&extracted.binary, target_exe)?;
    install_extracted_icons_if_local(&extracted);
    update_local_desktop_version(&info.version);
    progress_cb(1.0, "Aggiornamento installato.");
    Ok(())
}

#[cfg(not(target_os = "windows"))]
struct ExtractedReleaseAssets {
    binary: PathBuf,
    icon_scalable: Option<PathBuf>,
    icon_symbolic: Option<PathBuf>,
}

#[cfg(not(target_os = "windows"))]
fn install_extracted_icons_if_local(extracted: &ExtractedReleaseAssets) {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return;
    };
    let data_base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local").join("share"));

    let scalable_dir = data_base.join("icons/hicolor/scalable/apps");
    if let Some(ref src) = extracted.icon_scalable {
        if scalable_dir.is_dir() {
            let _ = fs::rename(src, scalable_dir.join("io.github.newtonh725.Iris.svg"));
        }
    }
    let symbolic_dir = data_base.join("icons/hicolor/symbolic/apps");
    if let Some(ref src) = extracted.icon_symbolic {
        if symbolic_dir.is_dir() {
            let _ = fs::rename(
                src,
                symbolic_dir.join("io.github.newtonh725.Iris-symbolic.svg"),
            );
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn update_local_desktop_version(version: &str) {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return;
    };
    let data_base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local").join("share"));

    let desktop_path = data_base.join("applications/io.github.newtonh725.Iris.desktop");
    if !desktop_path.is_file() {
        return;
    }
    let Ok(existing) = fs::read_to_string(&desktop_path) else {
        return;
    };
    let updated = upsert_desktop_version(&existing, version);
    let tmp_path = data_base.join("applications/.io.github.newtonh725.Iris.desktop.iris-tmp");
    if fs::write(&tmp_path, updated).is_ok() {
        let _ = fs::rename(&tmp_path, &desktop_path);
    }
}

#[cfg(not(target_os = "windows"))]
fn upsert_desktop_version(contents: &str, version: &str) -> String {
    let mut found = false;
    let mut lines: Vec<String> = contents
        .lines()
        .map(|line| {
            if line.starts_with("X-Iris-Version=") {
                found = true;
                format!("X-Iris-Version={version}")
            } else {
                line.to_string()
            }
        })
        .collect();
    if !found {
        lines.push(format!("X-Iris-Version={version}"));
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn download_to_file_with_progress<F>(
    url: &str,
    dest: &Path,
    max_bytes: u64,
    mut on_progress: F,
) -> IrisResult<()>
where
    F: FnMut(Option<f64>),
{
    validate_github_download_url(url)?;
    let user_agent = format!("iris/{}", env!("CARGO_PKG_VERSION"));
    let agent = build_http_agent(120);
    let resp = agent
        .get(url)
        .set("User-Agent", &user_agent)
        .call()
        .map_err(|e| IrisError::Updater(format!("Download failed ({url}): {e}")))?;

    // Re-validate final URL after HTTP redirects to prevent HTTPS downgrade or host escape.
    validate_github_download_url(resp.get_url())?;

    let total_len = resp
        .header("Content-Length")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&n| n > 0);
    if let Some(total) = total_len {
        if total > max_bytes {
            return Err(IrisError::Updater(format!(
                "Download size {total} exceeds maximum allowed {max_bytes} bytes"
            )));
        }
    }

    let mut reader = resp.into_reader();
    let mut out = File::create(dest)?;
    let mut buf = [0u8; 65536];
    let mut downloaded: u64 = 0;
    let mut last_reported_pct: i32 = -1;

    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        downloaded = downloaded.saturating_add(n as u64);
        if downloaded > max_bytes {
            drop(out);
            let _ = fs::remove_file(dest);
            return Err(IrisError::Updater(format!(
                "Download exceeded maximum allowed {max_bytes} bytes"
            )));
        }
        out.write_all(&buf[..n])?;

        if let Some(total) = total_len {
            let frac = (downloaded as f64 / total as f64).min(1.0);
            let pct = (frac * 100.0).floor() as i32;
            if pct > last_reported_pct {
                last_reported_pct = pct;
                on_progress(Some(frac));
            }
        } else {
            on_progress(None);
        }
    }
    out.flush()?;
    Ok(())
}

/// Parses a standard `sha256sum` line (`<64-hex>  <filename>`).
pub fn parse_sha256_file(contents: &str) -> IrisResult<String> {
    let token = contents
        .split_whitespace()
        .next()
        .ok_or_else(|| IrisError::Updater("Empty SHA256 file".to_string()))?
        .to_ascii_lowercase();

    if token.len() != 64 || !token.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(IrisError::Updater(format!(
            "Invalid SHA256 digest format: '{token}'"
        )));
    }
    Ok(token)
}

/// Computes lowercase hex SHA256 of a file on disk.
pub fn compute_file_sha256(path: &Path) -> IrisResult<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// Verifies `file_path` against `expected_sha`; deletes `file_path` on mismatch before returning `ChecksumMismatch`.
pub fn verify_file_sha256_or_delete(file_path: &Path, expected_sha: &str) -> IrisResult<()> {
    let actual_sha = compute_file_sha256(file_path)?;
    if actual_sha != expected_sha.to_ascii_lowercase() {
        let _ = fs::remove_file(file_path);
        return Err(IrisError::ChecksumMismatch {
            expected: expected_sha.to_string(),
            actual: actual_sha,
        });
    }
    Ok(())
}

/// Verifies `file_path` against a Minisign Ed25519 signature (`sig_contents`) using `public_key_str`.
/// Deletes `file_path` immediately if verification fails.
pub fn verify_file_minisign_or_delete(
    file_path: &Path,
    sig_contents: &str,
    public_key_str: &str,
) -> IrisResult<()> {
    let trimmed_pk = public_key_str.trim();
    let pk = if trimmed_pk.contains('\n') {
        minisign_verify::PublicKey::decode(trimmed_pk)
    } else {
        minisign_verify::PublicKey::from_base64(trimmed_pk)
    }
    .map_err(|e| IrisError::Updater(format!("Invalid Minisign public key: {e}")))?;

    let signature = minisign_verify::Signature::decode(sig_contents).map_err(|e| {
        let _ = fs::remove_file(file_path);
        IrisError::Updater(format!("Invalid Minisign signature format: {e}"))
    })?;

    let mut file = File::open(file_path)?;
    let mut verifier = pk.verify_stream(&signature).map_err(|e| {
        let _ = fs::remove_file(file_path);
        IrisError::Updater(format!("Failed to initialize Ed25519 verifier: {e}"))
    })?;

    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        verifier.update(&buf[..n]);
    }

    if let Err(e) = verifier.finalize() {
        let _ = fs::remove_file(file_path);
        return Err(IrisError::Updater(format!(
            "Ed25519 signature verification failed: {e}"
        )));
    }

    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn extract_release_assets_from_tar_gz(
    archive_path: &Path,
    staging_dir: &Path,
) -> IrisResult<ExtractedReleaseAssets> {
    let file = File::open(archive_path)?;
    let gz = GzDecoder::new(file);
    let mut archive = Archive::new(gz);

    let mut extracted_bin: Option<PathBuf> = None;
    let mut icon_scalable: Option<PathBuf> = None;
    let mut icon_symbolic: Option<PathBuf> = None;

    for entry_res in archive.entries()? {
        let mut entry = entry_res?;
        // Reject symlinks, hardlinks, devices, or directories masquerading as release assets.
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let entry_size = entry.header().size()?;
        if entry_size > MAX_EXTRACTED_FILE_BYTES {
            return Err(IrisError::Updater(format!(
                "Archive entry exceeds max allowed size ({entry_size} bytes)"
            )));
        }
        let entry_path = entry.path()?.into_owned();
        if let Some(name) = entry_path.file_name().and_then(|n| n.to_str()) {
            match name {
                "iris" => {
                    let out_path = staging_dir.join("iris.new");
                    entry.unpack(&out_path)?;
                    extracted_bin = Some(out_path);
                }
                "io.github.newtonh725.Iris.svg" => {
                    let out_path = staging_dir.join("io.github.newtonh725.Iris.svg.new");
                    entry.unpack(&out_path)?;
                    icon_scalable = Some(out_path);
                }
                "io.github.newtonh725.Iris-symbolic.svg" => {
                    let out_path = staging_dir.join("io.github.newtonh725.Iris-symbolic.svg.new");
                    entry.unpack(&out_path)?;
                    icon_symbolic = Some(out_path);
                }
                _ => {}
            }
        }
    }

    let binary = extracted_bin.ok_or_else(|| {
        IrisError::Updater("Release archive does not contain 'iris' binary".to_string())
    })?;

    Ok(ExtractedReleaseAssets {
        binary,
        icon_scalable,
        icon_symbolic,
    })
}

/// Replaces the current process image with the updated binary and original CLI arguments (Unix).
#[cfg(not(target_os = "windows"))]
pub fn restart_current_app() -> IrisResult<()> {
    let exe = std::env::current_exe()?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let err = Command::new(exe).args(args).exec();
    Err(IrisError::Io(err))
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
        let dir = std::env::temp_dir().join(format!("iris_updater_test_{name}_{nanos}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn test_os_specific_asset_selection() {
        assert_eq!(
            release_asset_names(false),
            (
                "iris-linux-x86_64.tar.gz",
                "iris-linux-x86_64.tar.gz.sha256"
            )
        );
        assert_eq!(
            release_asset_names(true),
            ("Iris-Setup-x86_64.exe", "Iris-Setup-x86_64.exe.sha256")
        );

        let dto = GitHubReleaseDto {
            tag_name: "v1.4.0".to_string(),
            body: Some("Windows installer".to_string()),
            html_url: "https://github.com/NewtonH725/iris/releases/tag/v1.4.0".to_string(),
            assets: vec![
                GitHubAssetDto {
                    name: LINUX_ASSET_NAME.to_string(),
                    browser_download_url:
                        "https://github.com/NewtonH725/iris/releases/download/v1.4.0/iris-linux-x86_64.tar.gz"
                            .to_string(),
                },
                GitHubAssetDto {
                    name: LINUX_CHECKSUM_NAME.to_string(),
                    browser_download_url:
                        "https://github.com/NewtonH725/iris/releases/download/v1.4.0/iris-linux-x86_64.tar.gz.sha256"
                            .to_string(),
                },
                GitHubAssetDto {
                    name: WINDOWS_ASSET_NAME.to_string(),
                    browser_download_url:
                        "https://github.com/NewtonH725/iris/releases/download/v1.4.0/Iris-Setup-x86_64.exe"
                            .to_string(),
                },
                GitHubAssetDto {
                    name: WINDOWS_CHECKSUM_NAME.to_string(),
                    browser_download_url:
                        "https://github.com/NewtonH725/iris/releases/download/v1.4.0/Iris-Setup-x86_64.exe.sha256"
                            .to_string(),
                },
            ],
        };

        let (win_asset, win_sha) = release_asset_names(true);
        let win_info =
            parse_release_for_assets("1.3.0", dto, win_asset, win_sha, WINDOWS_SIGNATURE_NAME)
                .expect("parse windows release")
                .expect("newer release");
        assert_eq!(
            win_info.download_url,
            "https://github.com/NewtonH725/iris/releases/download/v1.4.0/Iris-Setup-x86_64.exe"
        );
        assert_eq!(
            win_info.checksum_url,
            "https://github.com/NewtonH725/iris/releases/download/v1.4.0/Iris-Setup-x86_64.exe.sha256"
        );
    }

    #[test]
    fn test_validate_github_download_url_security() {
        assert!(validate_github_download_url(
            "https://github.com/NewtonH725/iris/releases/download/v1.7.3/iris-linux-x86_64.tar.gz"
        )
        .is_ok());
        assert!(validate_github_download_url(
            "https://objects.githubusercontent.com/github-production-release-asset-123/asset"
        )
        .is_ok());
        assert!(validate_github_download_url("http://github.com/NewtonH725/iris/file").is_err());
        assert!(validate_github_download_url("https://evil.example.com/iris.tar.gz").is_err());
        assert!(validate_github_download_url("https://github.com@evil.com/iris.tar.gz").is_err());
        assert!(validate_github_download_url("https://notgithub.com/iris.tar.gz").is_err());
    }

    #[test]
    fn test_semver_comparison_newer_and_same() {
        let dto = GitHubReleaseDto {
            tag_name: "v0.2.0".to_string(),
            body: Some("Bug fixes".to_string()),
            html_url: "https://github.com/NewtonH725/iris/releases/tag/v0.2.0".to_string(),
            assets: vec![
                GitHubAssetDto {
                    name: ASSET_NAME.to_string(),
                    browser_download_url:
                        "https://github.com/NewtonH725/iris/releases/download/v0.2.0/asset"
                            .to_string(),
                },
                GitHubAssetDto {
                    name: CHECKSUM_NAME.to_string(),
                    browser_download_url:
                        "https://github.com/NewtonH725/iris/releases/download/v0.2.0/asset.sha256"
                            .to_string(),
                },
            ],
        };

        let newer = parse_release_if_newer("0.1.0", dto).expect("parse");
        assert!(newer.is_some());
        assert_eq!(newer.as_ref().map(|r| r.version.as_str()), Some("0.2.0"));

        let same_dto = GitHubReleaseDto {
            tag_name: "v0.1.0".to_string(),
            body: None,
            html_url: "https://github.com/NewtonH725/iris/releases/tag/v0.1.0".to_string(),
            assets: vec![],
        };
        let same = parse_release_if_newer("0.1.0", same_dto).expect("parse same");
        assert!(same.is_none());
    }

    #[test]
    fn test_parse_sha256_file() {
        let valid = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  Iris-Setup-x86_64.exe\n";
        let parsed = parse_sha256_file(valid).expect("valid sha");
        assert_eq!(
            parsed,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert!(parse_sha256_file("not-a-sha").is_err());
    }

    #[test]
    fn test_verify_sha256_and_cleanup_old_update_files() {
        let dir = make_temp_dir("sha_cleanup");
        let payload = dir.join("Iris-Setup-x86_64.exe");
        fs::write(&payload, b"iris-installer-bytes").expect("write payload");

        let valid_sha = compute_file_sha256(&payload).expect("hash");
        verify_file_sha256_or_delete(&payload, &valid_sha).expect("matching sha should pass");
        assert!(payload.exists());

        // Mismatch must delete the downloaded file and return ChecksumMismatch
        let wrong_sha = "0000000000000000000000000000000000000000000000000000000000000000";
        let err =
            verify_file_sha256_or_delete(&payload, wrong_sha).expect_err("mismatch should error");
        assert!(matches!(err, IrisError::ChecksumMismatch { .. }));
        assert!(!payload.exists());

        // cleanup_dir_if_exists removes residual update directory; cleanup_old_update_files is safe to invoke
        let residual = dir.join("iris-update");
        fs::create_dir_all(&residual).expect("mkdir residual");
        fs::write(residual.join("old.exe"), b"old").expect("write old");
        cleanup_dir_if_exists(&residual);
        assert!(!residual.exists());
        cleanup_old_update_files();

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn test_extract_release_archive_layout() {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use tar::Builder;

        let dir = make_temp_dir("archive_layout");
        let tar_path = dir.join(ASSET_NAME);

        {
            let f = File::create(&tar_path).expect("create tar.gz");
            let gz = GzEncoder::new(f, Compression::default());
            let mut builder = Builder::new(gz);

            let bin_bytes = b"fake-elf-binary";
            let mut header = tar::Header::new_gnu();
            header.set_size(bin_bytes.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, "iris", &bin_bytes[..])
                .expect("append bin");

            let svg_bytes = b"<svg/>";
            let mut header_svg = tar::Header::new_gnu();
            header_svg.set_size(svg_bytes.len() as u64);
            header_svg.set_mode(0o644);
            header_svg.set_cksum();
            builder
                .append_data(
                    &mut header_svg,
                    "io.github.newtonh725.Iris.svg",
                    &svg_bytes[..],
                )
                .expect("append svg");

            builder.finish().expect("finish tar");
        }

        let extracted = extract_release_assets_from_tar_gz(&tar_path, &dir).expect("extract");
        assert!(extracted.binary.exists());
        assert!(extracted.icon_scalable.is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn test_upsert_desktop_version() {
        let with_key = "[Desktop Entry]\nName=Iris\nX-Iris-Version=1.4.0\nExec=iris %F\n";
        assert_eq!(
            upsert_desktop_version(with_key, "1.5.1"),
            "[Desktop Entry]\nName=Iris\nX-Iris-Version=1.5.1\nExec=iris %F\n"
        );

        let without_key = "[Desktop Entry]\nName=Iris\nExec=iris %F\n";
        assert_eq!(
            upsert_desktop_version(without_key, "1.5.1"),
            "[Desktop Entry]\nName=Iris\nExec=iris %F\nX-Iris-Version=1.5.1\n"
        );
    }
}
