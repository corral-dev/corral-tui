#!/usr/bin/env python3
"""Repeatable host-side benchmark for pure-Rust Corral session list, show, share, and search.

Output contains timings, counts, and sizes only — never a session key, title,
cwd, prompt text, or user-history path.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def _resolve_corral_bin() -> str:
    for candidate in (
        ROOT / "corral-rs" / "target" / "release" / "corral-rs",
        ROOT / "corral-rs" / "target" / "debug" / "corral-rs",
        Path.home() / ".local" / "bin" / "corral-rs",
        Path.home() / ".local" / "bin" / "corral",
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    found = shutil.which("corral-rs") or shutil.which("corral")
    if not found:
        raise SystemExit("remote_open_benchmark.py: could not locate corral-rs binary")
    return found


def _timed(argv: list[str], *, env: dict[str, str]) -> tuple[float, dict]:
    started = time.perf_counter()
    proc = subprocess.run(argv, cwd=ROOT, env=env, capture_output=True, text=True, check=True)
    elapsed_ms = round((time.perf_counter() - started) * 1000, 3)
    return elapsed_ms, json.loads(proc.stdout)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--samples", type=int, default=5, help="Maximum sessions to benchmark (default: 5)")
    parser.add_argument("--limit", type=int, default=100, help="Per-runtime scan depth (default: 100)")
    parser.add_argument("--json", dest="json_out", type=Path, help="Optional file path to write JSON report")
    args = parser.parse_args(argv)

    corral_bin = _resolve_corral_bin()
    with tempfile.TemporaryDirectory(prefix="corral-open-bench-") as tmp:
        tmp_path = Path(tmp)
        env = os.environ.copy()
        env["CORRAL_CACHE_DIR"] = str(tmp_path / "cache")
        env["XDG_CACHE_HOME"] = str(tmp_path / "xdg-cache")
        env["CORRAL_ISOLATE_MANAGED_HOSTS"] = "1"

        cold_ms, list_payload = _timed(
            [corral_bin, "list", "--json", "--fresh", "--limit", str(args.limit), "--top", str(args.samples)],
            env=env,
        )
        warm_ms, _ = _timed(
            [corral_bin, "list", "--json", "--limit", str(args.limit), "--top", str(args.samples)],
            env=env,
        )
        sessions = ((list_payload.get("data") or {}).get("sessions") or [])[: max(1, args.samples)]

        show_times: list[float] = []
        share_times: list[float] = []
        for item in sessions:
            ref = str(item.get("ref") or item.get("corral_id") or "")
            if not ref:
                continue
            dt_show, _ = _timed([corral_bin, "show", ref, "--json"], env=env)
            show_times.append(dt_show)
            dt_share, _ = _timed([corral_bin, "share", ref, "--json", "--top", "20"], env=env)
            share_times.append(dt_share)

        report = {
            "schema_version": 2,
            "engine": "rust",
            "generated_at": datetime.now(timezone.utc).isoformat(),
            "limit": args.limit,
            "sample_count": len(show_times),
            "list_cold_ms": cold_ms,
            "list_warm_ms": warm_ms,
            "show_median_ms": round(statistics.median(show_times), 3) if show_times else 0.0,
            "share_median_ms": round(statistics.median(share_times), 3) if share_times else 0.0,
        }

    rendered = json.dumps(report, ensure_ascii=False, indent=2)
    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(rendered + "\n", encoding="utf-8")
    print(rendered)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
