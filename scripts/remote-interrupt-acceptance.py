#!/usr/bin/env python3
"""session.interrupt acceptance via the pure-Rust `corral-remote` test suite.

Replaces the legacy Python `RemoteService` harness with `cargo test -p corral-remote`
for `session_actions` / `interrupt` dispatch verification.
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
    args, _extra = parser.parse_known_args(argv)

    cmd = ["cargo", "test", "-p", "corral-remote", "session_actions"]
    if args.dry_run:
        print("DRY RUN:", " ".join(cmd))
        return 0

    env = os.environ.copy()
    cargo_bin = Path.home() / ".cargo" / "bin"
    if cargo_bin.is_dir():
        env["PATH"] = f"{cargo_bin}{os.pathsep}{env.get('PATH', '')}"
    if not shutil.which("cargo", path=env.get("PATH")):
        print("remote-interrupt-acceptance.py: cargo not found", file=sys.stderr)
        return 1

    proc = subprocess.run(cmd, cwd=ROOT / "corral-rs", env=env, check=False)
    if proc.returncode == 0:
        print("ACCEPTANCE PASSED")
    return proc.returncode


if __name__ == "__main__":
    raise SystemExit(main())
