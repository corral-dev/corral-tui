#!/usr/bin/env python3
"""Standalone unit tests for three-way coupled Corral CLI/Mac/iPhone release planning."""

from __future__ import annotations

import importlib.util
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

SOURCE = Path(__file__).resolve().parent / "release.py"
SPEC = importlib.util.spec_from_file_location("corral_release", SOURCE)
release = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(release)


def _git(repo: Path, *args: str) -> str:
    return subprocess.check_output(["git", "-C", str(repo), *args], text=True).strip()


def _init_repo(repo: Path) -> None:
    repo.mkdir(parents=True, exist_ok=True)
    _git(repo, "init", "-b", "main")
    _git(repo, "config", "user.name", "Fixture")
    _git(repo, "config", "user.email", "fixture@example.com")


def _make_fixtures(root: Path, *, cli_ver: str, mac_ver: str, ios_ver: str,
                   cli_changelog: str = "", apple_changelog: str = "") -> tuple[Path, Path]:
    cli_repo = root / "cli"
    apple_repo = root / "apple"
    _init_repo(cli_repo)
    _init_repo(apple_repo)

    (cli_repo / "corral-rs").mkdir(parents=True)
    (cli_repo / "corral-rs/Cargo.toml").write_text(
        f'[workspace.package]\nversion = "{cli_ver}"\n', encoding="utf-8"
    )
    (cli_repo / "CHANGELOG.md").write_text(
        f"# Changelog\n\n{cli_changelog}## {cli_ver}\n\n### English\n\n- Base.\n\n### 简体中文\n\n- 基础。\n",
        encoding="utf-8",
    )
    _git(cli_repo, "add", ".")
    _git(cli_repo, "commit", "-m", f"release: v{cli_ver}")

    (apple_repo / "project.yml").write_text(
        "settings:\n"
        "  base:\n"
        f'    MARKETING_VERSION: "{ios_ver}"\n'
        '    CURRENT_PROJECT_VERSION: "284"\n'
        "targets:\n"
        "  CorralMac:\n"
        "    settings:\n"
        "      base:\n"
        f'        MARKETING_VERSION: "{mac_ver}"\n'
        '        CURRENT_PROJECT_VERSION: "238"\n',
        encoding="utf-8",
    )
    (apple_repo / "CHANGELOG.md").write_text(
        f"# Changelog\n\n{apple_changelog}## Mac {mac_ver} (238) / iPhone {ios_ver} (284)\n\n"
        "### English\n\n- Base.\n\n### 简体中文\n\n- 基础。\n",
        encoding="utf-8",
    )
    _git(apple_repo, "add", ".")
    _git(apple_repo, "commit", "-m", f"release: Mac {mac_ver} / iPhone {ios_ver}")
    return cli_repo, apple_repo


class CoupledReleaseTests(unittest.TestCase):
    def test_sync_next_version_converges_legacy_1_0_lines_at_1_1_0(self) -> None:
        self.assertEqual(
            release.sync_next_version("1.0.34", "1.0.34", "patch", "patch", ios_current="1.0.247", ios_step="patch"),
            "1.1.0",
        )
        self.assertEqual(
            release.sync_next_version("1.1.0", "1.1.0", "patch", "patch", ios_current="1.1.0", ios_step="patch"),
            "1.1.1",
        )
        self.assertEqual(
            release.sync_next_version("1.1.0", "1.1.0", "patch", "minor", ios_current="1.1.0", ios_step="patch"),
            "1.2.0",
        )
        self.assertEqual(
            release.sync_next_version(
                "1.0.34", "1.0.34", "patch", "patch", explicit_step="major", ios_current="1.0.247", ios_step="patch"
            ),
            "2.0.0",
        )

    def test_sync_release_notes_contains_no_ascii_semicolon(self) -> None:
        notes = release.sync_release_notes("1.1.0", "1.0.34", "Corral CLI")
        self.assertNotIn(";", notes)
        self.assertIn("### English", notes)
        self.assertIn("### 简体中文", notes)

    def test_plan_couples_all_three_and_auto_syncs_partner_notes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            ready = "## Unreleased\n\n### English\n\n- Fix bug.\n\n### 简体中文\n\n- 修复问题。\n\n"
            cli_repo, apple_repo = _make_fixtures(
                root, cli_ver="1.1.0", mac_ver="1.1.0", ios_ver="1.1.0", cli_changelog=ready
            )
            (cli_repo / "corral-rs/main.rs").write_text("fn main() {}\n", encoding="utf-8")
            _git(cli_repo, "add", "corral-rs/main.rs")
            _git(cli_repo, "commit", "-m", "fix(cli): update")

            with patch.object(release, "CLI", cli_repo), \
                    patch.object(release, "APPLE", apple_repo), \
                    patch.object(release, "RELEASES", root / "releases"), \
                    patch.object(release, "published", return_value=None):
                report = release.plan()

            self.assertEqual(report["recommended"], ["cli", "mac", "ios"])
            for comp in ("cli", "mac", "ios"):
                self.assertEqual(report["components"][comp]["next"], "1.1.1")
            self.assertEqual(report["components"]["mac"]["notes"], "auto_sync")
            self.assertEqual(report["components"]["ios"]["notes"], "auto_sync")

    def test_plan_converges_1_0_34_and_1_0_247_to_1_1_0(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            ready = "## Unreleased\n\n### English\n\n- Align versions.\n\n### 简体中文\n\n- 对齐三端版本。\n\n"
            cli_repo, apple_repo = _make_fixtures(
                root, cli_ver="1.0.34", mac_ver="1.0.34", ios_ver="1.0.247",
                cli_changelog=ready, apple_changelog=ready,
            )
            with patch.object(release, "CLI", cli_repo), \
                    patch.object(release, "APPLE", apple_repo), \
                    patch.object(release, "RELEASES", root / "releases"), \
                    patch.object(release, "published", return_value=None):
                report = release.plan()

            self.assertEqual(report["recommended"], ["cli", "mac", "ios"])
            for comp in ("cli", "mac", "ios"):
                self.assertEqual(report["components"][comp]["next"], "1.1.0")
                self.assertTrue(report["components"][comp]["version_mismatch"])



class ShipCommandTests(unittest.TestCase):
    def test_ship_runs_sync_start_wait_and_summary(self) -> None:
        fake_state = {"id": "20261219-001", "status": "succeeded", "workspace": "/tmp/fake"}
        with patch.object(release, "sync_deps", return_value={"updated": []}) as mock_sync,                 patch.object(release, "start", return_value={"release": "20261219-001", "status": "running", "phases": {"cli.build": "running"}}) as mock_start,                 patch.object(release, "latest_state", return_value=fake_state),                 patch.object(release, "wait", return_value={"release": "20261219-001", "status": "succeeded", "phases": {"cli.build": "succeeded 10s"}}) as mock_wait,                 patch.object(release, "summary", return_value={"release": "20261219-001", "status": "succeeded", "versions": {"cli": "1.2.0"}, "links": {"cli": "https://example.com"}}),                 patch.object(release, "emit") as mock_emit:
            code = release.main(["ship", "--sync-deps", "--timeout", "60"])

        self.assertEqual(code, 0)
        mock_sync.assert_called_once_with(commit=True, use_tag=False, no_fetch=False, dry_run=False)
        mock_start.assert_called_once()
        mock_wait.assert_called_once()
        emitted = mock_emit.call_args.args[0]
        self.assertEqual(emitted["status"], "succeeded")
        self.assertEqual(emitted["versions"], {"cli": "1.2.0"})
        self.assertEqual(emitted["sync_deps"], {"updated": []})

    def test_ship_returns_nonzero_on_lane_failure(self) -> None:
        fake_state = {"id": "20261219-002", "status": "failed", "workspace": "/tmp/fake"}
        with patch.object(release, "start", return_value={"release": "20261219-002", "status": "running", "phases": {}}),                 patch.object(release, "latest_state", return_value=fake_state),                 patch.object(release, "wait", return_value={"release": "20261219-002", "status": "failed", "failed": [{"phase": "cli.gate"}]}),                 patch.object(release, "emit") as mock_emit:
            code = release.main(["ship", "--timeout", "60"])

        self.assertEqual(code, 1)
        emitted = mock_emit.call_args.args[0]
        self.assertEqual(emitted["status"], "failed")
        self.assertEqual(emitted["failed"], [{"phase": "cli.gate"}])

    def test_ship_rehearse_forwards_rehearse_and_dry_run_sync(self) -> None:
        fake_state = {"id": "20261219-003", "status": "succeeded", "workspace": "/tmp/fake"}
        with patch.object(release, "sync_deps", return_value={"updated": []}) as mock_sync,                 patch.object(release, "start", return_value={"release": "20261219-003", "status": "running", "phases": {}}) as mock_start,                 patch.object(release, "latest_state", return_value=fake_state),                 patch.object(release, "wait", return_value={"release": "20261219-003", "status": "succeeded", "phases": {}}),                 patch.object(release, "summary", return_value={"release": "20261219-003", "status": "succeeded", "versions": {}}),                 patch.object(release, "emit"):
            code = release.main(["ship", "--rehearse", "--sync-deps", "--timeout", "60"])

        self.assertEqual(code, 0)
        mock_sync.assert_called_once_with(commit=False, use_tag=False, no_fetch=False, dry_run=True)
        self.assertTrue(mock_start.call_args.kwargs["rehearse"])

    def test_ship_timeout_exits_nonzero_while_running(self) -> None:
        fake_state = {"id": "20261219-004", "status": "running", "workspace": "/tmp/fake"}
        with patch.object(release, "start", return_value={"release": "20261219-004", "status": "running", "phases": {}}),                 patch.object(release, "latest_state", return_value=fake_state),                 patch.object(release, "emit") as mock_emit:
            code = release.main(["ship", "--timeout", "0"])

        self.assertEqual(code, 1)
        self.assertEqual(mock_emit.call_args.args[0]["status"], "running")

if __name__ == "__main__":
    unittest.main()
