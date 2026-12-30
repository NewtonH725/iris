#!/usr/bin/env python3
"""
Deterministic release orchestration script for Iris (DOE Level 3).

Default mode (multi-platform GitHub Actions CI):
1. Run execution/verify_build.py locally to guarantee clean format, lint, tests, and build.
2. Parse package version from Cargo.toml.
3. Create annotated git tag v<version> and push `origin main` + `origin v<version>`
   so `.github/workflows/release.yml` builds and publishes both:
   - iris-linux-x86_64.tar.gz (+ .sha256)
   - Iris-Setup-x86_64.exe (+ .sha256)

Optional `--local-only` mode (legacy Linux-only local packaging):
1. Verify build locally.
2. Package target/release/iris into .tmp/iris-linux-x86_64.tar.gz + .sha256.
3. Create tag and publish directly via `gh release create`.
"""

import argparse
import hashlib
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


def extract_changelog_notes(repo_root: Path, tag: str) -> str:
    changelog_path = repo_root / "CHANGELOG.md"
    if not changelog_path.is_file():
        raise RuntimeError("CHANGELOG.md not found at repository root")
    content = changelog_path.read_text(encoding="utf-8")
    pattern = rf"^##\s+{re.escape(tag)}\s*\n(.*?)(?=^##\s+|\Z)"
    match = re.search(pattern, content, re.MULTILINE | re.DOTALL)
    notes = match.group(1).strip() if match else ""
    if not notes:
        raise RuntimeError(f"Missing or empty '## {tag}' section in CHANGELOG.md")
    return notes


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


def ensure_clean_worktree(repo_root: Path) -> None:
    res = subprocess.run(
        ["git", "status", "--porcelain"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=True,
    )
    if res.stdout.strip():
        print(
            "[FAIL] Working tree is not clean. Commit or stash changes before releasing.",
            file=sys.stderr,
        )
        sys.exit(1)


def main() -> int:
    parser = argparse.ArgumentParser(description="Prepare and trigger an Iris release.")
    parser.add_argument(
        "--local-only",
        action="store_true",
        help="Legacy Linux-only local tar.gz packaging and direct gh release upload.",
    )
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    ensure_clean_worktree(repo_root)

    # 1. Verify clean build & tests locally first
    run_checked([sys.executable, str(repo_root / "execution" / "verify_build.py")], repo_root)

    # 2. Read version & validate concise CHANGELOG.md entry
    version = read_cargo_version(repo_root / "Cargo.toml")
    tag = f"v{version}"
    release_notes = extract_changelog_notes(repo_root, tag)

    if not args.local_only:
        # 3. Push main & annotated tag to trigger multi-platform CI workflow
        run_checked(["git", "tag", "-a", tag, "-m", f"Release {tag}"], repo_root)
        run_checked(["git", "push", "origin", "main"], repo_root)
        run_checked(["git", "push", "origin", tag], repo_root)
        print(
            f"\nTag {tag} pushed. GitHub Actions workflow `.github/workflows/release.yml` "
            "will build Linux & Windows assets and publish the release.",
            flush=True,
        )
        return 0

    # Legacy Linux-only local packaging
    tmp_dir = repo_root / ".tmp"
    tmp_dir.mkdir(parents=True, exist_ok=True)
    binary_path = repo_root / "target" / "release" / "iris"
    if not binary_path.is_file():
        print(f"[FAIL] Release binary not found at {binary_path}", file=sys.stderr)
        return 1

    archive_path = tmp_dir / ASSET_NAME
    version_file = tmp_dir / "VERSION"
    version_file.write_text(f"v{version}\n", encoding="utf-8")
    packaging_dir = repo_root / "packaging"
    scalable_icon = packaging_dir / "io.github.newtonh725.Iris.svg"
    symbolic_icon = packaging_dir / "io.github.newtonh725.Iris-symbolic.svg"
    with tarfile.open(archive_path, "w:gz") as tar:
        tar.add(binary_path, arcname="iris")
        tar.add(version_file, arcname="VERSION")
        if scalable_icon.is_file():
            tar.add(scalable_icon, arcname="io.github.newtonh725.Iris.svg")
        if symbolic_icon.is_file():
            tar.add(symbolic_icon, arcname="io.github.newtonh725.Iris-symbolic.svg")
    print(f"[OK] Packaged {archive_path}", flush=True)

    checksum = compute_sha256(archive_path)
    checksum_path = tmp_dir / CHECKSUM_NAME
    checksum_path.write_text(f"{checksum}  {ASSET_NAME}\n", encoding="utf-8")
    print(f"[OK] Checksum {checksum_path}: {checksum}", flush=True)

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
            "--notes",
            release_notes,
        ],
        repo_root,
    )

    print(f"\nLinux-only release {tag} published successfully.", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
