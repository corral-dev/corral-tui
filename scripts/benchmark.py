#!/usr/bin/env python3
"""corral 可复现性能基准；只输出耗时和数量，不输出任何会话正文。"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import statistics
import subprocess
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def _resolve_binary(name: str, fallback: str | None = None) -> str:
    candidates: list[Path] = [
        ROOT / "corral-rs" / "target" / "release" / name,
        ROOT / "corral-rs" / "target" / "debug" / name,
        Path.home() / ".local" / "bin" / name,
    ]
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    found = shutil.which(name) or (shutil.which(fallback) if fallback else None)
    if found:
        return found
    raise SystemExit(f"benchmark.py: binary not found: {name} (build corral-rs first)")


def _measure(fn, rounds: int) -> dict:
    values = []
    for _ in range(rounds):
        started = time.perf_counter()
        fn()
        values.append((time.perf_counter() - started) * 1000)
    ordered = sorted(values)
    return {
        "rounds": rounds,
        "p50_ms": round(statistics.median(values), 3),
        "p95_ms": round(ordered[min(len(ordered) - 1, int(len(ordered) * 0.95))], 3),
        "max_ms": round(max(values), 3),
    }


def _scan_once(corral_bin: str, limit: int) -> int:
    proc = subprocess.run(
        [corral_bin, "list", "--json", "--limit", str(limit), "--top", str(limit)],
        capture_output=True,
        text=True,
        check=True,
    )
    payload = json.loads(proc.stdout)
    data = payload.get("data") if isinstance(payload, dict) else {}
    sessions = data.get("sessions") if isinstance(data, dict) else []
    return len(sessions) if isinstance(sessions, list) else 0


def main() -> None:
    parser = argparse.ArgumentParser(description="运行 corral 本地性能基准（不输出会话内容）。")
    parser.add_argument("--rounds", type=int, default=12)
    parser.add_argument("--limit", type=int, default=50)
    args = parser.parse_args()

    corral_bin = _resolve_binary("corral-rs", "corral")
    tui_bin = _resolve_binary("corral-tui-rs")

    last_count = 0

    def scan() -> None:
        nonlocal last_count
        last_count = _scan_once(corral_bin, args.limit)

    started = time.perf_counter()
    scan()
    first_process_scan_ms = round((time.perf_counter() - started) * 1000, 3)

    bench_proc = subprocess.run(
        [tui_bin, "--demo", "--bench"],
        capture_output=True,
        text=True,
        check=True,
    )
    output = {
        "engine": "rust",
        "corral_bin": corral_bin,
        "tui_bin": tui_bin,
        "scan_first_process_ms": first_process_scan_ms,
        "scan_warm": _measure(scan, max(3, args.rounds // 4)),
        "session_count": last_count,
        "tui_demo_bench": bench_proc.stdout.strip().splitlines(),
    }
    print(json.dumps(output, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
