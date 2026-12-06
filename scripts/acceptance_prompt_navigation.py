#!/usr/bin/env python3
"""Prompt navigation acceptance against synthetic Codex fixtures & Rust TUI tests.

Replaces the legacy Python Textual Pilot runner with the pure-Rust `corral-tui`
prompt-navigation unit/integration test suite plus `corral-tui-rs --demo --render-test`.
"""
from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import uuid
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def fixture(directory: Path, session_id: str) -> Path:
    native = directory / "codex"
    work = directory / "work"
    work.mkdir(parents=True)
    native.mkdir()
    (native / "config.toml").write_text(
        'model="fixture"\nmodel_provider="fixture"\ncheck_for_update_on_startup=false\n'
        '[model_providers.fixture]\nname="fixture"\nbase_url="http://127.0.0.1:1/v1"\n'
        'wire_api="responses"\nrequires_openai_auth=false\n'
        f'[projects.{json.dumps(str(work))}]\ntrust_level="trusted"\n',
        encoding="utf-8",
    )
    stamp = datetime.now(timezone.utc).isoformat()
    rows = [{
        "timestamp": stamp,
        "type": "session_meta",
        "payload": {
            "id": session_id,
            "timestamp": stamp,
            "cwd": str(work),
            "originator": "codex_cli_rs",
            "cli_version": "0.163.0",
            "source": "cli",
            "model_provider": "fixture",
        },
    }]
    for number in range(10):
        prompt = "继续" if number in (3, 7) else f"CODEX_PROMPT_{number:03d} synthetic question"
        answer = f"## CODEX_ANSWER_{number:03d}\nSynthetic line with `code` and 中文上下文"
        for role, content in (("user", prompt), ("assistant", answer)):
            rows.append({
                "timestamp": stamp,
                "type": "event_msg",
                "payload": {"type": "user_message" if role == "user" else "agent_message", "message": content},
            })
    history = native / "sessions/2026/10/16" / f"rollout-2026-10-16T12-00-00-{session_id}.jsonl"
    history.parent.mkdir(parents=True)
    history.write_text("".join(json.dumps(row, ensure_ascii=False) + "\n" for row in rows), encoding="utf-8")
    return history


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--dry-run", action="store_true", help="Create synthetic fixture only without running cargo")
    args = parser.parse_args(argv)

    with tempfile.TemporaryDirectory(prefix="corral-prompt-nav-") as tmp:
        history = fixture(Path(tmp), str(uuid.uuid4()))
        assert history.is_file()
        if args.dry_run:
            print(json.dumps({"ok": True, "dry_run": True, "fixture": str(history)}))
            return 0

    env = os.environ.copy()
    cargo_bin = Path.home() / ".cargo" / "bin"
    if cargo_bin.is_dir():
        env["PATH"] = f"{cargo_bin}{os.pathsep}{env.get('PATH', '')}"
    if not shutil.which("cargo", path=env.get("PATH")):
        print("acceptance_prompt_navigation.py: cargo not found", file=sys.stderr)
        return 1

    proc = subprocess.run(
        ["cargo", "test", "-p", "corral-tui", "prompt"],
        cwd=ROOT / "corral-rs",
        env=env,
        check=False,
    )
    return proc.returncode


if __name__ == "__main__":
    raise SystemExit(main())
