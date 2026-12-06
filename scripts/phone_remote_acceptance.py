#!/usr/bin/env python3
"""按手机 App 真实请求契约验收远程状态、配对与 RPC 套件（纯 Rust 版）。"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


@dataclass
class CaseResult:
    name: str
    ok: bool
    detail: str
    seconds: float = 0.0


@dataclass
class Report:
    cases: list[CaseResult] = field(default_factory=list)


def _resolve_corral_bin() -> str | None:
    for candidate in (
        ROOT / "corral-rs" / "target" / "release" / "corral-rs",
        ROOT / "corral-rs" / "target" / "debug" / "corral-rs",
        Path.home() / ".local" / "bin" / "corral-rs",
        Path.home() / ".local" / "bin" / "corral",
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    return shutil.which("corral-rs") or shutil.which("corral")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--dry-run", action="store_true", help="Only verify binary/CLI status without running cargo")
    parser.add_argument("--json", action="store_true", help="Emit machine-readable JSON report")
    args = parser.parse_args(argv)

    report = Report()
    corral_bin = _resolve_corral_bin()
    if not corral_bin:
        msg = "corral-rs binary not found; build corral-rs first"
        if args.json:
            print(json.dumps({"ok": False, "error": msg}))
        else:
            print(msg, file=sys.stderr)
        return 1

    with tempfile.TemporaryDirectory(prefix="corral-phone-accept-") as tmp:
        tmp_path = Path(tmp)
        env = os.environ.copy()
        cargo_bin = Path.home() / ".cargo" / "bin"
        if cargo_bin.is_dir():
            env["PATH"] = f"{cargo_bin}{os.pathsep}{env.get('PATH', '')}"
        env["XDG_CONFIG_HOME"] = str(tmp_path / "config")
        env["XDG_CACHE_HOME"] = str(tmp_path / "cache")
        env["CORRAL_CACHE_DIR"] = str(tmp_path / "cache" / "corral")
        env["CORRAL_STATE_DIR"] = str(tmp_path / "config" / "corral" / "state")
        env["CORRAL_ISOLATE_MANAGED_HOSTS"] = "1"

        for name, cmd in (
            ("remote_status", [corral_bin, "remote", "status", "--json"]),
            ("remote_pair_dry_run", [corral_bin, "remote", "pair", "--dry-run", "--json"]),
        ):
            t0 = time.monotonic()
            proc = subprocess.run(cmd, cwd=ROOT, env=env, capture_output=True, text=True, check=False)
            ok = proc.returncode == 0
            if ok:
                try:
                    parsed = json.loads(proc.stdout)
                    ok = bool(isinstance(parsed, dict) and parsed.get("ok"))
                except ValueError:
                    ok = False
            report.cases.append(
                CaseResult(
                    name=name,
                    ok=ok,
                    detail="ok" if ok else (proc.stderr or proc.stdout)[:200],
                    seconds=round(time.monotonic() - t0, 3),
                )
            )

        if not args.dry_run and shutil.which("cargo", path=env.get("PATH")):
            t0 = time.monotonic()
            proc = subprocess.run(
                ["cargo", "test", "-p", "corral-remote"],
                cwd=ROOT / "corral-rs",
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            report.cases.append(
                CaseResult(
                    name="cargo_test_corral_remote",
                    ok=proc.returncode == 0,
                    detail="passed" if proc.returncode == 0 else proc.stdout[-300:],
                    seconds=round(time.monotonic() - t0, 3),
                )
            )

    all_ok = all(case.ok for case in report.cases)
    if args.json:
        print(
            json.dumps(
                {
                    "ok": all_ok,
                    "cases": [
                        {"name": c.name, "ok": c.ok, "detail": c.detail, "seconds": c.seconds}
                        for c in report.cases
                    ],
                },
                ensure_ascii=False,
                indent=2,
            )
        )
    else:
        for c in report.cases:
            print(f"[{'PASS' if c.ok else 'FAIL'}] {c.name} ({c.seconds}s): {c.detail}")
    return 0 if all_ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
