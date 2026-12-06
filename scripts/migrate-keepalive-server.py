#!/usr/bin/env python3
"""One-time move of a clamped keepalive server to an app-class launchd job.

A keepalive tmux server started from a launchd job keeps launchd's CPU/I/O
clamp for its whole life, and so does every hosted agent. The clamp cannot
be lifted in place, so this script:

1. checks `corral doctor --json` and active hosted sessions (`corral list --live --keepalive --json`),
   refusing to proceed while any hosted session is busy (`working`/`waiting`) unless `--force`;
2. ends the old server (`tmux -L corral-keepalive kill-server`);
3. starts a clean server outside the clamped job and probes pane scheduling priority.

Every step is appended to ~/.cache/corral/keepalive-migration.log.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

SOCKET_NAME = "corral-keepalive"
PROBE = "migration-probe"


def _cache_dir() -> Path:
    override = os.environ.get("CORRAL_CACHE_DIR", "").strip()
    if override:
        return Path(override).expanduser()
    xdg = os.environ.get("XDG_CACHE_HOME", "").strip()
    if xdg:
        return Path(xdg).expanduser() / "corral"
    return Path.home() / ".cache" / "corral"


LOG = _cache_dir() / "keepalive-migration.log"


def _corral_bin() -> str:
    for candidate in (
        Path.home() / ".local" / "bin" / "corral",
        Path.home() / ".local" / "bin" / "corral-rs",
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    return shutil.which("corral") or shutil.which("corral-rs") or "corral"


def log(event: str, **fields: object) -> None:
    LOG.parent.mkdir(parents=True, exist_ok=True)
    line = {"ts": time.strftime("%Y-%m-%dT%H:%M:%S"), "event": event, **fields}
    with open(LOG, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(line, ensure_ascii=False) + "\n")


def tmux(*args: str) -> subprocess.CompletedProcess:
    return subprocess.run(
        ["tmux", "-L", SOCKET_NAME, *args],
        capture_output=True,
        text=True,
        timeout=10,
        check=False,
    )


def hosted_names() -> list[str]:
    out = tmux("list-sessions", "-F", "#{session_name}")
    return [n for n in out.stdout.split() if n] if out.returncode == 0 else []


def busy_hosted(names: list[str]) -> dict[str, str]:
    if not names:
        return {}
    proc = subprocess.run(
        [_corral_bin(), "list", "--live", "--keepalive", "--json", "--limit", "200"],
        capture_output=True,
        text=True,
        timeout=20,
        check=False,
    )
    if proc.returncode != 0:
        return {n: "probe_failed" for n in names}
    try:
        payload = json.loads(proc.stdout)
        data = payload.get("data") if isinstance(payload, dict) else {}
        sessions = data.get("sessions") if isinstance(data, dict) else []
    except ValueError:
        return {n: "probe_invalid_json" for n in names}
    blocked: dict[str, str] = {}
    for item in sessions if isinstance(sessions, list) else []:
        if not isinstance(item, dict):
            continue
        kname = str(item.get("keepalive_name") or "")
        attention = str(item.get("attention") or "none").lower()
        if kname in names and attention in {"working", "waiting"}:
            blocked[kname] = attention
    return blocked


def wait_until_idle(max_wait: float, poll: float, *, force: bool = False) -> bool:
    if force:
        log("forced_busy_bypass")
        print("migrate-keepalive-server: --force bypasses the busy wait", flush=True)
        return True
    deadline = time.monotonic() + max_wait
    while True:
        busy = busy_hosted(hosted_names())
        if not busy:
            return True
        if time.monotonic() >= deadline:
            log("gave_up_busy", busy=busy)
            print(f"migrate-keepalive-server: still busy, giving up: {sorted(busy)}", flush=True)
            return False
        log("waiting_busy", busy=busy)
        print(f"migrate-keepalive-server: waiting, busy sessions: {sorted(busy)}", flush=True)
        time.sleep(poll)


def probe_pane_priority() -> int | None:
    tmux("new-session", "-d", "-s", PROBE, "--", "sleep", "20")
    try:
        pid = tmux("display-message", "-p", "-t", PROBE, "#{pane_pid}").stdout.strip()
        if not pid.isdigit():
            return None
        return os.getpriority(os.PRIO_PROCESS, int(pid))
    except OSError:
        return None
    finally:
        tmux("kill-session", "-t", f"={PROBE}")


def doctor_keepalive() -> dict:
    proc = subprocess.run(
        [_corral_bin(), "doctor", "--json"],
        capture_output=True,
        text=True,
        timeout=20,
        check=False,
    )
    if proc.returncode != 0:
        return {}
    try:
        payload = json.loads(proc.stdout)
        data = payload.get("data") if isinstance(payload, dict) else {}
        return (data.get("keepalive_server") if isinstance(data, dict) else None) or {}
    except ValueError:
        return {}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--delay", type=float, default=0.0, help="seconds to wait before starting")
    parser.add_argument("--max-wait", type=float, default=6 * 3600, help="give up if agents stay busy")
    parser.add_argument("--poll", type=float, default=30.0)
    parser.add_argument(
        "--force",
        action="store_true",
        help="restart even if the server is not clamped, and do not wait for busy sessions",
    )
    args = parser.parse_args()
    time.sleep(args.delay)
    before = doctor_keepalive()
    running = bool(hosted_names())
    log("start", before=before, running=running)
    if running and not before.get("clamped") and not args.force:
        log("skipped_not_clamped")
        return 0
    if running:
        if not wait_until_idle(args.max_wait, args.poll, force=args.force):
            return 2
        ended = hosted_names()
        tmux("kill-server")
        for _ in range(100):
            if tmux("list-sessions").returncode != 0:
                break
            time.sleep(0.1)
        log("old_server_ended", sessions=ended)
    pane_priority = probe_pane_priority()
    after = doctor_keepalive()
    ok = not after.get("clamped") and (pane_priority is None or pane_priority >= 0)
    log("done", after=after, pane_priority=pane_priority, ok=ok)
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
