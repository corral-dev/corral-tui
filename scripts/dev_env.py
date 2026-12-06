#!/usr/bin/env python3
"""Prepare, inspect, and run commands in a pure-Rust Corral checkout."""
from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any

SCRIPT_ROOT = Path(__file__).resolve().parents[1]
_SUMMARY_LINES = 18
_COMMAND_TIMEOUT = 60 * 60


class CliParser(argparse.ArgumentParser):
    json_requested = False

    def error(self, message: str) -> None:
        if self.json_requested or "--json" in sys.argv:
            emit(
                {
                    "ok": False,
                    "data": None,
                    "error": {"code": "usage_error", "message": message},
                    "meta": {"version": 1},
                },
                2,
                json_mode=True,
            )
            raise SystemExit(2)
        super().error(message)


def emit(result: dict[str, Any], exit_code: int, *, json_mode: bool) -> int:
    if json_mode:
        print(json.dumps(result, ensure_ascii=False, separators=(",", ":")))
    elif result["ok"]:
        data = result["data"] or {}
        print(data.get("summary", "Ready."))
        for warning in data.get("warnings", ()):
            print(f"Warning: {warning}")
        if data.get("log_path"):
            print(f"Details: {data['log_path']}")
    else:
        error = result.get("error") or {}
        print(f"Error [{error.get('code', 'failure')}]: {error.get('message', 'Command failed.')}", file=sys.stderr)
        for next_command in error.get("next_commands", ()):
            print(f"Next: {next_command}", file=sys.stderr)
        if error.get("log_path"):
            print(f"Details: {error['log_path']}", file=sys.stderr)
    return exit_code


def envelope(data: dict[str, Any] | None = None, *, error: dict[str, Any] | None = None) -> dict[str, Any]:
    return {"ok": error is None, "data": data if error is None else None, "error": error, "meta": {"version": 1}}


def _error(code: str, message: str, *, next_commands: list[str] | None = None, log_path: str | None = None) -> dict[str, Any]:
    err: dict[str, Any] = {"code": code, "message": message}
    if next_commands:
        err["next_commands"] = next_commands
    if log_path:
        err["log_path"] = log_path
    return envelope(error=err)


def _cargo_env() -> dict[str, str]:
    env = os.environ.copy()
    cargo_bin = Path.home() / ".cargo" / "bin"
    if cargo_bin.is_dir():
        env["PATH"] = f"{cargo_bin}{os.pathsep}{env.get('PATH', '')}"
    return env


def _log_dir(repo: Path) -> Path:
    return repo / "corral-rs" / "target" / "dev-env-logs"


def _command_name(argv: list[str]) -> str:
    if not argv:
        return "command"
    return re.sub(r"[^A-Za-z0-9_.-]+", "_", Path(argv[0]).name)[:32] or "command"


def _new_log_path(repo: Path, command: str) -> Path:
    stamp = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    return _log_dir(repo) / f"{stamp}-{os.getpid()}-{command}.log"


def _relative_log(path: Path, repo: Path) -> str:
    try:
        return path.relative_to(repo).as_posix()
    except ValueError:
        return str(path)


def _run_logged(
    argv: list[str],
    *,
    repo: Path,
    env: dict[str, str] | None = None,
    timeout: int = _COMMAND_TIMEOUT,
) -> tuple[int, Path, str]:
    log_path = _new_log_path(repo, _command_name(argv))
    log_path.parent.mkdir(parents=True, exist_ok=True)
    with log_path.open("w", encoding="utf-8") as log:
        log.write(f"argv0={Path(argv[0]).name if argv else ''} argc={len(argv)}\n")
        log.write(f"cwd={repo}\n\n")
        log.flush()
        try:
            completed = subprocess.run(
                argv,
                cwd=repo,
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=log,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=timeout,
                check=False,
            )
            returncode = completed.returncode
        except subprocess.TimeoutExpired:
            log.write(f"\ncommand timed out after {timeout}s\n")
            returncode = 124
        except OSError as exc:
            log.write(f"\ncommand could not start: {type(exc).__name__}\n")
            returncode = 127
    with log_path.open("rb") as log:
        log.seek(0, os.SEEK_END)
        size = log.tell()
        log.seek(max(0, size - 64 * 1024))
        tail_bytes = log.read()
    tail_lines = tail_bytes.decode("utf-8", errors="replace").splitlines()[-_SUMMARY_LINES:]
    tail = "\n".join(line[:500] for line in tail_lines)
    return returncode, log_path, tail


def _read_workspace_version(cargo_toml: Path) -> str:
    text = cargo_toml.read_text(encoding="utf-8")
    match = re.search(r'(?ms)^\[workspace\.package\].*?^version\s*=\s*"([^"]+)"', text)
    if match:
        return match.group(1)
    fallback = re.search(r'(?m)^version\s*=\s*"([^"]+)"', text)
    return fallback.group(1) if fallback else "unknown"


def validate_repo(value: str) -> tuple[Path, str, str]:
    repo = Path(value).expanduser().resolve()
    cargo_toml = repo / "corral-rs" / "Cargo.toml"
    if not repo.is_dir() or not cargo_toml.is_file():
        raise ValueError("--repo must name a Corral CLI checkout containing corral-rs/Cargo.toml")
    return repo, "corral", _read_workspace_version(cargo_toml)


def _probe_cmd(argv: list[str], env: dict[str, str]) -> dict[str, Any]:
    binary = shutil.which(argv[0], path=env.get("PATH"))
    if not binary:
        return {"available": False, "path": None, "version": None}
    try:
        res = subprocess.run(
            [binary, *argv[1:]],
            capture_output=True,
            text=True,
            stdin=subprocess.DEVNULL,
            env=env,
            timeout=15,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return {"available": False, "path": binary, "version": None}
    first_line = (res.stdout or res.stderr or "").strip().splitlines()
    return {
        "available": res.returncode == 0,
        "path": binary,
        "version": first_line[0] if first_line else None,
    }


def _missing_tools(tools: dict[str, dict[str, Any]]) -> list[str]:
    return [name for name, info in tools.items() if not info.get("available")]


def doctor(repo_arg: str) -> tuple[dict[str, Any], bool]:
    repo, project_name, project_version = validate_repo(repo_arg)
    env = _cargo_env()
    tools = {
        "cargo": _probe_cmd(["cargo", "--version"], env),
        "rustc": _probe_cmd(["rustc", "--version"], env),
        "rustfmt": _probe_cmd(["cargo", "fmt", "--version"], env),
        "clippy": _probe_cmd(["cargo", "clippy", "--version"], env),
        "tmux": _probe_cmd(["tmux", "-V"], env),
        "uv": _probe_cmd(["uv", "--version"], env),
    }

    cargo_toml = repo / "corral-rs" / "Cargo.toml"
    cargo_lock = repo / "corral-rs" / "Cargo.lock"
    lock_state = "current" if cargo_lock.is_file() else "missing"

    plugins_info: dict[str, Any] = {}
    for name in ("smartlist", "workflow", "a2a"):
        pdir = repo / "plugins" / name
        plugins_info[name] = {
            "present": pdir.is_dir(),
            "has_tests": (pdir / "tests").is_dir(),
            "has_pyproject": (pdir / "pyproject.toml").is_file(),
        }

    blockers: list[str] = []
    warnings: list[str] = []
    for required in ("cargo", "rustc", "tmux"):
        if not tools[required]["available"]:
            blockers.append(f"missing required tool: {required}")
    for lint_tool in ("rustfmt", "clippy"):
        if not tools[lint_tool]["available"]:
            warnings.append(f"missing Rust lint component: {lint_tool}")
    if not tools["uv"]["available"]:
        warnings.append("uv is not installed; plugin pytest runs (smartlist/workflow) will be skipped")
    if not cargo_lock.is_file():
        warnings.append("corral-rs/Cargo.lock is missing")

    ready = not blockers
    summary = (
        f"Corral Rust workspace ({project_version}) is ready."
        if ready
        else f"Corral Rust workspace ({project_version}) is not ready: {'; '.join(blockers)}."
    )
    data = {
        "summary": summary,
        "project": project_name,
        "version": project_version,
        "repo": str(repo),
        "manifest": str(cargo_toml),
        "ready": ready,
        "tools": tools,
        "plugins": plugins_info,
        "lock": {"state": lock_state, "path": str(cargo_lock)},
        "dependency_check": {"ok": ready, "workspace": "corral-rs"},
        "warnings": warnings,
        "blockers": blockers,
    }
    return data, ready


def _plan_prepare(repo: Path) -> tuple[list[str], list[str]]:
    env = _cargo_env()
    steps: list[str] = []
    reasons: list[str] = []
    if not shutil.which("cargo", path=env.get("PATH")):
        reasons.append("cargo is unavailable")
    else:
        steps.append("fetch Rust workspace dependencies (cargo fetch --manifest-path corral-rs/Cargo.toml)")
    if shutil.which("uv", path=env.get("PATH")):
        for name in ("smartlist", "workflow"):
            if (repo / "plugins" / name / "pyproject.toml").is_file():
                steps.append(f"verify plugin/{name} pytest environment via uv")
    return steps, reasons


def _prepare(repo: Path) -> tuple[bool, Path | None, str]:
    env = _cargo_env()
    if not shutil.which("cargo", path=env.get("PATH")):
        return False, None, "cargo is unavailable; install Rust toolchain first"
    code, log_path, tail = _run_logged(
        ["cargo", "fetch", "--manifest-path", str(repo / "corral-rs" / "Cargo.toml")],
        repo=repo,
        env=env,
    )
    if code != 0:
        return False, log_path, f"cargo fetch failed (exit {code}); {tail[-400:]}"
    return True, log_path, "Prepared Corral Rust workspace dependencies."


def _build_parser() -> CliParser:
    parser = CliParser(description="Prepare, inspect, and run commands in a pure-Rust Corral checkout.")
    sub = parser.add_subparsers(dest="action", required=True)
    for name in ("doctor", "check"):
        p = sub.add_parser(name)
        p.add_argument("--repo", default=str(SCRIPT_ROOT))
        p.add_argument("--json", action="store_true")
    prep = sub.add_parser("prepare")
    prep.add_argument("--repo", default=str(SCRIPT_ROOT))
    prep.add_argument("--python", default=None, help="Ignored legacy option kept for CLI compatibility")
    prep.add_argument("--dry-run", action="store_true")
    prep.add_argument("--json", action="store_true")
    run_p = sub.add_parser("run")
    run_p.add_argument("--repo", default=str(SCRIPT_ROOT))
    run_p.add_argument("--dry-run", action="store_true")
    run_p.add_argument("--json", action="store_true")
    run_p.add_argument("command", nargs=argparse.REMAINDER)
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = _build_parser()
    raw_args = argv if argv is not None else sys.argv[1:]
    json_requested = "--json" in raw_args
    parser.json_requested = json_requested
    for subparser in parser._subparsers._group_actions[0].choices.values():
        subparser.json_requested = json_requested
    args = parser.parse_args(argv)
    json_mode = bool(args.json)

    try:
        repo, project_name, _project_version = validate_repo(args.repo)
    except (OSError, ValueError) as exc:
        return emit(_error("invalid_repo", str(exc)), 2, json_mode=json_mode)

    if args.action in {"doctor", "check"}:
        data, ready = doctor(str(repo))
        if args.action == "check":
            data = {
                "summary": data["summary"],
                "project": data["project"],
                "ready": data["ready"],
                "missing_tools": _missing_tools(data["tools"]),
                "dependency_check": data["dependency_check"],
                "lock_state": data["lock"]["state"],
                "warnings": data["warnings"],
                "blockers": data["blockers"],
            }
        return emit(envelope(data), 0 if ready else 1, json_mode=json_mode)

    if args.action == "prepare":
        if args.dry_run:
            steps, reasons = _plan_prepare(repo)
            data = {
                "summary": f"Dry run: prepare would run {len(steps)} step(s), no changes made.",
                "project": project_name,
                "steps": steps,
                "blocking_reasons": reasons,
            }
            result = envelope(data)
            result["meta"]["dry_run"] = True
            return emit(result, 0, json_mode=json_mode)
        ok, log_path, summary = _prepare(repo)
        if not ok:
            details = _relative_log(log_path, repo) if log_path else None
            return emit(_error("prepare_failed", summary, log_path=details), 1, json_mode=json_mode)
        data, ready = doctor(str(repo))
        data["summary"] = summary if ready else f"Prepared {project_name}, but readiness checks still fail."
        data["log_path"] = _relative_log(log_path, repo) if log_path else None
        if not ready:
            return emit(
                envelope(
                    error={
                        "code": "not_ready",
                        "message": data["summary"],
                        "log_path": data["log_path"],
                        "diagnostics": data,
                    }
                ),
                1,
                json_mode=json_mode,
            )
        return emit(envelope(data), 0, json_mode=json_mode)

    command = list(args.command)
    if command and command[0] == "--":
        command.pop(0)
    if not command:
        return emit(_error("usage_error", "run requires a command after --"), 2, json_mode=json_mode)
    env = _cargo_env()
    env["CORRAL_ISOLATE_MANAGED_HOSTS"] = "1"
    if args.dry_run:
        data = {
            "summary": "Dry run: command resolved, nothing executed.",
            "project": project_name,
            "argv": [Path(part).name for part in command],
            "cwd": repo.name,
        }
        result = envelope(data)
        result["meta"]["dry_run"] = True
        return emit(result, 0, json_mode=json_mode)
    _readiness, ready = doctor(str(repo))
    if not ready:
        hint = f"python3 {SCRIPT_ROOT / 'scripts' / 'dev_env.py'} prepare --repo {shlex.quote(str(repo))}"
        return emit(
            _error(
                "not_ready",
                "prepare this checkout and resolve the reported blockers before running commands",
                next_commands=[hint],
            ),
            1,
            json_mode=json_mode,
        )
    code, log_path, tail = _run_logged(command, repo=repo, env=env)
    data = {
        "summary": f"Command {'passed' if code == 0 else f'failed with exit {code}'}; full output is in the log.",
        "project": project_name,
        "exit_code": code,
        "log_path": _relative_log(log_path, repo),
        "tail": tail,
    }
    if code:
        return emit(
            envelope(
                error={
                    "code": "command_failed",
                    "message": data["summary"],
                    "log_path": data["log_path"],
                    "exit_code": code,
                    "tail": tail,
                }
            ),
            1,
            json_mode=json_mode,
        )
    return emit(envelope(data), 0, json_mode=json_mode)


if __name__ == "__main__":
    raise SystemExit(main())
