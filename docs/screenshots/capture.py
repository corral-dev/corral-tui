#!/usr/bin/env python3
"""Render headless frames from `corral-tui-rs --demo --render-test` and verify README screenshot assets.

Replaces the legacy Python Textual Pilot harness after the pure-Rust cutover.
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
OUT_DIR = Path(__file__).resolve().parent
EXPECTED_ASSETS = (
    "demo-dark.gif",
    "demo-light.gif",
    "split-demo-dark.gif",
    "split-demo-light.gif",
    "filter-dark.gif",
    "filter-light.gif",
    "prompts-dark.gif",
    "prompts-light.gif",
    "actions-dark.gif",
    "actions-light.gif",
    "search-dark.gif",
    "search-light.gif",
    "new-session-dark.gif",
    "new-session-light.gif",
    "live-tui-dark.png",
    "live-tui-light.png",
    "split-panes-dark.png",
    "split-panes-light.png",
    "a2a-dark.png",
    "a2a-light.png",
)


def _resolve_tui_bin() -> str:
    for candidate in (
        ROOT / "corral-rs" / "target" / "release" / "corral-tui-rs",
        ROOT / "corral-rs" / "target" / "debug" / "corral-tui-rs",
        Path.home() / ".local" / "bin" / "corral-tui-rs",
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    found = shutil.which("corral-tui-rs")
    if not found:
        raise SystemExit("capture.py: could not locate corral-tui-rs binary (build corral-rs first)")
    return found


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--size", default="120x32", help="Headless render-test dimensions WxH (default: 120x32)")
    parser.add_argument("--theme", choices=("light", "dark"), default="light", help="Demo TUI theme")
    parser.add_argument("--dump-txt", type=Path, help="Optional path to write rendered text frame")
    args = parser.parse_args(argv)

    tui_bin = _resolve_tui_bin()
    proc = subprocess.run(
        [tui_bin, "--demo", "--theme", args.theme, "--render-test", args.size],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=True,
    )
    frame = proc.stdout
    if not frame.strip():
        raise SystemExit("capture.py: corral-tui-rs --demo --render-test returned empty output")
    if args.dump_txt:
        args.dump_txt.write_text(frame, encoding="utf-8")
        print(f"wrote {args.dump_txt}")

    missing = [name for name in EXPECTED_ASSETS if not (OUT_DIR / name).is_file()]
    if missing:
        print(f"capture.py: missing README assets: {', '.join(missing)}", file=sys.stderr)
        return 1

    print(f"verified headless Rust TUI render ({args.size}, {args.theme}) and {len(EXPECTED_ASSETS)} assets in {OUT_DIR}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
