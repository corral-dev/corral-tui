#!/usr/bin/env python3
"""Standalone unit tests for three-way coupled Corral CLI/Mac/iPhone release planning."""

from __future__ import annotations

import importlib.util
import json
import plistlib
import subprocess
import tempfile
import types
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



class SyncDepsTests(unittest.TestCase):
    OLD_KIT = "186d48452368b4de90f18e091ebeede2977af967"
    NEW_KIT = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    OLD_CTL = "66a613a98140b7ecd56770145d1b3322b919dd71"
    NEW_CTL = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"

    def _make_workspace(self, root: Path) -> tuple[Path, Path]:
        cli_repo = root / "cli"
        cargo_dir = cli_repo / "corral-rs"
        cargo_dir.mkdir(parents=True)
        cargo_toml = cargo_dir / "Cargo.toml"
        cargo_toml.write_text(
            "[workspace.dependencies]\n"
            f'seshctl-core = {{ git = "https://github.com/x0c/seshctl", rev = "{self.OLD_CTL}" }}\n'
            f'seshkit-core = {{ git = "https://github.com/x0c/seshkit", rev = "{self.OLD_KIT}" }}\n',
            encoding="utf-8",
        )
        return cli_repo, cargo_toml

    def _upstream(self, root: Path) -> dict[str, tuple[str, Path]]:
        return {
            "seshkit-core": ("x0c/seshkit", root / "SeshKit"),
            "seshctl-core": ("x0c/seshctl", root / "SeshCtl"),
        }

    def test_sync_deps_uses_source_qualified_previous_rev_and_skips_unchanged(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cli_repo, cargo_toml = self._make_workspace(root)
            completed = subprocess.CompletedProcess([], 0, stdout="", stderr="")

            def resolve(slug: str, local_dir: Path, *, use_tag: bool, no_fetch: bool) -> tuple[str, str]:
                return (self.NEW_KIT, "main") if slug == "x0c/seshkit" else (self.OLD_CTL, "main")

            with patch.object(release, "CLI", cli_repo), \
                    patch.object(release, "UPSTREAM_REPOS", self._upstream(root)), \
                    patch.object(release, "_resolve_upstream_rev", side_effect=resolve), \
                    patch.object(release.subprocess, "run", return_value=completed) as mock_run:
                result = release.sync_deps()

            self.assertEqual(list(result["changes"]), ["seshkit-core"])
            self.assertEqual(list(result["unchanged"]), ["seshctl-core"])
            args = mock_run.call_args.args[0]
            self.assertEqual(args, [
                "cargo", "update", "--manifest-path", str(cargo_toml),
                "-p", f"git+https://github.com/x0c/seshkit?rev={self.OLD_KIT}#seshkit-core",
            ])
            self.assertEqual(mock_run.call_args.kwargs["cwd"], cli_repo)
            text = cargo_toml.read_text(encoding="utf-8")
            self.assertIn(f'rev = "{self.NEW_KIT}"', text)
            self.assertIn(f'seshctl-core = {{ git = "https://github.com/x0c/seshctl", rev = "{self.OLD_CTL}" }}', text)

    def test_sync_deps_qualifies_each_changed_dep_with_its_previous_rev(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cli_repo, cargo_toml = self._make_workspace(root)
            completed = subprocess.CompletedProcess([], 0, stdout="", stderr="")

            def resolve(slug: str, local_dir: Path, *, use_tag: bool, no_fetch: bool) -> tuple[str, str]:
                return (self.NEW_KIT, "main") if slug == "x0c/seshkit" else (self.NEW_CTL, "main")

            with patch.object(release, "CLI", cli_repo), \
                    patch.object(release, "UPSTREAM_REPOS", self._upstream(root)), \
                    patch.object(release, "_resolve_upstream_rev", side_effect=resolve), \
                    patch.object(release.subprocess, "run", return_value=completed) as mock_run:
                result = release.sync_deps()

            self.assertEqual(list(result["changes"]), ["seshkit-core", "seshctl-core"])
            self.assertEqual(mock_run.call_args.args[0], [
                "cargo", "update", "--manifest-path", str(cargo_toml),
                "-p", f"git+https://github.com/x0c/seshkit?rev={self.OLD_KIT}#seshkit-core",
                "-p", f"git+https://github.com/x0c/seshctl?rev={self.OLD_CTL}#seshctl-core",
            ])

    def test_sync_deps_rolls_back_manifest_and_lock_on_cargo_failure(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cli_repo, cargo_toml = self._make_workspace(root)
            original_toml = cargo_toml.read_text(encoding="utf-8")
            lockfile = cargo_toml.with_name("Cargo.lock")
            original_lock = '[[package]]\nname = "seshkit-core"\nversion = "0.4.0"\n'
            lockfile.write_text(original_lock, encoding="utf-8")

            def resolve(slug: str, local_dir: Path, *, use_tag: bool, no_fetch: bool) -> tuple[str, str]:
                return (self.NEW_KIT, "main") if slug == "x0c/seshkit" else (self.OLD_CTL, "main")

            def fail_cargo(*args, **kwargs):
                lockfile.write_text("partially rewritten\n", encoding="utf-8")
                return subprocess.CompletedProcess(args[0], 1, stdout="", stderr="error: ambiguous package")

            with patch.object(release, "CLI", cli_repo), \
                    patch.object(release, "UPSTREAM_REPOS", self._upstream(root)), \
                    patch.object(release, "_resolve_upstream_rev", side_effect=resolve), \
                    patch.object(release.subprocess, "run", side_effect=fail_cargo) as mock_run, \
                    patch.object(release, "git") as mock_git:
                with self.assertRaises(release.Failure) as raised:
                    release.sync_deps()

            self.assertIn("cargo update failed", str(raised.exception))
            self.assertEqual(cargo_toml.read_text(encoding="utf-8"), original_toml)
            self.assertEqual(lockfile.read_text(encoding="utf-8"), original_lock)
            self.assertEqual(mock_run.call_count, 1)
            mock_git.assert_not_called()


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


    def test_homebrew_formula_verifies_corral_host_app_bundle(self) -> None:
        import importlib.util
        spec = importlib.util.spec_from_file_location(
            "homebrew_formula",
            Path(__file__).resolve().parent / "homebrew_formula.py",
        )
        assert spec and spec.loader
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        formula = mod.build_formula(
            version="1.1.6",
            repo="corral-dev/corral-tui",
            slots={
                "macos_arm": ("corral-1.1.6-aarch64-apple-darwin.tar.gz", "a" * 64, True),
                "macos_intel": ("corral-1.1.6-x86_64-apple-darwin.tar.gz", "b" * 64, True),
                "linux_arm": ("corral-1.1.6-aarch64-unknown-linux-gnu.tar.gz", "c" * 64, True),
                "linux_intel": ("corral-1.1.6-x86_64-unknown-linux-gnu.tar.gz", "d" * 64, True),
            },
        )
        self.assertIn('libexec.install "CorralHost.app"', formula)
        self.assertIn('bin.install_symlink libexec/"CorralHost.app/Contents/MacOS/corral" => "corral"', formula)
        self.assertIn('com.caozc.corral.host', formula)
        self.assertIn('"--verify", "--deep", "--strict"', formula)


class ReissueStartTests(unittest.TestCase):
    OLD_ID = "20261227-200308"

    def _fixture(self, root: Path, *, cli_notes: str | None = None, apple_notes: str | None = None,
                 source_mac_build: int = 246, source_ios_build: int = 292,
                 old_mac_build: int = 246, old_ios_build: int = 293) -> tuple[Path, Path, Path, str, dict]:
        cli_repo, apple_repo = root / "cli", root / "apple"
        _init_repo(cli_repo)
        _init_repo(apple_repo)
        (cli_repo / "corral-rs").mkdir(parents=True)
        (cli_repo / "corral-rs/Cargo.toml").write_text(
            '[workspace.package]\nversion = "1.2.0"\n', encoding="utf-8"
        )
        cli_body = cli_notes if cli_notes is not None else (
            "### English\n\n- Linked sessions and smart lists.\n\n"
            "### 简体中文\n\n- 会话链接与智能列表。\n"
        )
        (cli_repo / "CHANGELOG.md").write_text(
            "# Changelog\n\n## 1.2.0\n\n" + cli_body + "\n## 1.1.5\n\n"
            "### English\n\n- Old CLI notes from 1.1.5.\n",
            encoding="utf-8",
        )
        _git(cli_repo, "add", ".")
        _git(cli_repo, "commit", "-q", "-m", "release: v1.2.0")

        (apple_repo / "project.yml").write_text(
            "settings:\n"
            "  base:\n"
            '    MARKETING_VERSION: "1.2.0"\n'
            f'    CURRENT_PROJECT_VERSION: "{source_ios_build}"\n'
            "targets:\n"
            "  CorralMac:\n"
            "    settings:\n"
            "      base:\n"
            '        MARKETING_VERSION: "1.2.0"\n'
            f'        CURRENT_PROJECT_VERSION: "{source_mac_build}"\n',
            encoding="utf-8",
        )
        apple_body = apple_notes if apple_notes is not None else (
            "### English\n\n- Shared links on Mac and iPhone.\n\n"
            "### 简体中文\n\n- Mac 与 iPhone 共享链接。\n"
        )
        (apple_repo / "CHANGELOG.md").write_text(
            "# Changelog\n\n"
            f"## Mac 1.2.0 ({source_mac_build}) / iPhone 1.2.0 ({source_ios_build})\n\n"
            + apple_body + "\n## Mac 1.1.5 (245) / iPhone 1.1.5 (291)\n\n"
            "### English\n\n- Old Apple notes from 1.1.5.\n",
            encoding="utf-8",
        )
        (apple_repo / "Shared").mkdir()
        (apple_repo / "Shared/Fix.swift").write_text("let release = 1\n", encoding="utf-8")
        _git(apple_repo, "add", ".")
        _git(apple_repo, "commit", "-q", "-m", "release: Mac 1.2.0 / iPhone 1.2.0")

        releases = root / "releases"
        old_workspace = releases / self.OLD_ID
        (old_workspace / "logs").mkdir(parents=True)
        (old_workspace / "mac").mkdir()
        (old_workspace / "logs/ios.deliver.log").write_text("old delivery receipt\n", encoding="utf-8")
        (old_workspace / "mac/receipt.json").write_text('{"phase": "failed"}\n', encoding="utf-8")
        state = {
            "id": self.OLD_ID, "mode": "release", "workspace": str(old_workspace), "created": 1.0,
            "status": "failed", "components": ["cli", "mac", "ios"],
            "versions": {
                "cli": {"from": "1.1.5", "to": "1.2.0"},
                "mac": {"from": "1.1.5", "to": "1.2.0", "build": old_mac_build},
                "ios": {"from": "1.1.5", "to": "1.2.0", "build": old_ios_build},
            },
            "ios_upload_only": True,
            "commits": {"cli": _git(cli_repo, "rev-parse", "HEAD"),
                        "apple": _git(apple_repo, "rev-parse", "HEAD")},
            "phases": {
                "cli.env": {"lane": "cli", "status": "succeeded"},
                "cli.tag": {"lane": "cli", "status": "pending"},
                "ios.build": {"lane": "ios", "status": "succeeded"},
                "ios.deliver": {"lane": "ios", "status": "succeeded"},
                "ios.push": {"lane": "ios", "status": "skipped"},
                "mac.export": {"lane": "mac", "status": "succeeded"},
                "mac.prepare": {"lane": "mac", "status": "failed"},
                "mac.publish": {"lane": "mac", "status": "pending"},
            },
            "results": {"ios": {"page_url": "https://example.test/old"}},
        }
        (old_workspace / "state.json").write_text(json.dumps(state, indent=1), encoding="utf-8")
        return cli_repo, apple_repo, releases, self.OLD_ID, state

    def _patch(self, cli_repo: Path, apple_repo: Path, releases: Path):
        return (
            patch.object(release, "CLI", cli_repo),
            patch.object(release, "APPLE", apple_repo),
            patch.object(release, "RELEASES", releases),
        )

    @staticmethod
    def _snapshot(root: Path) -> dict[str, bytes]:
        return {str(path.relative_to(root)): path.read_bytes()
                for path in sorted(root.rglob("*")) if path.is_file()}

    def test_reissue_starts_fresh_workspace_at_same_target_with_higher_builds(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cli_repo, apple_repo, releases, old_id, old_state = self._fixture(root)
            old_workspace = releases / old_id
            old_snapshot = self._snapshot(old_workspace)
            cli_head = _git(cli_repo, "rev-parse", "HEAD")
            old_apple_head = _git(apple_repo, "rev-parse", "HEAD")

            p1, p2, p3 = self._patch(cli_repo, apple_repo, releases)
            with p1, p2, p3, \
                    patch.object(release, "preflight") as preflight, \
                    patch.object(release, "spawn_drivers") as spawn, \
                    patch.object(release, "_ensure_public_tag_absent") as tags:
                view = release.start(types.SimpleNamespace(
                    reissue_from=old_id, ios_upload_only=False), rehearse=False)

            new_ids = [p.name for p in releases.iterdir() if p.is_dir() and p.name != old_id]
            self.assertEqual(len(new_ids), 1)
            new_workspace = releases / new_ids[0]
            self.assertEqual(view["release"], new_ids[0])
            state = release.read_state(new_workspace)
            self.assertEqual(state["mode"], "release")
            self.assertEqual(state["status"], "running")
            self.assertEqual(state["components"], ["cli", "mac", "ios"])
            self.assertEqual(state["versions"]["cli"]["to"], "1.2.0")
            self.assertEqual(state["versions"]["mac"], {"from": "1.2.0", "to": "1.2.0", "build": 247})
            self.assertEqual(state["versions"]["ios"], {"from": "1.2.0", "to": "1.2.0", "build": 294})
            self.assertEqual(state["results"], {})
            self.assertEqual(state["phases"]["ios.push"]["status"], "skipped")
            for name, phase in state["phases"].items():
                if name != "ios.push":
                    self.assertEqual(phase["status"], "pending", name)

            self.assertEqual((new_workspace / "cli-notes.md").read_text(encoding="utf-8"),
                             "### English\n\n- Linked sessions and smart lists.\n\n"
                             "### 简体中文\n\n- 会话链接与智能列表。\n")
            self.assertEqual((new_workspace / "apple-notes.md").read_text(encoding="utf-8"),
                             "### English\n\n- Shared links on Mac and iPhone.\n\n"
                             "### 简体中文\n\n- Mac 与 iPhone 共享链接。\n")
            self.assertNotIn("Old CLI notes", (new_workspace / "cli-notes.md").read_text(encoding="utf-8"))
            self.assertNotIn("Old Apple notes", (new_workspace / "apple-notes.md").read_text(encoding="utf-8"))

            new_apple_head = _git(apple_repo, "rev-parse", "HEAD")
            self.assertNotEqual(new_apple_head, old_apple_head)
            self.assertEqual(state["commits"]["apple"], new_apple_head)
            self.assertEqual(state["commits"]["cli"], cli_head)
            self.assertEqual(_git(cli_repo, "rev-parse", "HEAD"), cli_head)
            self.assertEqual(_git(new_workspace / "cli", "rev-parse", "HEAD"), cli_head)
            self.assertEqual(_git(new_workspace / "apple", "rev-parse", "HEAD"), new_apple_head)
            changed = {line for line in _git(
                apple_repo, "show", "--pretty=format:", "--name-only", new_apple_head).splitlines() if line}
            self.assertEqual(changed, {"project.yml", "CHANGELOG.md"})
            self.assertEqual(release.apple_versions((apple_repo / "project.yml").read_text(encoding="utf-8")),
                             {"mac": ("1.2.0", 247), "ios": ("1.2.0", 294)})
            source_log = (apple_repo / "CHANGELOG.md").read_text(encoding="utf-8")
            self.assertIn("## Mac 1.2.0 (247) / iPhone 1.2.0 (294)", source_log)
            self.assertNotIn("## Mac 1.2.0 (246) / iPhone 1.2.0 (292)", source_log)
            self.assertIn("## Mac 1.1.5 (245) / iPhone 1.1.5 (291)", source_log)
            self.assertEqual(release.apple_versions(
                (new_workspace / "apple/project.yml").read_text(encoding="utf-8")),
                {"mac": ("1.2.0", 247), "ios": ("1.2.0", 294)})
            self.assertEqual((cli_repo / "CHANGELOG.md").read_text(encoding="utf-8"),
                             "# Changelog\n\n## 1.2.0\n\n### English\n\n- Linked sessions and smart lists.\n\n"
                             "### 简体中文\n\n- 会话链接与智能列表。\n\n## 1.1.5\n\n"
                             "### English\n\n- Old CLI notes from 1.1.5.\n")
            self.assertEqual(self._snapshot(old_workspace), old_snapshot)
            self.assertEqual(release.read_state(old_workspace), old_state)
            preflight.assert_called_once_with(["cli", "mac", "ios"], rehearse=False)
            self.assertEqual([call.args for call in tags.call_args_list],
                             [(release.CLI_REPO, "v1.2.0"), (release.MAC_PUBLIC_REPO, "mac-v1.2.0")])
            spawn.assert_called_once()
            self.assertEqual(spawn.call_args.args[0], new_workspace)

    def test_reissue_uses_max_of_source_and_old_builds(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cli_repo, apple_repo, releases, old_id, _ = self._fixture(
                root, source_mac_build=250, source_ios_build=292,
                old_mac_build=246, old_ios_build=293)
            p1, p2, p3 = self._patch(cli_repo, apple_repo, releases)
            with p1, p2, p3, patch.object(release, "preflight"), \
                    patch.object(release, "spawn_drivers"), \
                    patch.object(release, "_ensure_public_tag_absent"):
                release.start(types.SimpleNamespace(reissue_from=old_id, ios_upload_only=False), rehearse=False)
            new_workspace = next(p for p in releases.iterdir() if p.is_dir() and p.name != old_id)
            state = release.read_state(new_workspace)
            self.assertEqual(state["versions"]["mac"]["build"], 251)
            self.assertEqual(state["versions"]["ios"]["build"], 294)

    def test_reissue_rejects_unsafe_old_state_without_mutation(self) -> None:
        scenarios = [
            ("not failed", lambda w, s: s.update(status="running"), False),
            ("rehearsal", lambda w, s: s.update(mode="rehearsal"), False),
            ("alive driver", lambda w, s: None, True),
            ("cli tag done", lambda w, s: s["phases"]["cli.tag"].update(status="succeeded"), False),
            ("mac publish done", lambda w, s: s["phases"]["mac.publish"].update(status="succeeded"), False),
            ("ios deliver pending", lambda w, s: s["phases"]["ios.deliver"].update(status="failed"), False),
            ("different targets", lambda w, s: s["versions"]["ios"].update(to="1.2.1"), False),
            ("missing build", lambda w, s: s["versions"]["mac"].pop("build"), False),
        ]
        for label, mutate, alive in scenarios:
            with self.subTest(label=label), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                cli_repo, apple_repo, releases, old_id, state = self._fixture(root)
                mutate(releases / old_id, state)
                state_path = releases / old_id / "state.json"
                state_path.write_text(json.dumps(state, indent=1), encoding="utf-8")
                before = state_path.read_bytes()
                apple_head = _git(apple_repo, "rev-parse", "HEAD")
                p1, p2, p3 = self._patch(cli_repo, apple_repo, releases)
                with p1, p2, p3, patch.object(release, "driver_alive", return_value=alive), \
                        patch.object(release, "preflight") as preflight, \
                        patch.object(release, "spawn_drivers"), \
                        patch.object(release, "_ensure_public_tag_absent") as tags:
                    with self.assertRaises(release.Failure):
                        release.start(types.SimpleNamespace(reissue_from=old_id, ios_upload_only=False), rehearse=False)
                self.assertEqual(_git(apple_repo, "rev-parse", "HEAD"), apple_head)
                self.assertEqual(state_path.read_bytes(), before)
                self.assertEqual(sorted(p.name for p in releases.iterdir()), [old_id])
                preflight.assert_not_called()
                tags.assert_not_called()

    def test_reissue_rejects_dirty_source_and_version_or_heading_mismatch(self) -> None:
        for label, mutate in (
            ("dirty CLI", lambda cli, apple: (cli / "untracked.txt").write_text("dirty\n", encoding="utf-8")),
            ("dirty Apple", lambda cli, apple: (apple / "Shared/Fix.swift").write_text("changed\n", encoding="utf-8")),
            ("CLI version", lambda cli, apple: self._commit_replace(
                cli, "corral-rs/Cargo.toml", 'version = "1.2.0"', 'version = "1.2.1"')),
            ("Apple version", lambda cli, apple: self._commit_replace(
                apple, "project.yml", 'MARKETING_VERSION: "1.2.0"', 'MARKETING_VERSION: "1.2.1"')),
            ("Apple heading", lambda cli, apple: self._commit_replace(
                apple, "CHANGELOG.md", "Mac 1.2.0 (246) / iPhone 1.2.0 (292)",
                "Mac 1.2.0 (999) / iPhone 1.2.0 (292)")),
        ):
            with self.subTest(label=label), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                cli_repo, apple_repo, releases, old_id, _ = self._fixture(root)
                mutate(cli_repo, apple_repo)
                apple_head = _git(apple_repo, "rev-parse", "HEAD")
                p1, p2, p3 = self._patch(cli_repo, apple_repo, releases)
                with p1, p2, p3, patch.object(release, "preflight") as preflight, \
                        patch.object(release, "spawn_drivers"), \
                        patch.object(release, "_ensure_public_tag_absent") as tags:
                    with self.assertRaises(release.Failure):
                        release.start(types.SimpleNamespace(reissue_from=old_id, ios_upload_only=False), rehearse=False)
                self.assertEqual(_git(apple_repo, "rev-parse", "HEAD"), apple_head)
                self.assertEqual(sorted(p.name for p in releases.iterdir()), [old_id])
                preflight.assert_not_called()
                tags.assert_not_called()

    @staticmethod
    def _commit_replace(repo: Path, rel: str, old: str, new: str) -> None:
        path = repo / rel
        path.write_text(path.read_text(encoding="utf-8").replace(old, new), encoding="utf-8")
        _git(repo, "add", rel)
        _git(repo, "commit", "-q", "-m", "fixture mismatch")

    def test_reissue_rejects_ideas_in_either_changelog_notes(self) -> None:
        for label in ("cli", "apple"):
            with self.subTest(label=label), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                ideas = "### English\n\n- Read the Ideas journal.\n\n### 简体中文\n\n- 阅读 Ideas 日志。\n"
                kwargs = {"cli_notes": ideas} if label == "cli" else {"apple_notes": ideas}
                cli_repo, apple_repo, releases, old_id, _ = self._fixture(root, **kwargs)
                apple_head = _git(apple_repo, "rev-parse", "HEAD")
                p1, p2, p3 = self._patch(cli_repo, apple_repo, releases)
                with p1, p2, p3, patch.object(release, "preflight") as preflight, \
                        patch.object(release, "spawn_drivers"), \
                        patch.object(release, "_ensure_public_tag_absent") as tags:
                    with self.assertRaises(release.Failure) as raised:
                        release.start(types.SimpleNamespace(reissue_from=old_id, ios_upload_only=False), rehearse=False)
                self.assertIn("Ideas", str(raised.exception))
                self.assertEqual(_git(apple_repo, "rev-parse", "HEAD"), apple_head)
                self.assertEqual(sorted(p.name for p in releases.iterdir()), [old_id])
                preflight.assert_not_called()
                tags.assert_not_called()

    def test_reissue_aborts_before_bump_when_public_tag_check_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cli_repo, apple_repo, releases, old_id, _ = self._fixture(root)
            apple_head = _git(apple_repo, "rev-parse", "HEAD")
            project_before = (apple_repo / "project.yml").read_bytes()
            p1, p2, p3 = self._patch(cli_repo, apple_repo, releases)
            with p1, p2, p3, patch.object(release, "preflight"), \
                    patch.object(release, "spawn_drivers") as spawn, \
                    patch.object(release, "_ensure_public_tag_absent",
                                 side_effect=release.Failure("public tag v1.2.0 already exists")) as tags:
                with self.assertRaises(release.Failure):
                    release.start(types.SimpleNamespace(reissue_from=old_id, ios_upload_only=False), rehearse=False)
            self.assertEqual([c.args for c in tags.call_args_list],
                             [(release.CLI_REPO, "v1.2.0")])
            self.assertEqual(_git(apple_repo, "rev-parse", "HEAD"), apple_head)
            self.assertEqual((apple_repo / "project.yml").read_bytes(), project_before)
            self.assertEqual(sorted(p.name for p in releases.iterdir()), [old_id])
            spawn.assert_not_called()

    def test_public_tag_check_requires_successful_ls_remote_and_absence(self) -> None:
        ok = subprocess.CompletedProcess([], 0, stdout="", stderr="")
        with patch.object(release.subprocess, "run", return_value=ok) as run:
            release._ensure_public_tag_absent("corral-dev/corral-tui", "v1.2.0")
        argv = run.call_args.args[0]
        self.assertEqual(argv[:3], ["git", "ls-remote", "--tags"])
        self.assertIn("https://github.com/corral-dev/corral-tui.git", argv)
        self.assertIn("refs/tags/v1.2.0", argv)
        existing = subprocess.CompletedProcess([], 0, stdout="abc\trefs/tags/v1.2.0\n", stderr="")
        with patch.object(release.subprocess, "run", return_value=existing):
            with self.assertRaises(release.Failure) as raised:
                release._ensure_public_tag_absent("corral-dev/corral-tui", "v1.2.0")
        self.assertIn("already exists", str(raised.exception))
        failed = subprocess.CompletedProcess([], 128, stdout="", stderr="network down")
        with patch.object(release.subprocess, "run", return_value=failed):
            with self.assertRaises(release.Failure) as raised:
                release._ensure_public_tag_absent("corral-dev/corral-tui", "v1.2.0")
        self.assertIn("cannot verify", str(raised.exception))

    def test_normal_start_still_requires_unreleased_notes(self) -> None:
        report = {
            "blockers": [], "recommended": ["cli"],
            "components": {c: {"current": "1.2.0", "next": "1.2.1", "product_files": 1,
                               "notes": "missing", "commits": []} for c in ("cli", "mac", "ios")},
        }
        with patch.object(release, "plan", return_value=report), \
                patch.object(release, "preflight") as preflight:
            with self.assertRaises(release.Failure) as raised:
                release.start(types.SimpleNamespace(
                    reissue_from=None, components=None, bump=None, ios_upload_only=False), rehearse=False)
        self.assertIn("write bilingual ## Unreleased notes", str(raised.exception))
        preflight.assert_not_called()

    def test_reissue_flag_is_start_only(self) -> None:
        args = release.parser().parse_args(["start", "--reissue-from", self.OLD_ID])
        self.assertEqual(args.reissue_from, self.OLD_ID)
        with self.assertRaises(SystemExit):
            release.parser().parse_args(["rehearse", "--reissue-from", self.OLD_ID])
        with self.assertRaises(SystemExit):
            release.parser().parse_args(["resume", "--new-ios-build"])


class ReleaseGuardTests(unittest.TestCase):
    def _ios_ctx(self, root: Path, version: str = "1.2.0", build: int = 294,
                 plist_build: int | None = None):
        workspace = root / "workspace"
        workspace.mkdir()
        (workspace / "apple-notes.md").write_text("notes\n", encoding="utf-8")
        app = root / "Corral.app"
        app.mkdir()
        (app / "Info.plist").write_bytes(plistlib.dumps({
            "CFBundleShortVersionString": version,
            "CFBundleVersion": str(build if plist_build is None else plist_build),
        }))
        state = {"versions": {"ios": {"to": version, "build": build}}, "ios_upload_only": True}

        def log(name: str) -> Path:
            logs = workspace / "logs"
            logs.mkdir(parents=True, exist_ok=True)
            return logs / f"{name}.log"

        ctx = types.SimpleNamespace(workspace=workspace, state=state, config={},
                                    version=lambda component: state["versions"][component]["to"],
                                    log=log)
        return ctx, app

    def test_ios_deliver_reads_root_info_plist_and_rejects_stale_build(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            ctx, app = self._ios_ctx(root, plist_build=293)
            with patch.object(release, "ios_app", return_value=app), \
                    patch.object(release.subprocess, "run") as mock_run:
                with self.assertRaises(release.Failure) as raised:
                    release.phase_ios_deliver(ctx)
            self.assertIn("stale build", str(raised.exception))
            mock_run.assert_not_called()

    def test_ios_deliver_rejects_stale_ideas_artifacts_for_120(self) -> None:
        for artifact in ("IdeasJournal/journal.html", "journal.html"):
            with self.subTest(artifact=artifact), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                ctx, app = self._ios_ctx(root)
                target = app / artifact
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_text("stale\n", encoding="utf-8")
                with patch.object(release, "ios_app", return_value=app), \
                        patch.object(release.subprocess, "run") as mock_run:
                    with self.assertRaises(release.Failure) as raised:
                        release.phase_ios_deliver(ctx)
                self.assertIn("Ideas", str(raised.exception))
                mock_run.assert_not_called()

    def test_ios_deliver_accepts_matched_root_plist(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            ctx, app = self._ios_ctx(root)
            response = subprocess.CompletedProcess([], 0, stdout=json.dumps({
                "ok": True, "data": {
                    "release_id": 1, "job_id": "job", "page_url": "https://example.test/app",
                    "installation": "verified_mdm", "upload_error": None,
                },
            }) + "\n", stderr="")
            with patch.object(release, "ios_app", return_value=app), \
                    patch.object(release.subprocess, "run", return_value=response) as mock_run, \
                    patch.object(release, "note"):
                summary = release.phase_ios_deliver(ctx)
            self.assertIn("uploaded", summary)
            self.assertEqual(mock_run.call_args.args[0][0], "ios-deliver")

    def test_mac_export_and_install_reject_stale_ideas_for_120(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            workspace = root / "workspace"
            workspace.mkdir()
            (workspace / "export-receipt.json").write_text(
                json.dumps({"file_count": 1, "transforms": []}), encoding="utf-8")

            def fake_export(argv, log, **kwargs):
                target = workspace / "public-tree/Shared/Resources/IdeasJournal/journal.html"
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_text("stale\n", encoding="utf-8")
                return 0

            def log(name: str) -> Path:
                path = workspace / "logs" / f"{name}.log"
                path.parent.mkdir(parents=True, exist_ok=True)
                return path

            ctx = types.SimpleNamespace(
                workspace=workspace, apple=root / "apple", config={},
                state={"versions": {"mac": {"to": "1.2.0"}}},
                log=log, workflow=lambda *args, **kwargs: (_ for _ in ()).throw(AssertionError("workflow called")),
            )
            with patch.object(release, "run_logged", side_effect=fake_export):
                with self.assertRaises(release.Failure) as raised:
                    release.phase_mac_export(ctx)
            self.assertIn("Ideas", str(raised.exception))
            with self.assertRaises(release.Failure) as raised:
                release.phase_mac_install(ctx)
            self.assertIn("Ideas", str(raised.exception))

    def test_ios_build_overlay_restores_preexisting_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home"
            overlay = home / ".config/corral/release/apple-pro"
            overlay.mkdir(parents=True)
            (overlay / "project.pro.yml").write_text("overlay project\n", encoding="utf-8")
            (overlay / "Shared").mkdir()
            (overlay / "Shared/Foreign.swift").write_text("overlay foreign\n", encoding="utf-8")
            apple = root / "apple"
            (apple / "Shared").mkdir(parents=True)
            (apple / "Shared/Foreign.swift").write_text("foreign original\n", encoding="utf-8")
            seen: dict = {}

            def workflow(phase, repo, argv, **kwargs):
                seen["foreign"] = (apple / "Shared/Foreign.swift").read_text()
                seen["project"] = (apple / "project.pro.yml").read_text()
                return root / "build.log"

            ctx = types.SimpleNamespace(
                apple=apple, workspace=root, workflow=workflow,
                warnings_gate=lambda logs, scope: "no warnings",
            )
            fake_app = root / "Corral.app"
            fake_app.mkdir()
            with patch.object(release.Path, "home", return_value=home), \
                    patch.object(release, "ios_derived_data", return_value=root / "dd"), \
                    patch.object(release, "ios_app", return_value=fake_app):
                release.phase_ios_build(ctx)
            self.assertEqual(seen["foreign"], "overlay foreign\n")
            self.assertEqual(seen["project"], "overlay project\n")
            self.assertEqual((apple / "Shared/Foreign.swift").read_text(), "foreign original\n")
            self.assertFalse((apple / "project.pro.yml").exists())


if __name__ == "__main__":
    unittest.main()
