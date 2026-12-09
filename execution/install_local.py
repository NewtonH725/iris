#!/usr/bin/env python3
"""
User-space local installer for Iris on Ubuntu/GNOME (DOE Level 3).

Installs without sudo into ~/.local/:
- ~/.local/bin/iris (atomic rename, 0755)
- ~/.local/share/icons/hicolor/scalable/apps/io.github.newtonh725.Iris.svg
- ~/.local/share/icons/hicolor/symbolic/apps/io.github.newtonh725.Iris-symbolic.svg
- ~/.local/share/applications/io.github.newtonh725.Iris.desktop
- Optional RAW MIME default registration via xdg-mime (enabled by default; disable with --no-default-raw).
"""

import argparse
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

APP_ID = "io.github.newtonh725.Iris"
RAW_MIMES = [
    "image/x-fuji-raf",
    "image/x-adobe-dng",
    "image/x-sony-arw",
    "image/x-nikon-nef",
    "image/x-canon-cr2",
    "image/x-canon-cr3",
    "image/x-olympus-orf",
    "image/x-panasonic-rw2",
    "image/x-pentax-pef",
    "image/x-samsung-srw",
]


def build_env() -> dict[str, str]:
    env = os.environ.copy()
    cargo_bin = str(Path.home() / ".cargo" / "bin")
    if cargo_bin not in env.get("PATH", "").split(os.pathsep):
        env["PATH"] = f"{cargo_bin}{os.pathsep}{env.get('PATH', '')}"
    return env


def run_optional(cmd: list[str]) -> None:
    if shutil.which(cmd[0]) is None:
        return
    subprocess.run(cmd, check=False)


def read_cargo_version(cargo_toml: Path) -> str:
    content = cargo_toml.read_text(encoding="utf-8")
    match = re.search(r'^version\s*=\s*"([^"]+)"', content, re.MULTILINE)
    if not match:
        raise RuntimeError("Could not find package version in Cargo.toml")
    return match.group(1)


def render_desktop_file(template_path: Path, bin_path: Path, version: str) -> str:
    content = template_path.read_text(encoding="utf-8")
    return content.replace("@BIN_PATH@", str(bin_path)).replace("@APP_VERSION@", version)


def atomic_copy(src: Path, dst: Path, mode: int | None = None) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    tmp = dst.parent / f".{dst.name}.iris-install-tmp"
    shutil.copy2(src, tmp)
    if mode is not None:
        os.chmod(tmp, mode)
    os.replace(tmp, dst)


def main() -> int:
    parser = argparse.ArgumentParser(description="Install Iris locally in ~/.local/")
    parser.add_argument(
        "--skip-build",
        action="store_true",
        help="Use existing target/release/iris without running cargo build --release",
    )
    parser.add_argument(
        "--set-default-raw",
        dest="set_default_raw",
        action="store_true",
        default=True,
        help="Set Iris as default handler for RAW MIME types (default)",
    )
    parser.add_argument(
        "--no-default-raw",
        dest="set_default_raw",
        action="store_false",
        help="Do not change default RAW MIME handlers",
    )
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    version = read_cargo_version(repo_root / "Cargo.toml")
    env = build_env()

    if not args.skip_build:
        print(f"==> Building release binary (v{version})...", flush=True)
        res = subprocess.run(["cargo", "build", "--release"], cwd=repo_root, env=env)
        if res.returncode != 0:
            return res.returncode

    src_bin = repo_root / "target" / "release" / "iris"
    if not src_bin.is_file():
        print(f"[FAIL] Release binary not found at {src_bin}", file=sys.stderr)
        return 1

    local_bin_dir = Path.home() / ".local" / "bin"
    data_home = Path(os.environ.get("XDG_DATA_HOME") or (Path.home() / ".local" / "share"))
    apps_dir = data_home / "applications"
    scalable_dir = data_home / "icons" / "hicolor" / "scalable" / "apps"
    symbolic_dir = data_home / "icons" / "hicolor" / "symbolic" / "apps"
    actions_dir = data_home / "icons" / "hicolor" / "scalable" / "actions"

    dst_bin = local_bin_dir / "iris"
    atomic_copy(src_bin, dst_bin, mode=0o755)
    print(f"[OK] Installed binary: {dst_bin} (v{version})")

    packaging_dir = repo_root / "packaging"
    atomic_copy(
        packaging_dir / f"{APP_ID}.svg",
        scalable_dir / f"{APP_ID}.svg",
        mode=0o644,
    )
    atomic_copy(
        packaging_dir / f"{APP_ID}-symbolic.svg",
        symbolic_dir / f"{APP_ID}-symbolic.svg",
        mode=0o644,
    )
    funnel_svg = packaging_dir / "funnel-symbolic.svg"
    if funnel_svg.is_file():
        atomic_copy(
            funnel_svg,
            actions_dir / "funnel-symbolic.svg",
            mode=0o644,
        )
    print(f"[OK] Installed icons into {data_home / 'icons' / 'hicolor'}")

    desktop_content = render_desktop_file(
        packaging_dir / f"{APP_ID}.desktop.in",
        dst_bin,
        version,
    )
    apps_dir.mkdir(parents=True, exist_ok=True)
    desktop_dst = apps_dir / f"{APP_ID}.desktop"
    desktop_tmp = apps_dir / f".{APP_ID}.desktop.tmp"
    desktop_tmp.write_text(desktop_content, encoding="utf-8")
    os.chmod(desktop_tmp, 0o644)
    os.replace(desktop_tmp, desktop_dst)
    print(f"[OK] Installed desktop entry: {desktop_dst} (X-Iris-Version={version})")

    if shutil.which("desktop-file-validate"):
        val = subprocess.run(["desktop-file-validate", str(desktop_dst)])
        if val.returncode != 0:
            print("[FAIL] desktop-file-validate reported errors", file=sys.stderr)
            return val.returncode
        print("[OK] desktop-file-validate passed")

    run_optional(["update-desktop-database", str(apps_dir)])
    run_optional(["gtk-update-icon-cache", "-f", "-t", str(data_home / "icons" / "hicolor")])

    if args.set_default_raw and shutil.which("xdg-mime"):
        for mime in RAW_MIMES:
            subprocess.run(["xdg-mime", "default", f"{APP_ID}.desktop", mime], check=False)
        print("[OK] Registered Iris as default viewer for RAW MIME types")

    path_entries = os.environ.get("PATH", "").split(os.pathsep)
    if str(local_bin_dir) not in path_entries:
        print(
            f"\n[NOTE] {local_bin_dir} is not in your current PATH.\n"
            f'Add `export PATH="$HOME/.local/bin:$PATH"` to ~/.bashrc or ~/.profile if needed.',
            flush=True,
        )

    print("\nIris installed successfully.", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
