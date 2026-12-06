#!/usr/bin/env python3
"""
Deterministic release packaging and GitHub Release publishing script (DOE Level 3).

Steps:
1. Run execution/verify_build.py to guarantee a clean, tested release binary.
2. Parse package version from Cargo.toml.
3. Package target/release/iris into .tmp/iris-linux-x86_64.tar.gz.
4. Compute SHA256 into .tmp/iris-linux-x86_64.tar.gz.sha256.
5. Create annotated git tag v<version> and publish release via `gh release create`.
"""

import hashlib
import os
import re
import subprocess
import sys
import tarfile
from pathlib import Path

ASSET_NAME = "iris-linux-x86_64.tar.gz"
CHECKSUM_NAME = f"{ASSET_NAME}.sha256"


def read_cargo_version(cargo_toml: Path) -> str:
    content = cargo_toml.read_text(encoding="utf-8")
    match = re.search(r'^version\s*=\s*"([^"]+)"', content, re.MULTILINE)
    if not match:
        raise RuntimeError("Could not find package version in Cargo.toml")
    return match.group(1)


def compute_sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest()


def run_checked(cmd: list[str], cwd: Path) -> None:
    print(f"==> {' '.join(cmd)}", flush=True)
    result = subprocess.run(cmd, cwd=cwd)
    if result.returncode != 0:
        sys.exit(result.returncode)


def main() -> int:
    repo_root = Path(__file__).resolve().parent.parent
    tmp_dir = repo_root / ".tmp"
    tmp_dir.mkdir(parents=True, exist_ok=True)

    # 1. Verify clean build & tests
    run_checked([sys.executable, str(repo_root / "execution" / "verify_build.py")], repo_root)

    # 2. Read version
    version = read_cargo_version(repo_root / "Cargo.toml")
    tag = f"v{version}"
    binary_path = repo_root / "target" / "release" / "iris"
    if not binary_path.is_file():
        print(f"[FAIL] Release binary not found at {binary_path}", file=sys.stderr)
        return 1

    # 3. Package tar.gz in .tmp/ (binary + Adwaita SVG icons)
    archive_path = tmp_dir / ASSET_NAME
    packaging_dir = repo_root / "packaging"
    scalable_icon = packaging_dir / "io.github.newtonh725.Iris.svg"
    symbolic_icon = packaging_dir / "io.github.newtonh725.Iris-symbolic.svg"
    with tarfile.open(archive_path, "w:gz") as tar:
        tar.add(binary_path, arcname="iris")
        if scalable_icon.is_file():
            tar.add(scalable_icon, arcname="io.github.newtonh725.Iris.svg")
        if symbolic_icon.is_file():
            tar.add(symbolic_icon, arcname="io.github.newtonh725.Iris-symbolic.svg")
    print(f"[OK] Packaged {archive_path}", flush=True)

    # 4. Generate .sha256
    checksum = compute_sha256(archive_path)
    checksum_path = tmp_dir / CHECKSUM_NAME
    checksum_path.write_text(f"{checksum}  {ASSET_NAME}\n", encoding="utf-8")
    print(f"[OK] Checksum {checksum_path}: {checksum}", flush=True)

    # 5. Tag & publish GitHub Release
    run_checked(["git", "tag", "-a", tag, "-m", f"Release {tag}"], repo_root)
    run_checked(["git", "push", "origin", tag], repo_root)
    run_checked(
        [
            "gh",
            "release",
            "create",
            tag,
            str(archive_path),
            str(checksum_path),
            "--title",
            f"Iris {tag}",
            "--generate-notes",
        ],
        repo_root,
    )

    print(f"\nRelease {tag} published successfully.", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
