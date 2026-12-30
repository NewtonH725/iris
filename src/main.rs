#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use std::backtrace::Backtrace;
use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use clap::Parser;

use iris::core::cache::ImageCache;
use iris::core::scanner::{scan_path, SortOrder};
use iris::core::updater::check_for_updates;

#[derive(Debug, Parser)]
#[command(name = "iris", version, about = "Fast native GNOME RAW photo viewer")]
struct Cli {
    /// Run core engine benchmark on a folder of RAW/JPG photos
    #[arg(long, value_name = "DIR")]
    bench: Option<PathBuf>,

    /// Check GitHub Releases for a newer version
    #[arg(long)]
    check_update: bool,

    /// Internal sandboxed LibRaw worker mode (read-only confined subprocess)
    #[arg(long, hide = true, value_name = "FILE")]
    libraw_worker: Option<PathBuf>,

    /// Optional photo file or folder to open in the GUI
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,
}

const MAX_CRASH_LOG_BYTES: u64 = 256 * 1024;

fn iris_cache_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(|p| PathBuf::from(p).join("iris"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|s| !s.is_empty()) {
            return Some(PathBuf::from(xdg).join("iris"));
        }
        std::env::var_os("HOME")
            .filter(|s| !s.is_empty())
            .map(|h| PathBuf::from(h).join(".cache").join("iris"))
    }
}

fn write_crash_log_entry(path: &Path, entry: &str) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
        #[cfg(unix)]
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() >= MAX_CRASH_LOG_BYTES {
            let prev = path.with_extension("log.prev");
            let _ = fs::rename(path, prev);
        }
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    opts.mode(0o600);
    if let Ok(mut file) = opts.open(path) {
        let _ = file.write_all(entry.as_bytes());
        let _ = file.flush();
    }
}

fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let thread = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_string();
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };
        let bt = Backtrace::force_capture();
        let entry = format!(
            "=== IRIS PANIC ts={ts} version={} thread={thread} location={location} ===\nmessage: {payload}\nbacktrace:\n{bt}\n",
            env!("CARGO_PKG_VERSION")
        );

        if let Some(cache_dir) = iris_cache_dir() {
            write_crash_log_entry(&cache_dir.join("crash.log"), &entry);
        }
        eprintln!("{entry}");
        default_hook(info);
    }));
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    // Fast path for the isolated LibRaw worker: avoid installing tracing/GUI hooks before Landlock.
    if let Some(raw_file) = cli.libraw_worker {
        return iris::core::sandbox::run_libraw_worker(&raw_file);
    }

    install_panic_hook();

    #[cfg(target_os = "windows")]
    attach_parent_console_if_cli();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    if cli.check_update {
        return run_check_update();
    }

    if let Some(dir) = cli.bench {
        return run_bench(&dir);
    }

    iris::ui::app::run_gui(cli.paths)
}

#[cfg(target_os = "windows")]
fn attach_parent_console_if_cli() {
    let has_cli_flag = std::env::args_os().skip(1).any(|arg| {
        let s = arg.to_string_lossy();
        s == "--bench"
            || s.starts_with("--bench=")
            || s == "--check-update"
            || s == "--help"
            || s == "-h"
            || s == "--version"
            || s == "-V"
    });
    if !has_cli_flag {
        return;
    }

    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    #[allow(non_snake_case)]
    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(dwProcessId: u32) -> i32;
    }
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

fn run_check_update() -> ExitCode {
    let current = env!("CARGO_PKG_VERSION");
    println!("Current version: v{current}");
    match check_for_updates() {
        Ok(Some(info)) => {
            println!("Update available: {} ({})", info.tag, info.html_url);
            println!("Download: {}", info.download_url);
            ExitCode::SUCCESS
        }
        Ok(None) => {
            println!("Iris is up to date.");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Update check failed: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_bench(dir: &Path) -> ExitCode {
    let t0 = Instant::now();
    let scan = match scan_path(dir, SortOrder::NaturalName) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Scan failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    let scan_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!(
        "Scanned {} ({} grouped assets) in {:.2} ms",
        scan.directory.display(),
        scan.assets.len(),
        scan_ms
    );

    if scan.assets.is_empty() {
        return ExitCode::SUCCESS;
    }

    let cache = ImageCache::with_defaults();

    for (i, asset) in scan.assets.iter().take(5).enumerate() {
        let t_img = Instant::now();
        match cache.get_or_decode_full(asset) {
            Ok(decoded) => {
                let ms = t_img.elapsed().as_secs_f64() * 1000.0;
                println!(
                    "  [{i}] {} ({:?}) -> {}x{} [{}] in {:.2} ms (EXIF: {:?}, {})",
                    asset.stem,
                    asset.kind,
                    decoded.width,
                    decoded.height,
                    decoded.source_label,
                    ms,
                    decoded.exif.camera_model,
                    decoded.exif.color_profile
                );
                cache.prefetch_around(&scan.assets, i);
            }
            Err(e) => {
                eprintln!("  [{i}] {} decode error: {e}", asset.stem);
            }
        }
    }

    std::thread::sleep(std::time::Duration::from_millis(150));
    let (fc, fb, tc, tb) = cache.stats();
    println!(
        "Cache stats: full={fc} ({:.1} MB), thumb={tc} ({:.1} MB)",
        fb as f64 / (1024.0 * 1024.0),
        tb as f64 / (1024.0 * 1024.0)
    );

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_crash_log_entry_creates_and_rotates_large_logs() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("iris_crash_log_{nanos}"));
        let log_path = dir.join("crash.log");

        let filler = "x".repeat(MAX_CRASH_LOG_BYTES as usize + 64);
        write_crash_log_entry(&log_path, &filler);
        write_crash_log_entry(&log_path, "second crash line\n");

        assert!(log_path.with_extension("log.prev").exists());
        let current = fs::read_to_string(&log_path).expect("read rotated log");
        assert_eq!(current, "second crash line\n");

        let _ = fs::remove_dir_all(&dir);
    }
}
