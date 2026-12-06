#!/usr/bin/env python3
"""Isolated behavioral acceptance for the Rust TUI & CLI (`corral-tui-rs`, `corral-rs`).

Runs repeatable focused probes without touching the developer's real data:
- disposable ``CORRAL_CACHE_DIR``, ``XDG_CONFIG_HOME``, and ``CORRAL_ISOLATE_MANAGED_HOSTS=1``,
- ``corral-tui-rs --demo --render-test 80x24`` and ``--demo --bench``,
- ``corral-rs describe``, ``list --json --limit 1``, and ``doctor --json``,
- optional ``cargo test -p corral-tui`` (pass ``--with-cargo``).

Usage (from ``cli/``)::

    python3 scripts/acceptance.py --json --artifacts-dir <dir>
    python3 scripts/acceptance.py --dry-run --json

Exit codes: 0 success, 1 setup/product-assertion failure, 2 usage, 6 timeout.
With ``--json`` stdout is a uniform ``{ok, data, error, meta}`` envelope.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

EXIT_OK = 0
EXIT_FAIL = 1
EXIT_USAGE = 2
EXIT_TIMEOUT = 6

ROOT = Path(__file__).resolve().parents[1]


def build_envelope(ok: bool, data=None, error=None, meta=None) -> dict:
    return {"ok": ok, "data": data, "error": error, "meta": meta or {"version": 1}}


def fail_envelope(category: str, message: str, hint: str = "") -> dict:
    return build_envelope(False, None, {"code": category, "message": message, "hint": hint}, {"version": 1})


def _cargo_env() -> dict[str, str]:
    env = os.environ.copy()
    cargo_bin = Path.home() / ".cargo" / "bin"
    if cargo_bin.is_dir():
        env["PATH"] = f"{cargo_bin}{os.pathsep}{env.get('PATH', '')}"
    return env


def _resolve_bin(name: str, fallback: str | None = None) -> str | None:
    for candidate in (
        ROOT / "corral-rs" / "target" / "release" / name,
        ROOT / "corral-rs" / "target" / "debug" / name,
        Path.home() / ".local" / "bin" / name,
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    return shutil.which(name) or (shutil.which(fallback) if fallback else None)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--json", action="store_true", help="Emit machine-readable JSON envelope")
    parser.add_argument("--dry-run", action="store_true", help="Report planned acceptance checks without running")
    parser.add_argument("--artifacts-dir", type=Path, help="Optional directory to save frame/report artifacts")
    parser.add_argument("--with-cargo", action="store_true", help="Also run `cargo test -p corral-tui`")
    parser.add_argument("--timeout", type=float, default=180.0, help="Per-command timeout in seconds")
    args = parser.parse_args(argv)

    cli_bin = _resolve_bin("corral-rs", "corral")
    tui_bin = _resolve_bin("corral-tui-rs")

    if args.dry_run:
        payload = build_envelope(
            True,
            {
                "dry_run": True,
                "cli_bin": cli_bin,
                "tui_bin": tui_bin,
                "checks": [
                    "corral-rs describe",
                    "corral-rs list --json --limit 1",
                    "corral-rs doctor --json",
                    "corral-tui-rs --demo --render-test 80x24",
                    "corral-tui-rs --demo --bench",
                ],
                "with_cargo": args.with_cargo,
            },
        )
        print(json.dumps(payload, ensure_ascii=False))
        return EXIT_OK

    if not cli_bin or not tui_bin:
        err = fail_envelope(
            "setup",
            "Could not find compiled corral-rs and corral-tui-rs binaries.",
            "Run `cargo build --manifest-path corral-rs/Cargo.toml --bin corral-rs --bin corral-tui-rs` first.",
        )
        print(json.dumps(err, ensure_ascii=False) if args.json else err["error"]["message"])
        return EXIT_FAIL

    started = time.monotonic()
    with tempfile.TemporaryDirectory(prefix="corral-accept-") as tmp:
        tmp_path = Path(tmp)
        env = _cargo_env()
        env["XDG_CONFIG_HOME"] = str(tmp_path / "config")
        env["XDG_CACHE_HOME"] = str(tmp_path / "cache")
        env["CORRAL_CACHE_DIR"] = str(tmp_path / "cache" / "corral")
        env["CORRAL_STATE_DIR"] = str(tmp_path / "config" / "corral" / "state")
        env["CORRAL_ISOLATE_MANAGED_HOSTS"] = "1"

        try:
            checks: dict[str, str] = {}
            for label, cmd, expect_json in (
                ("describe", [cli_bin, "describe"], True),
                ("list", [cli_bin, "list", "--json", "--limit", "1"], True),
                ("doctor", [cli_bin, "doctor", "--json"], True),
                ("render_test", [tui_bin, "--demo", "--render-test", "80x24"], False),
                ("bench", [tui_bin, "--demo", "--bench"], False),
            ):
                proc = subprocess.run(cmd, cwd=ROOT, env=env, capture_output=True, text=True, timeout=args.timeout)
                if proc.returncode != 0:
                    err = fail_envelope("product_assertion", f"{label} exited {proc.returncode}: {proc.stderr[-300:]}")
                    print(json.dumps(err, ensure_ascii=False) if args.json else err["error"]["message"])
                    return EXIT_FAIL
                if expect_json:
                    parsed = json.loads(proc.stdout)
                    if not isinstance(parsed, dict) or not parsed.get("ok"):
                        err = fail_envelope("product_assertion", f"{label} returned non-ok JSON envelope")
                        print(json.dumps(err, ensure_ascii=False) if args.json else err["error"]["message"])
                        return EXIT_FAIL
                elif not proc.stdout.strip():
                    err = fail_envelope("product_assertion", f"{label} produced empty output")
                    print(json.dumps(err, ensure_ascii=False) if args.json else err["error"]["message"])
                    return EXIT_FAIL
                if label == "render_test" and args.artifacts_dir:
                    args.artifacts_dir.mkdir(parents=True, exist_ok=True)
                    (args.artifacts_dir / "render-80x24.txt").write_text(proc.stdout, encoding="utf-8")
                checks[label] = "ok"

            if args.with_cargo:
                proc = subprocess.run(
                    ["cargo", "test", "-p", "corral-tui"],
                    cwd=ROOT / "corral-rs",
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=args.timeout,
                )
                if proc.returncode != 0:
                    err = fail_envelope("product_assertion", f"cargo test -p corral-tui failed: {proc.stdout[-400:]}")
                    print(json.dumps(err, ensure_ascii=False) if args.json else err["error"]["message"])
                    return EXIT_FAIL
                checks["cargo_test_tui"] = "ok"
        except subprocess.TimeoutExpired as exc:
            err = fail_envelope("timeout", f"Timed out running {exc.cmd}")
            print(json.dumps(err, ensure_ascii=False) if args.json else err["error"]["message"])
            return EXIT_TIMEOUT

    payload = build_envelope(
        True,
        {
            "checks": checks,
            "elapsed_s": round(time.monotonic() - started, 2),
        },
    )
    if args.json:
        print(json.dumps(payload, ensure_ascii=False))
    else:
        print(f"ACCEPTANCE PASSED ({len(checks)} checks in {payload['data']['elapsed_s']}s)")
    return EXIT_OK


if __name__ == "__main__":
    raise SystemExit(main())
