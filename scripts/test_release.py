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


if __name__ == "__main__":
    unittest.main()
