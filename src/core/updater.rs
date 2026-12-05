use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use flate2::read::GzDecoder;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tar::Archive;

use crate::core::types::{IrisError, IrisResult};

pub const GITHUB_REPO: &str = "NewtonH725/iris";
pub const ASSET_NAME: &str = "iris-linux-x86_64.tar.gz";
pub const CHECKSUM_NAME: &str = "iris-linux-x86_64.tar.gz.sha256";
const CHECK_TIMEOUT_SECS: u64 = 5;

/// Metadata for an available GitHub Release update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag: String,
    pub release_notes: String,
    pub download_url: String,
    pub checksum_url: String,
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

/// Checks GitHub Releases for a newer version than `env!("CARGO_PKG_VERSION")`.
/// Uses a 5-second timeout so offline launches are never blocked.
pub fn check_for_updates() -> IrisResult<Option<ReleaseInfo>> {
    let url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
    let user_agent = format!("iris/{}", env!("CARGO_PKG_VERSION"));

    let resp = ureq::get(&url)
        .set("User-Agent", &user_agent)
        .set("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(CHECK_TIMEOUT_SECS))
        .call()
        .map_err(|e| IrisError::Updater(format!("GitHub API request failed: {e}")))?;

    let dto: GitHubReleaseDto = resp
        .into_json()
        .map_err(|e| IrisError::Updater(format!("Invalid GitHub JSON response: {e}")))?;

    parse_release_if_newer(env!("CARGO_PKG_VERSION"), dto)
}

fn parse_release_if_newer(
    current_version_str: &str,
    dto: GitHubReleaseDto,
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
        .find(|a| a.name == ASSET_NAME)
        .map(|a| a.browser_download_url.clone())
        .ok_or_else(|| IrisError::Updater(format!("Release missing asset '{ASSET_NAME}'")))?;

    let checksum_url = dto
        .assets
        .iter()
        .find(|a| a.name == CHECKSUM_NAME)
        .map(|a| a.browser_download_url.clone())
        .ok_or_else(|| IrisError::Updater(format!("Release missing asset '{CHECKSUM_NAME}'")))?;

    Ok(Some(ReleaseInfo {
        version: remote.to_string(),
        tag: dto.tag_name,
        release_notes: dto.body.unwrap_or_default(),
        download_url,
        checksum_url,
        html_url: dto.html_url,
    }))
}

/// Downloads the release archive and `.sha256` into a staging directory inside
/// the target binary's parent directory (same filesystem for atomic `rename`),
/// verifies SHA256 before extraction, extracts `iris`, sets `0755`, and
/// atomically replaces the current executable.
pub fn download_and_install_update<F>(info: &ReleaseInfo, mut progress_cb: F) -> IrisResult<()>
where
    F: FnMut(&str),
{
    download_and_install_update_with_progress(info, |_, msg| progress_cb(msg))
}

/// Same as `download_and_install_update`, but reports `(fraction_0_to_1, status_message)`.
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

    let staging_dir = exe_dir.join(".iris-update-staging");
    if staging_dir.exists() {
        let _ = fs::remove_dir_all(&staging_dir);
    }
    fs::create_dir_all(&staging_dir)?;

    let res = install_into_target(&staging_dir, &current_exe, info, &mut progress_cb);
    let _ = fs::remove_dir_all(&staging_dir);
    res
}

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
    download_to_file(&info.checksum_url, &checksum_path)?;
    let expected_sha = parse_sha256_file(&fs::read_to_string(&checksum_path)?)?;

    progress_cb(0.35, "Download archivio release...");
    download_to_file(&info.download_url, &archive_path)?;

    progress_cb(0.75, "Verifica integrità SHA256...");
    let actual_sha = compute_file_sha256(&archive_path)?;
    if actual_sha != expected_sha {
        return Err(IrisError::ChecksumMismatch {
            expected: expected_sha,
            actual: actual_sha,
        });
    }

    progress_cb(0.88, "Estrazione binario...");
    let extracted_bin = extract_binary_from_tar_gz(&archive_path, staging_dir)?;
    let mut perms = fs::metadata(&extracted_bin)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&extracted_bin, perms)?;

    progress_cb(0.96, "Sostituzione atomica eseguibile...");
    fs::rename(&extracted_bin, target_exe)?;
    progress_cb(1.0, "Aggiornamento installato.");
    Ok(())
}

fn download_to_file(url: &str, dest: &Path) -> IrisResult<()> {
    let user_agent = format!("iris/{}", env!("CARGO_PKG_VERSION"));
    let resp = ureq::get(url)
        .set("User-Agent", &user_agent)
        .timeout(Duration::from_secs(60))
        .call()
        .map_err(|e| IrisError::Updater(format!("Download failed ({url}): {e}")))?;

    let mut reader = resp.into_reader();
    let mut out = File::create(dest)?;
    std::io::copy(&mut reader, &mut out)?;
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

fn extract_binary_from_tar_gz(archive_path: &Path, staging_dir: &Path) -> IrisResult<PathBuf> {
    let file = File::open(archive_path)?;
    let gz = GzDecoder::new(file);
    let mut archive = Archive::new(gz);

    let mut extracted_bin: Option<PathBuf> = None;

    for entry_res in archive.entries()? {
        let mut entry = entry_res?;
        let entry_path = entry.path()?.into_owned();
        if let Some(name) = entry_path.file_name().and_then(|n| n.to_str()) {
            if name == "iris" {
                let out_path = staging_dir.join("iris.new");
                entry.unpack(&out_path)?;
                extracted_bin = Some(out_path);
                break;
            }
        }
    }

    extracted_bin.ok_or_else(|| {
        IrisError::Updater("Release archive does not contain 'iris' binary".to_string())
    })
}

/// Replaces the current process image with the updated binary and original CLI arguments.
pub fn restart_current_app() -> IrisResult<()> {
    let exe = std::env::current_exe()?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let err = Command::new(exe).args(args).exec();
    Err(IrisError::Io(err))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_semver_comparison_newer_and_same() {
        let dto = GitHubReleaseDto {
            tag_name: "v0.2.0".to_string(),
            body: Some("Bug fixes".to_string()),
            html_url: "https://github.com/NewtonH725/iris/releases/tag/v0.2.0".to_string(),
            assets: vec![
                GitHubAssetDto {
                    name: ASSET_NAME.to_string(),
                    browser_download_url: "https://example.com/iris.tar.gz".to_string(),
                },
                GitHubAssetDto {
                    name: CHECKSUM_NAME.to_string(),
                    browser_download_url: "https://example.com/iris.tar.gz.sha256".to_string(),
                },
            ],
        };

        let newer = parse_release_if_newer("0.1.0", dto).expect("parse");
        assert!(newer.is_some());
        assert_eq!(newer.as_ref().map(|r| r.version.as_str()), Some("0.2.0"));

        let same_dto = GitHubReleaseDto {
            tag_name: "v0.1.0".to_string(),
            body: None,
            html_url: "https://example.com".to_string(),
            assets: vec![],
        };
        let same = parse_release_if_newer("0.1.0", same_dto).expect("parse same");
        assert!(same.is_none());
    }

    #[test]
    fn test_parse_sha256_file() {
        let valid = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  iris-linux-x86_64.tar.gz\n";
        let parsed = parse_sha256_file(valid).expect("valid sha");
        assert_eq!(
            parsed,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert!(parse_sha256_file("not-a-sha").is_err());
    }
}
