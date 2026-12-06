#!/usr/bin/env python3
"""Verify a clean pure-Rust Corral installation (`corral` + `corral-tui-rs`).

Checks `--version`, `describe`, `doctor`, `list --json --limit 1`, and
`corral-tui-rs --demo --render-test 80x24` inside an isolated XDG environment.
"""
from __future__ import annotations

import argparse
import json
import os
import pathlib
import shutil
import subprocess
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[1]


def _run(cmd: list[str], *, env: dict[str, str], check_json: bool = False) -> str:
    print("+", " ".join(cmd), flush=True)
    proc = subprocess.run(cmd, check=True, cwd=ROOT, env=env, capture_output=True, text=True)
    if check_json:
        json.loads(proc.stdout)
    return proc.stdout


def _resolve_binaries(bin_dir: pathlib.Path | None, build: bool) -> tuple[pathlib.Path, pathlib.Path]:
    if build:
        env = os.environ.copy()
        cargo_bin = pathlib.Path.home() / ".cargo" / "bin"
        if cargo_bin.is_dir():
            env["PATH"] = f"{cargo_bin}{os.pathsep}{env.get('PATH', '')}"
        subprocess.run(
            [
                "cargo",
                "build",
                "--release",
                "--manifest-path",
                str(ROOT / "corral-rs" / "Cargo.toml"),
                "--bin",
                "corral-rs",
                "--bin",
                "corral-tui-rs",
            ],
            check=True,
            cwd=ROOT,
            env=env,
        )
        target = ROOT / "corral-rs" / "target" / "release"
        return target / "corral-rs", target / "corral-tui-rs"

    candidates = []
    if bin_dir is not None:
        candidates.append(bin_dir)
    candidates.extend([
        pathlib.Path.home() / ".local" / "bin",
        ROOT / "corral-rs" / "target" / "release",
        ROOT / "corral-rs" / "target" / "debug",
    ])
    for directory in candidates:
        cli_bin = directory / "corral"
        if not cli_bin.is_file():
            cli_bin = directory / "corral-rs"
        tui_bin = directory / "corral-tui-rs"
        if cli_bin.is_file() and tui_bin.is_file():
            return cli_bin, tui_bin

    found_cli = shutil.which("corral") or shutil.which("corral-rs")
    found_tui = shutil.which("corral-tui-rs")
    if found_cli and found_tui:
        return pathlib.Path(found_cli), pathlib.Path(found_tui)
    raise SystemExit(
        "error: could not locate corral/corral-rs and corral-tui-rs binaries "
        "(pass --bin-dir <dir> or --build)"
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=pathlib.Path, help="Directory containing corral / corral-tui-rs")
    parser.add_argument("--build", action="store_true", help="Build release binaries from corral-rs before verifying")
    parser.add_argument(
        "--with-remote",
        action="store_true",
        help="Also verify `corral remote status --json` in the isolated environment",
    )
    args = parser.parse_args(argv)

    cli_bin, tui_bin = _resolve_binaries(args.bin_dir, args.build)

    with tempfile.TemporaryDirectory(prefix="corral-clean-install-") as tmp:
        tmp_path = pathlib.Path(tmp)
        env = os.environ.copy()
        env["XDG_CONFIG_HOME"] = str(tmp_path / "config")
        env["XDG_CACHE_HOME"] = str(tmp_path / "cache")
        env["CORRAL_CACHE_DIR"] = str(tmp_path / "cache" / "corral")
        env["CORRAL_STATE_DIR"] = str(tmp_path / "config" / "corral" / "state")
        env["CORRAL_ISOLATE_MANAGED_HOSTS"] = "1"

        version_out = _run([str(cli_bin), "--version"], env=env)
        if not version_out.strip():
            raise SystemExit("error: corral --version returned empty output")
        _run([str(cli_bin), "describe"], env=env, check_json=True)
        _run([str(cli_bin), "doctor"], env=env)
        _run([str(cli_bin), "list", "--json", "--limit", "1"], env=env, check_json=True)
        if args.with_remote:
            _run([str(cli_bin), "remote", "status", "--json"], env=env, check_json=True)
        render_out = _run([str(tui_bin), "--demo", "--render-test", "80x24"], env=env)
        if not render_out.strip():
            raise SystemExit("error: corral-tui-rs --demo --render-test 80x24 returned empty output")

    print("ok clean install")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
