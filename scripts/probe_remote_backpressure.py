#!/usr/bin/env python3
"""Backpressure & transport verification via pure-Rust `corral-remote`.

Replaces the legacy Python `corral.remote.transport.writer` WebSocket probe with
`cargo test -p corral-remote` transport/gateway checks.
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--dry-run", action="store_true", help="Print planned cargo test command without executing")
    args = parser.parse_args(argv)

    cmd = ["cargo", "test", "-p", "corral-remote", "gateway"]
    if args.dry_run:
        print("DRY RUN:", " ".join(cmd))
        return 0

    env = os.environ.copy()
    cargo_bin = Path.home() / ".cargo" / "bin"
    if cargo_bin.is_dir():
        env["PATH"] = f"{cargo_bin}{os.pathsep}{env.get('PATH', '')}"
    if not shutil.which("cargo", path=env.get("PATH")):
        print("probe_remote_backpressure.py: cargo not found", file=sys.stderr)
        return 1

    proc = subprocess.run(cmd, cwd=ROOT / "corral-rs", env=env, check=False)
    if proc.returncode == 0:
        print("real Rust remote gateway/backpressure checks passed")
    return proc.returncode


if __name__ == "__main__":
    raise SystemExit(main())
