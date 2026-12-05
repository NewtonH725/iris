#!/usr/bin/env python3
"""
Deterministic build and verification script for Iris (DOE Level 3).

Runs in sequence:
1. cargo fmt --check
2. cargo clippy --all-targets -- -D warnings
3. cargo test
4. cargo build --release

Exits immediately with non-zero status on the first failure.
"""

import os
import subprocess
import sys
from pathlib import Path


def build_env() -> dict[str, str]:
    """Ensure ~/.cargo/bin is in PATH for non-interactive shells."""
    env = os.environ.copy()
    cargo_bin = str(Path.home() / ".cargo" / "bin")
    current_path = env.get("PATH", "")
    if cargo_bin not in current_path.split(os.pathsep):
        env["PATH"] = f"{cargo_bin}{os.pathsep}{current_path}"
    return env


def run_step(name: str, cmd: list[str], cwd: Path, env: dict[str, str]) -> None:
    print(f"\n==> [{name}] {' '.join(cmd)}", flush=True)
    result = subprocess.run(cmd, cwd=cwd, env=env)
    if result.returncode != 0:
        print(f"\n[FAIL] Step '{name}' failed with exit code {result.returncode}", file=sys.stderr)
        sys.exit(result.returncode)
    print(f"[OK] {name}", flush=True)


def main() -> int:
    repo_root = Path(__file__).resolve().parent.parent
    env = build_env()

    steps = [
        ("Format Check", ["cargo", "fmt", "--check"]),
        ("Clippy Lint", ["cargo", "clippy", "--all-targets", "--", "-D", "warnings"]),
        ("Unit & Integration Tests", ["cargo", "test"]),
        ("Release Build", ["cargo", "build", "--release"]),
    ]

    for name, cmd in steps:
        run_step(name, cmd, repo_root, env)

    print("\nAll verification checks passed cleanly.", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
