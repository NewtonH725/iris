#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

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

    /// Optional photo file or folder to open in the GUI
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,
}

fn main() -> ExitCode {
    #[cfg(target_os = "windows")]
    attach_parent_console_if_cli();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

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
