#!/usr/bin/env python3
"""
User-space uninstaller for Iris (DOE Level 3).

Removes ~/.local/bin/iris, icons, and .desktop entry without sudo.
Pass --purge-config to also remove ~/.config/iris/.
"""

import argparse
import os
import shutil
import subprocess
import sys
from pathlib import Path

APP_ID = "io.github.newtonh725.Iris"


def remove_if_exists(path: Path) -> None:
    if path.is_file() or path.is_symlink():
        path.unlink()
        print(f"[OK] Removed {path}")


def main() -> int:
    parser = argparse.ArgumentParser(description="Uninstall Iris from ~/.local/")
    parser.add_argument(
        "--purge-config",
        action="store_true",
        help="Also delete ~/.config/iris/ user preferences",
    )
    args = parser.parse_args()

    local_bin = Path.home() / ".local" / "bin" / "iris"
    data_home = Path(os.environ.get("XDG_DATA_HOME") or (Path.home() / ".local" / "share"))
    apps_dir = data_home / "applications"
    desktop_file = apps_dir / f"{APP_ID}.desktop"
    scalable_icon = data_home / "icons" / "hicolor" / "scalable" / "apps" / f"{APP_ID}.svg"
    symbolic_icon = data_home / "icons" / "hicolor" / "symbolic" / "apps" / f"{APP_ID}-symbolic.svg"
    funnel_icon = data_home / "icons" / "hicolor" / "scalable" / "actions" / "funnel-symbolic.svg"
    legacy_funnel_icon = data_home / "icons" / "hicolor" / "symbolic" / "actions" / "funnel-symbolic.svg"

    for p in (local_bin, desktop_file, scalable_icon, symbolic_icon, funnel_icon, legacy_funnel_icon):
        remove_if_exists(p)

    if shutil.which("update-desktop-database"):
        subprocess.run(["update-desktop-database", str(apps_dir)], check=False)
    if shutil.which("gtk-update-icon-cache"):
        subprocess.run(
            ["gtk-update-icon-cache", "-f", "-t", str(data_home / "icons" / "hicolor")],
            check=False,
        )

    if args.purge_config:
        cfg_base = Path(os.environ.get("XDG_CONFIG_HOME") or (Path.home() / ".config"))
        cfg_dir = cfg_base / "iris"
        if cfg_dir.is_dir():
            shutil.rmtree(cfg_dir)
            print(f"[OK] Purged {cfg_dir}")

    print("\nIris uninstalled.", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
