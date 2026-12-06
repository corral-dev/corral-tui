#!/usr/bin/env python3
"""Phone-input delivery & command-receipt acceptance via pure-Rust `corral-remote`.

Replaces the legacy Python `RemoteService` harness with `cargo test -p corral-remote`
covering `command_receipts` and `session_actions`.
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
    parser.add_argument("--dry-run", action="store_true", help="Print planned cargo test commands without executing")
    args = parser.parse_args(argv)

    commands = [
        ["cargo", "test", "-p", "corral-remote", "command_receipts"],
        ["cargo", "test", "-p", "corral-remote", "session_actions"],
    ]
    if args.dry_run:
        for cmd in commands:
            print("DRY RUN:", " ".join(cmd))
        return 0

    env = os.environ.copy()
    cargo_bin = Path.home() / ".cargo" / "bin"
    if cargo_bin.is_dir():
        env["PATH"] = f"{cargo_bin}{os.pathsep}{env.get('PATH', '')}"
    if not shutil.which("cargo", path=env.get("PATH")):
        print("remote-send-acceptance.py: cargo not found", file=sys.stderr)
        return 1

    for cmd in commands:
        proc = subprocess.run(cmd, cwd=ROOT / "corral-rs", env=env, check=False)
        if proc.returncode != 0:
            print("REMOTE-SEND-ACCEPTANCE FAIL")
            return proc.returncode
    print("REMOTE-SEND-ACCEPTANCE PASS")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
