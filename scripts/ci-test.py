#!/usr/bin/env python3
"""纯 Rust CI 与本机门禁入口：对齐 .githooks/pre-push，覆盖 corral-rs 与 corral-tui-rs。

步骤：
  1. Lint（除非 --skip-lint）：
     - corral-rs（单一 workspace，含 corral-core/corral-tmux/corral-daemon/corral-remote/corral-cli/corral-tui）: cargo fmt --all --check + cargo clippy --workspace --all-targets -- -D warnings
  2. 测试（除非 --lint-only）：
     - corral-rs: cargo test --workspace
  3. 二进制冒烟与 TUI 无头渲染/性能基线（除非 --lint-only 或 --skip-smoke）：
     - corral-rs --version / --help / list --json --limit 1
     - corral-tui-rs --demo --render-test 80x24
     - corral-tui-rs --demo --bench

完整通过后写入 git 目录下的完整检查戳（--check-stamp 可复用）。
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

_SCRIPTS_DIR = Path(__file__).resolve().parent
if str(_SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS_DIR))
import ci_stamp  # noqa: E402

ROOT = _SCRIPTS_DIR.parent
CORRAL_RS = ROOT / "corral-rs"

# 避免当前 Agent 会话环境变量污染测试输出。
for _agent_var in (
    "CLAUDE_CODE_SESSION_ID",
    "CODEX_THREAD_ID",
    "OPENCODE_SESSION_ID",
    "PI_SESSION_ID",
    "ANTIGRAVITY_CONVERSATION_ID",
    "CORRAL_RUNTIME",
    "CORRAL_SESSION_ID",
    "PICKUP_RUNTIME",
    "PICKUP_SESSION_ID",
    "SC_RUNTIME",
    "SC_SESSION_ID",
):
    os.environ.pop(_agent_var, None)

_TEST_RESULT_RE = re.compile(r"test result: ok\. (\d+) passed; (\d+) failed;")


def _cargo_env() -> dict[str, str]:
    env = os.environ.copy()
    cargo_bin = Path.home() / ".cargo" / "bin"
    if (cargo_bin / "cargo").is_file():
        env["PATH"] = f"{cargo_bin}{os.pathsep}{env.get('PATH', '')}"
    return env


def _run_step(label: str, argv: list[str], *, cwd: Path, env: dict[str, str]) -> tuple[int, str]:
    print(f"==> {label}", flush=True)
    started = time.monotonic()
    proc = subprocess.run(
        argv,
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        check=False,
    )
    elapsed = time.monotonic() - started
    if proc.stdout:
        sys.stdout.write(proc.stdout)
        if not proc.stdout.endswith("\n"):
            sys.stdout.write("\n")
        sys.stdout.flush()
    status = "ok" if proc.returncode == 0 else f"FAILED (exit {proc.returncode})"
    print(f"    [{status}, {elapsed:.1f}s]", flush=True)
    return proc.returncode, proc.stdout or ""


def run_lint(env: dict[str, str]) -> list[str]:
    failures: list[str] = []
    steps = [
        ("corral-rs: cargo fmt --all --check", ["cargo", "fmt", "--all", "--check"], CORRAL_RS),
        (
            "corral-rs: cargo clippy --workspace --all-targets -- -D warnings",
            ["cargo", "clippy", "--workspace", "--all-targets", "--", "-D", "warnings"],
            CORRAL_RS,
        ),
    ]
    try:
        installed = subprocess.run(
            ["rustup", "target", "list", "--installed"],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        if installed.returncode == 0 and "x86_64-pc-windows-gnu" in installed.stdout.splitlines():
            steps.append(
                (
                    "corral-rs: cargo check --target x86_64-pc-windows-gnu -p corral-tui",
                    ["cargo", "check", "--target", "x86_64-pc-windows-gnu", "-p", "corral-tui"],
                    CORRAL_RS,
                )
            )
    except (FileNotFoundError, subprocess.SubprocessError):
        pass
    for label, argv, cwd in steps:
        rc, _ = _run_step(label, argv, cwd=cwd, env=env)
        if rc != 0:
            failures.append(label)
    return failures


def run_tests(env: dict[str, str]) -> tuple[int, list[str]]:
    failures: list[str] = []
    ran_tests = 0
    steps = [
        ("corral-rs: cargo test --workspace", ["cargo", "test", "--workspace"], CORRAL_RS),
    ]
    for label, argv, cwd in steps:
        rc, out = _run_step(label, argv, cwd=cwd, env=env)
        for match in _TEST_RESULT_RE.finditer(out):
            ran_tests += int(match.group(1))
        if rc != 0:
            failures.append(label)
    return ran_tests, failures


def run_smoke(env: dict[str, str]) -> tuple[int, list[str]]:
    failures: list[str] = []
    checks = 0

    for label, argv, cwd in (
        ("build corral-rs + corral-tui-rs", ["cargo", "build", "--bin", "corral-rs", "--bin", "corral-tui-rs"], CORRAL_RS),
    ):
        rc, _ = _run_step(label, argv, cwd=cwd, env=env)
        if rc != 0:
            failures.append(label)
            return checks, failures

    target_root = Path(env.get("CARGO_TARGET_DIR") or (CORRAL_RS / "target"))
    corral_bin = target_root / "debug" / "corral-rs"
    tui_bin = target_root / "debug" / "corral-tui-rs"

    smoke_steps = [
        ("smoke: corral-rs --version", [str(corral_bin), "--version"], ROOT),
        ("smoke: corral-rs --help", [str(corral_bin), "--help"], ROOT),
        ("smoke: corral-rs list --json --limit 1", [str(corral_bin), "list", "--json", "--limit", "1"], ROOT),
        ("smoke: corral-tui-rs --demo --render-test 80x24", [str(tui_bin), "--demo", "--render-test", "80x24"], ROOT),
        ("smoke: corral-tui-rs --demo --bench", [str(tui_bin), "--demo", "--bench"], ROOT),
    ]
    for label, argv, cwd in smoke_steps:
        checks += 1
        rc, out = _run_step(label, argv, cwd=cwd, env=env)
        if rc != 0:
            failures.append(label)
            continue
        if "list --json" in label:
            try:
                json.loads(out)
            except json.JSONDecodeError as exc:
                print(f"ERROR: {label} emitted invalid JSON: {exc}", file=sys.stderr)
                failures.append(label)
        elif "--render-test" in label and not out.strip():
            print(f"ERROR: {label} produced empty render output", file=sys.stderr)
            failures.append(label)
        elif "--bench" in label and "render (" not in out:
            print(f"ERROR: {label} did not print benchmark summary", file=sys.stderr)
            failures.append(label)

    return checks, failures


_PYTEST_PASSED_RE = re.compile(r"(\d+) passed")


def run_plugin_tests(env: dict[str, str]) -> tuple[int, list[str]]:
    failures: list[str] = []
    ran = 0
    uv_bin = shutil.which("uv", path=env.get("PATH"))
    if not uv_bin:
        return 0, []
    for name in ("smartlist",):
        pdir = ROOT / "plugins" / name
        if not (pdir / "tests").is_dir():
            continue
        label = f"plugin/{name}: pytest"
        rc, out = _run_step(
            label,
            [uv_bin, "run", "--with", "pytest", "pytest", "-q"],
            cwd=pdir,
            env=env,
        )
        m = _PYTEST_PASSED_RE.search(out)
        if m:
            ran += int(m.group(1))
        if rc != 0:
            failures.append(label)
    return ran, failures


def run_tui_e2e(env: dict[str, str], *, with_win: bool = False) -> tuple[int, list[str]]:
    e2e_script = ROOT / "scripts" / "tui_e2e.py"
    if not e2e_script.is_file():
        return 0, []
    has_mux = shutil.which("tmux", path=env.get("PATH")) or shutil.which("psmux", path=env.get("PATH"))
    failures: list[str] = []
    ran = 0
    tui_bin = CORRAL_RS / "target" / "debug" / ("corral-tui-rs.exe" if os.name == "nt" else "corral-tui-rs")
    if has_mux:
        cmd = [sys.executable, str(e2e_script), "--target", "local"]
        if tui_bin.is_file():
            cmd.extend(["--tui-bin", str(tui_bin)])
        label = "e2e: corral-tui-rs real-PTY (local)"
        rc, _ = _run_step(label, cmd, cwd=ROOT, env=env)
        ran += 11
        if rc != 0:
            failures.append(label)
    if with_win:
        label = "e2e: corral-tui-rs real-PTY (ssh:win)"
        rc, _ = _run_step(label, [sys.executable, str(e2e_script), "--target", "ssh:win"], cwd=ROOT, env=env)
        ran += 11
        if rc != 0:
            failures.append(label)
    return ran, failures


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Corral 纯 Rust CI 与本机门禁入口")
    parser.add_argument("--lint-only", action="store_true", help="只跑 rustfmt + clippy")
    parser.add_argument("--skip-lint", action="store_true", help="跳过 rustfmt + clippy，只跑测试与冒烟")
    parser.add_argument("--skip-smoke", action="store_true", help="跳过二进制冒烟与 TUI --bench/--render-test")
    parser.add_argument("--skip-plugins", action="store_true", help="跳过官方 Python 插件（smartlist）测试")
    parser.add_argument("--skip-tui-e2e", action="store_true", help="跳过真实 PTY 端到端交互测试（tui_e2e.py）")
    parser.add_argument("--with-win-e2e", action="store_true", help="额外在远程 Windows 测试机（ssh:win）跑一遍 tui_e2e.py")
    parser.add_argument("--check-stamp", action="store_true", help="检查本工作区完整检查戳是否有效")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.lint_only and args.skip_lint:
        print("错误：--lint-only 与 --skip-lint 不能同时使用", file=sys.stderr)
        return 2

    if args.check_stamp:
        if ci_stamp.stamp_matches(ROOT):
            print("ok: ci stamp matches current worktree and Rust toolchain")
            return 0
        return 1

    env = _cargo_env()
    if not shutil.which("cargo", path=env.get("PATH")):
        print("错误：未找到 cargo，请先安装 Rust 工具链", file=sys.stderr)
        return 1

    fingerprint = ci_stamp.worktree_fingerprint(ROOT)
    failures: list[str] = []
    ran_tests = 0

    if not args.skip_lint:
        failures.extend(run_lint(env))
        if args.lint_only:
            return 0 if not failures else 1

    if not failures:
        test_count, test_failures = run_tests(env)
        ran_tests += test_count
        failures.extend(test_failures)

    if not failures and not args.skip_smoke:
        smoke_count, smoke_failures = run_smoke(env)
        ran_tests += smoke_count
        failures.extend(smoke_failures)

    if not failures and not args.skip_tui_e2e:
        e2e_count, e2e_failures = run_tui_e2e(env, with_win=args.with_win_e2e)
        ran_tests += e2e_count
        failures.extend(e2e_failures)

    if not failures and not args.skip_plugins:
        plugin_count, plugin_failures = run_plugin_tests(env)
        ran_tests += plugin_count
        failures.extend(plugin_failures)

    report = {
        "phase": "final",
        "coverage_ok": not failures,
        "ran_tests": ran_tests,
        "failed_ids": failures,
    }
    print("CORRAL_CI_TEST_REPORT:" + json.dumps(report, ensure_ascii=False), flush=True)

    if failures:
        print(f"门禁失败（{len(failures)} 项）：{', '.join(failures)}", file=sys.stderr)
        return 1

    if not args.skip_lint and not args.skip_smoke:
        try:
            ci_stamp.write_stamp(ROOT, fingerprint=fingerprint)
        except (OSError, subprocess.SubprocessError):
            pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
