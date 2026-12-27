"""Comprehensive unit and integration tests for the official ``smartlist`` plugin."""

from __future__ import annotations

import io
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any
from unittest import mock

# Ensure plugin src is importable without importing corral Core.
_PLUGIN_ROOT = Path(__file__).resolve().parent.parent
_PLUGIN_SRC = _PLUGIN_ROOT / "src"
if str(_PLUGIN_SRC) not in sys.path:
    sys.path.insert(0, str(_PLUGIN_SRC))

from corral_smartlist import cli, ingest, llm, state_machine  # noqa: E402
from corral_smartlist.engine import SmartlistEngine  # noqa: E402
from corral_smartlist.rpc import SmartlistRpcServer  # noqa: E402
from corral_smartlist.storage import SmartlistStore  # noqa: E402


class _FakeClock:
    def __init__(self, start: float = 1_765_000_000.0) -> None:
        self.now = float(start)

    def __call__(self) -> float:
        return self.now

    def advance(self, seconds: float) -> None:
        self.now += float(seconds)


class _ScriptedTransport:
    channel = "gateway"

    def __init__(self, handler, *, available: bool = True) -> None:
        self._handler = handler
        self._available = available
        self.calls: list[tuple[str, str]] = []

    def is_available(self) -> bool:
        return self._available

    def complete(self, prompt: str, *, track: str, timeout: int = 45) -> llm.LlmCallResult:
        self.calls.append((track, prompt))
        return self._handler(track, prompt)


def _sess(
    key: str,
    *,
    title: str,
    mtime: float,
    user_intent: str = "",
    project: str = "Corral",
    live: bool = False,
    attention: str = "none",
    initiated_by: str = "human",
    evidence: list[str] | None = None,
    title_state: str = "stable",
    superseded_by: str | None = None,
    provisional: bool = False,
) -> dict[str, Any]:
    runtime, sid = key.split(":", 1)
    rec: dict[str, Any] = {
        "key": key,
        "ref": key,
        "runtime": runtime,
        "id": sid,
        "title": title,
        "title_state": title_state,
        "user_intent": user_intent or title,
        "project": project,
        "cwd": f"/Users/dev/Codes/{project}",
        "mtime": mtime,
        "live": live,
        "attention": attention,
        "initiated_by": initiated_by,
        "origin": {"initiated_by": initiated_by, "evidence": list(evidence or [])},
        "provisional": provisional,
    }
    if superseded_by:
        rec["superseded_by"] = superseded_by
    return rec


class CandidateFilterAndProjectionTests(unittest.TestCase):
    def test_layer1_filtering_and_stale_live_isolation(self) -> None:
        now = 1_765_000_000.0
        raw = [
            _sess("claude:human1", title="Fix remote push", mtime=now - 300),
            # Human-initiated handoff must be KEPT even if evidence has wrapper marker.
            _sess(
                "codex:handoff1",
                title="Continue push fix",
                mtime=now - 200,
                evidence=["corral.handoff_wrapper.v1", "corral.agent_header"],
            ),
            # System/subagent noise must be DROPPED.
            _sess("codex:sub1", title="Subagent run", mtime=now - 100, evidence=["codex.thread_source=subagent"]),
            _sess("claude:sys1", title="System job", mtime=now - 100, initiated_by="system"),
            # Superseded & provisional must be DROPPED.
            _sess("claude:sup1", title="Old continuation", mtime=now - 100, superseded_by="claude:human1"),
            _sess("pi:prov1", title="Provisional card", mtime=now - 100, provisional=True),
            # Self-pollution marker must be DROPPED.
            _sess("claude:self1", title="[corral-smartlist:fast] classify", mtime=now - 50),
            # Insufficient title must be DROPPED.
            _sess("pi:insuf1", title="hi", mtime=now - 50, title_state="insufficient"),
            # Stale (> 36h) idle live session (attention=none) -> dropped from both.
            _sess("pi:stale_live", title="Old live tmux", mtime=now - 90 * 3600, live=True),
            # Stale (> 36h) unread session -> dropped from both.
            _sess("claude:stale_unread", title="Old unread", mtime=now - 85 * 3600, attention="unread"),
            # Stale (> 36h) waiting/working attention sessions -> pinned_active.
            _sess("claude:stale_wait", title="Old waiting", mtime=now - 80 * 3600, attention="waiting"),
            _sess("pi:stale_work", title="Old working", mtime=now - 75 * 3600, live=True, attention="working"),
            # Stale (> 36h) inactive session -> dropped from both.
            _sess("claude:stale_dead", title="Old dead", mtime=now - 100 * 3600),
        ]

        active, pinned = ingest.normalize_and_filter_sessions(raw, now=now)
        self.assertEqual([s["key"] for s in active], ["codex:handoff1", "claude:human1"])
        self.assertEqual([s["key"] for s in pinned], ["pi:stale_work", "claude:stale_wait"])

    def test_probe_source_signature_tracks_rust_cache_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sig0 = ingest.probe_source_signature(root)
            self.assertIn("sidebar-snapshot.json:missing", sig0)
            self.assertIn("session-attention.sqlite3:missing", sig0)
            self.assertIn("titles.json:missing", sig0)
            self.assertNotIn("scan-index", sig0)

            (root / "sidebar-snapshot.json").write_text('{"sessions":[]}', encoding="utf-8")
            sig1 = ingest.probe_source_signature(root)
            self.assertNotEqual(sig0, sig1)

            (root / "session-attention.sqlite3").write_bytes(b"sqlite")
            sig2 = ingest.probe_source_signature(root)
            self.assertNotEqual(sig1, sig2)

            (root / "titles.json").write_text("{}", encoding="utf-8")
            sig3 = ingest.probe_source_signature(root)
            self.assertNotEqual(sig2, sig3)

    def test_rust_list_json_fields_ingest_cleanly(self) -> None:
        now = 1_765_000_000.0
        raw = [
            {
                "runtime": "codex",
                "id": "rust1",
                "corral_id": "ABCDEFGH",
                "title": "",
                "first_user_msg": "Refactor Rust sidebar snapshot",
                "cwd": "/Users/dev/Codes/Corral",
                "mtime": now - 600,
                "file_mtime": now - 30,
                "live": True,
                "initiated_by": "human",
            },
            {
                "runtime": "codex",
                "id": "rust_superseded",
                "first_user_msg": "Old session",
                "mtime": now - 100,
                "initiated_by": "human",
                "superseded_by": "codex:rust1",
            },
            {
                "runtime": "claude",
                "id": "rust_sys",
                "first_user_msg": "Automated task",
                "mtime": now - 50,
                "initiated_by": "system",
            },
        ]
        active, pinned = ingest.normalize_and_filter_sessions(raw, now=now)
        self.assertEqual(len(active), 1)
        self.assertEqual(pinned, [])
        self.assertEqual(active[0]["key"], "codex:rust1")
        self.assertEqual(active[0]["ref"], "ABCDEFGH")
        self.assertEqual(active[0]["effective_active_at"], now - 30)
        self.assertEqual(active[0]["title"], "Refactor Rust sidebar snapshot")

    def test_placeholder_empty_session_filtered_without_user_intent(self) -> None:
        now = 1_765_000_000.0
        raw = [
            {
                "key": "antigravity:empty1",
                "runtime": "antigravity",
                "title": "Antigravity · 新会话",
                "mtime": now - 10,
                "live": False,
                "initiated_by": "unknown",
            },
            {
                "key": "antigravity:real1",
                "runtime": "antigravity",
                "title": "Antigravity · 新会话",
                "last_user": "帮我排查 smartlist 问题",
                "mtime": now - 10,
                "live": True,
                "initiated_by": "human",
            },
        ]
        active, _ = ingest.normalize_and_filter_sessions(raw, now=now)
        self.assertEqual([s["key"] for s in active], ["antigravity:real1"])

    def test_fetch_corral_sessions_requests_required_fields_and_falls_back(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            bin_path = Path(td) / "fake-corral"
            args_log = Path(td) / "args.txt"
            bin_path.write_text(
                f"""#!/usr/bin/env python3
import json, sys
from pathlib import Path
Path({str(args_log)!r}).write_text(" ".join(sys.argv[1:]), encoding="utf-8")
if "--fields" in sys.argv:
    print(json.dumps({{"ok": True, "data": {{"sessions": [{{"key": "codex:f1", "mtime": 1765000000.0}}]}}}}))
else:
    print(json.dumps({{"ok": True, "data": {{"sessions": []}}}}))
""",
                encoding="utf-8",
            )
            bin_path.chmod(0o755)
            rows = ingest.fetch_corral_sessions(corral_bin=str(bin_path))
            self.assertEqual(len(rows), 1)
            recorded = args_log.read_text(encoding="utf-8")
            self.assertIn("--fields", recorded)
            self.assertIn("mtime", recorded)


class CocoWorkspaceIsolationTests(unittest.TestCase):
    def test_explicit_coco_scope_excluded_from_active_fallback_and_pinned(self) -> None:
        now = 1_765_000_000.0
        with mock.patch.dict(os.environ, {"HOME": "/Users/dev"}, clear=True):
            new_coco = _sess("claude:coco_new", title="Coco personal chat", mtime=now - 10, live=True)
            new_coco["scope"] = "coco"
            new_coco["cwd"] = "/work/ordinary-project"
            stale_pinned = _sess(
                "pi:coco_stale",
                title="Coco stale active",
                mtime=now - 80 * 3600,
                live=True,
                attention="working",
            )
            stale_pinned["scope"] = " CoCo "
            stale_pinned["cwd"] = "/work/ordinary-project"
            real = _sess("codex:real", title="Ordinary coding task", mtime=now - 20)
            real["cwd"] = "/work/ordinary-project"

            active, pinned = ingest.normalize_and_filter_sessions(
                [new_coco, stale_pinned, real], now=now
            )
            self.assertEqual([s["key"] for s in active], ["codex:real"])
            self.assertEqual(pinned, [])

    def test_default_workspace_cwd_boundaries_and_basename_lookalikes(self) -> None:
        now = 1_765_000_000.0
        home = "/Users/dev"
        coco_root = f"{home}/.local/state/corral/coco"
        excluded = [
            _sess("claude:new_exact", title="New Coco", mtime=now - 10, live=True),
            _sess("claude:new_child", title="Coco child", mtime=now - 20, live=True),
            _sess("pi:coco_tilde", title="Tilde Coco", mtime=now - 30),
            _sess(
                "pi:stale_pinned",
                title="Stale Coco working",
                mtime=now - 80 * 3600,
                live=True,
                attention="waiting",
            ),
        ]
        excluded[0]["cwd"] = coco_root
        excluded[1]["cwd"] = f"{coco_root}/nested/project/"
        excluded[2]["cwd"] = "~/.local/state/corral/coco"
        excluded[3]["project"] = "coco"
        excluded[3]["cwd"] = f"{coco_root}/stale"

        lookalikes = {
            "claude:work_coco": "/work/coco",
            "claude:coco_tools": "/Users/dev/Codes/coco-tools",
            "claude:project_coco": "/Users/dev/Codes/coco",
            "claude:coco_tools_state": f"{home}/.local/state/corral/coco-tools",
            "claude:cocos_state": f"{home}/.local/state/corral/cocos",
            "claude:coco_suffix": f"{coco_root}2",
        }
        raw = list(excluded)
        for idx, (key, cwd) in enumerate(lookalikes.items()):
            rec = _sess(key, title=f"Ordinary {idx}", mtime=now - 100 - idx, project="coco")
            rec["cwd"] = cwd
            raw.append(rec)

        with mock.patch.dict(os.environ, {"HOME": home}, clear=True):
            active, pinned = ingest.normalize_and_filter_sessions(raw, now=now)
        self.assertEqual(set(s["key"] for s in active), set(lookalikes))
        self.assertEqual(pinned, [])

    def test_custom_state_roots_and_legacy_env_prefixes(self) -> None:
        now = 1_765_000_000.0
        cases = [
            (
                {"HOME": "/Users/dev", "CORRAL_COCO_DIR": "/custom/coco-root"},
                "/custom/coco-root/sub",
                "/custom/coco-root-other",
            ),
            (
                {"HOME": "/Users/dev", "CORRAL_STATE_DIR": "/srv/corral-state"},
                "/srv/corral-state/coco",
                "/srv/corral-state/coco-tools",
            ),
            (
                {"HOME": "/Users/dev", "XDG_STATE_HOME": "/xdg/state"},
                "/xdg/state/corral/coco/nested",
                "/xdg/state/corral/coco2",
            ),
            (
                {"HOME": "/Users/dev", "PICKUP_COCO_DIR": "/legacy-pickup/coco"},
                "/legacy-pickup/coco",
                "/legacy-pickup/coco-tools",
            ),
            (
                {"HOME": "/Users/dev", "SC_STATE_DIR": "/legacy-sc/state"},
                "/legacy-sc/state/coco/sub",
                "/legacy-sc/state/cocos",
            ),
        ]
        for env, coco_cwd, lookalike_cwd in cases:
            coco = _sess("claude:c", title="Custom Coco", mtime=now - 5, live=True)
            coco["cwd"] = coco_cwd
            lookalike = _sess("claude:lookalike", title="Ordinary task", mtime=now - 10)
            lookalike["cwd"] = lookalike_cwd
            with self.subTest(env=env):
                with mock.patch.dict(os.environ, env, clear=True):
                    active, pinned = ingest.normalize_and_filter_sessions([coco, lookalike], now=now)
                self.assertEqual([s["key"] for s in active], ["claude:lookalike"])
                self.assertEqual(pinned, [])

    def test_symlinked_coco_root_uses_canonical_path_boundary(self) -> None:
        now = 1_765_000_000.0
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            real_root = base / "real-coco"
            real_root.mkdir()
            alias_root = base / "alias-coco"
            alias_root.symlink_to(real_root)
            coco = _sess("claude:canon", title="Canonical Coco", mtime=now - 5)
            coco["cwd"] = f"{real_root}/sub"
            lookalike = _sess("claude:canon_tools", title="Lookalike", mtime=now - 10)
            lookalike["cwd"] = f"{real_root}-tools"
            env = {"HOME": "/Users/dev", "CORRAL_COCO_DIR": str(alias_root)}
            with mock.patch.dict(os.environ, env, clear=True):
                active, pinned = ingest.normalize_and_filter_sessions([coco, lookalike], now=now)
            self.assertEqual([s["key"] for s in active], ["claude:canon_tools"])
            self.assertEqual(pinned, [])

    def test_host_injected_state_dir_keeps_default_coco_workspace_excluded(self) -> None:
        now = 1_765_000_000.0
        cases = [
            (
                {
                    "HOME": "/Users/dev",
                    "CORRAL_CONFIG_DIR": "/Users/dev/.config/corral",
                    "CORRAL_STATE_DIR": "/Users/dev/.config/corral/state",
                },
                [
                    ("claude:coco_tilde", "~/.local/state/corral/coco"),
                    ("claude:coco_default_nested", "/Users/dev/.local/state/corral/coco/nested"),
                    ("claude:coco_config_state", "/Users/dev/.config/corral/state/coco"),
                ],
                [
                    ("claude:codes_coco", "/Users/dev/Codes/coco"),
                    ("claude:work_coco", "/work/coco"),
                    ("claude:default_tools", "/Users/dev/.local/state/corral/coco-tools"),
                    ("claude:config_tools", "/Users/dev/.config/corral/state/coco-tools"),
                ],
            ),
            (
                {
                    "HOME": "/Users/dev",
                    "XDG_STATE_HOME": "/xdg/state",
                    "CORRAL_CONFIG_DIR": "/Users/dev/.config/corral",
                    "CORRAL_STATE_DIR": "/Users/dev/.config/corral/state",
                },
                [
                    ("claude:coco_xdg_nested", "/xdg/state/corral/coco/nested"),
                    ("claude:coco_config_state", "/Users/dev/.config/corral/state/coco"),
                ],
                [
                    ("claude:codes_coco", "/Users/dev/Codes/coco"),
                    ("claude:xdg_tools", "/xdg/state/corral/coco-tools"),
                ],
            ),
        ]
        for env, excluded_pairs, kept_pairs in cases:
            raw = []
            for idx, (key, cwd) in enumerate(excluded_pairs):
                rec = _sess(key, title=f"Coco {idx}", mtime=now - 5 - idx, live=True)
                rec["cwd"] = cwd
                raw.append(rec)
            for idx, (key, cwd) in enumerate(kept_pairs):
                rec = _sess(key, title=f"Work {idx}", mtime=now - 50 - idx, project="coco")
                rec["cwd"] = cwd
                raw.append(rec)
            with self.subTest(env=env):
                with mock.patch.dict(os.environ, env, clear=True):
                    active, pinned = ingest.normalize_and_filter_sessions(raw, now=now)
                self.assertEqual({s["key"] for s in active}, {k for k, _ in kept_pairs})
                self.assertEqual(pinned, [])

    def test_explicit_coco_dir_overrides_host_injected_state_dir(self) -> None:
        now = 1_765_000_000.0
        env = {
            "HOME": "/Users/dev",
            "CORRAL_CONFIG_DIR": "/Users/dev/.config/corral",
            "CORRAL_STATE_DIR": "/Users/dev/.config/corral/state",
            "CORRAL_COCO_DIR": "/custom/coco-root",
        }
        coco_explicit = _sess("claude:explicit", title="Explicit Coco", mtime=now - 5, live=True)
        coco_explicit["cwd"] = "/custom/coco-root/sub"
        lookalike_explicit = _sess("claude:lookalike", title="Lookalike", mtime=now - 10)
        lookalike_explicit["cwd"] = "/custom/coco-root-tools"
        default_dir_not_matched = _sess("claude:other_root", title="Other root", mtime=now - 15)
        default_dir_not_matched["cwd"] = "/Users/dev/.local/state/corral/coco"
        with mock.patch.dict(os.environ, env, clear=True):
            active, pinned = ingest.normalize_and_filter_sessions(
                [coco_explicit, lookalike_explicit, default_dir_not_matched],
                now=now,
            )
        self.assertEqual(
            {s["key"] for s in active},
            {"claude:lookalike", "claude:other_root"},
        )
        self.assertEqual(pinned, [])

    def test_coco_sessions_skipped_before_llm_path_hint_and_fallback(self) -> None:
        now = 1_765_000_000.0
        with tempfile.TemporaryDirectory() as tmp:
            store = SmartlistStore(Path(tmp) / "smartlist")
            state = store.load()
            state["groups"]["grp_work"] = state_machine.make_group_record(
                name="Work", desc="Work", now=now - 500
            )
            state["assignments"]["claude:anchor"] = {
                "group_id": "grp_work",
                "input_fp": "v1:anchor",
                "title_state": "stable",
                "source": "llm",
                "pinned": False,
                "assigned_at": now - 300,
            }
            store.save_direct(state, now=now - 300)

            anchor = _sess("claude:anchor", title="Work task", mtime=now - 30, live=True)
            anchor["cwd"] = "/work/coco"
            coco_hint = _sess(
                "claude:coco_hint",
                title="Coco fallback title",
                mtime=now - 1,
                live=True,
                title_state="fallback",
                user_intent="Personal assistant conversation",
            )
            coco_hint["cwd"] = "/work/coco"
            coco_hint["scope"] = "coco"
            coco_stale = _sess(
                "pi:coco_stale_pin",
                title="Coco stale pinned",
                mtime=now - 80 * 3600,
                live=True,
                attention="working",
            )
            coco_stale["cwd"] = "/Users/dev/.local/state/corral/coco"

            calls: list[str] = []

            def handler(track: str, _prompt: str) -> llm.LlmCallResult:
                calls.append(track)
                return llm.LlmCallResult(ok=True, parsed={}, model="fake")

            env = {"HOME": "/Users/dev"}
            with mock.patch.dict(os.environ, env, clear=True):
                engine = SmartlistEngine(
                    store=store,
                    transport=_ScriptedTransport(handler),
                    session_fetcher=lambda: [anchor, coco_hint, coco_stale],
                    title_loader=lambda: {},
                    clock=lambda: now,
                )
                res = engine.refresh(force=True)

            self.assertEqual(calls, [])
            st = store.load()
            self.assertNotIn("claude:coco_hint", st["assignments"])
            self.assertNotIn("pi:coco_stale_pin", st["assignments"])
            snapshot_keys = {
                item["key"]
                for section in res["snapshot"]["sections"]
                for item in section["sessions"]
            }
            self.assertEqual(snapshot_keys, {"claude:anchor"})
            self.assertEqual(res["snapshot"]["pinned_active"], [])
            self.assertNotIn("claude:coco_hint", {s["key"] for s in res["snapshot"]["fallback_recent"]})


class DynamicDomainAreaStateMachineTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.store = SmartlistStore(Path(self.tmp.name) / "smartlist")
        self.clock = _FakeClock()

    def test_split_persistence_hysteresis_depth_cap_and_collapse_redirects(self) -> None:
        now = self.clock.now
        sessions = [_sess(f"pi:s{i}", title=f"Corral task {i}", mtime=now - i * 60) for i in range(1, 11)]

        def handler(track: str, _prompt: str) -> llm.LlmCallResult:
            if track == "flush":
                return llm.LlmCallResult(
                    ok=True,
                    parsed={
                        "reactivate": [],
                        "create": [
                            {
                                "name": "Corral",
                                "desc": "Corral work",
                                "sids": [f"s{i}" for i in range(1, 11)],
                            }
                        ],
                        "keep_unassigned": [],
                    },
                    model="fake",
                )
            if track == "split":
                return llm.LlmCallResult(
                    ok=True,
                    parsed={
                        "action": "split",
                        "sub_groups": [
                            {"name": "Corral Remote", "desc": "Remote protocol", "sids": ["s1", "s2", "s3", "s4", "s5"]},
                            {"name": "Corral Desktop UI", "desc": "Desktop UI", "sids": ["s6", "s7", "s8", "s9", "s10"]},
                        ],
                    },
                    model="fake",
                )
            return llm.LlmCallResult(ok=True, parsed={"decisions": {}}, model="fake")

        transport = _ScriptedTransport(handler)
        engine = SmartlistEngine(
            store=self.store,
            transport=transport,
            session_fetcher=lambda: sessions,
            title_loader=lambda: {},
            signature_prober=lambda: "sig1",
            clock=self.clock,
        )

        # Pass 1: flush creates root "Corral" with 10 sessions; split streak = 1 (must NOT split yet!).
        r1 = engine.refresh(force=True)
        self.assertEqual(r1["actions"]["flush_created"], 1)
        self.assertEqual(r1["actions"]["splits"], [])
        self.assertEqual(len(r1["snapshot"]["groups"]), 1)

        # Pass 2: streak hits 2 consecutive checks -> localized split fires!
        self.clock.advance(60)
        r2 = engine.refresh(force=True)
        self.assertEqual(len(r2["actions"]["splits"]), 1)
        parent_id = r2["actions"]["splits"][0]["parent_id"]
        child_ids = r2["actions"]["splits"][0]["child_ids"]
        self.assertEqual(len(child_ids), 2)

        # Parent/child mutual exclusion: snapshot shows ONLY the 2 children, never parent.
        snap_ids = {g["id"] for g in r2["snapshot"]["groups"]}
        self.assertEqual(snap_ids, set(child_ids))
        self.assertNotIn(parent_id, snap_ids)
        for grp in r2["snapshot"]["groups"]:
            self.assertEqual(grp["parent_domain_id"], parent_id)
            self.assertEqual(grp["parent_domain_name"], "Corral")
            self.assertNotIn("·", grp["name"])
        self.assertEqual({g["name"] for g in r2["snapshot"]["groups"]}, {"Corral Remote", "Corral Desktop UI"})

        # Hard depth cap = 2: even if a child has >= 9 sessions, should_split_group is False.
        state = self.store.load()
        self.assertFalse(state_machine.should_split_group(state, child_ids[0], 12, now=self.clock.now))

        # Collapse hysteresis: drop active sessions to 3, advance only 2h (< 24h) -> must NOT collapse!
        sessions_small = sessions[:3]
        engine._session_fetcher = lambda: sessions_small
        self.clock.advance(2 * 3600)
        r3 = engine.refresh(force=True)
        self.assertEqual(r3["actions"]["collapses"], [])

        # Advance past 24h since split -> atomic collapse-back into parent!
        self.clock.advance(23 * 3600)
        r4 = engine.refresh(force=True)
        self.assertEqual(r4["actions"]["collapses"], [parent_id])
        self.assertEqual([g["id"] for g in r4["snapshot"]["groups"]], [parent_id])

        # Collapsed children are removed from dormant reactivation pool & have tombstones/redirects.
        st_after = self.store.load()
        for cid in child_ids:
            self.assertEqual(st_after["groups"][cid]["status"], "collapsed")
            self.assertEqual(st_after["group_redirects"][cid], parent_id)
        dormant_pool = state_machine.dormant_reactivation_pool(st_after, now=self.clock.now)
        for cid in child_ids:
            self.assertNotIn(cid, dormant_pool)

        # Resurrected session pointing to collapsed child redirects cleanly to parent.
        resurrected = _sess("pi:s10", title="Corral task 10", mtime=self.clock.now - 10)
        st_after["assignments"]["pi:s10"]["group_id"] = child_ids[1]
        self.store.save_direct(st_after, now=self.clock.now, bump_revision=False)
        norm_active, _ = ingest.normalize_and_filter_sessions([*sessions_small, resurrected], now=self.clock.now)
        snap = state_machine.project_snapshot(self.store.load(), norm_active, [], now=self.clock.now)
        self.assertEqual(len(snap["groups"]), 1)
        self.assertEqual(snap["groups"][0]["id"], parent_id)
        self.assertIn("pi:s10", {s["key"] for s in snap["groups"][0]["sessions"]})

    def test_keep_unified_sets_24h_cooldown_and_bypass_delta(self) -> None:
        now = self.clock.now
        state = self.store.load()
        gid = "grp_root"
        state["groups"][gid] = state_machine.make_group_record(name="Work", desc="Work", now=now)
        state["split_streaks"][gid] = {"first_seen_at": now - 3600, "last_seen_at": now, "checks": 3}
        self.assertTrue(state_machine.should_split_group(state, gid, 9, now=now))

        state_machine.apply_keep_unified(state, gid, 9, now=now)
        state["split_streaks"][gid] = {"first_seen_at": now, "last_seen_at": now + 60, "checks": 2}
        # Within 24h and count < 9 + 4 -> blocked by cooldown.
        self.assertFalse(state_machine.should_split_group(state, gid, 12, now=now + 3600))
        # Surge >= +4 sessions (13) bypasses cooldown.
        self.assertTrue(state_machine.should_split_group(state, gid, 13, now=now + 3600))
        # After 24h cooldown expires -> eligible again at 9.
        self.assertTrue(state_machine.should_split_group(state, gid, 9, now=now + 24 * 3600 + 1))

    def test_resurrected_session_whose_parent_split_routes_strictly_to_children(self) -> None:
        now = self.clock.now
        state = self.store.load()
        state["groups"]["grp_p"] = state_machine.make_group_record(name="Corral", desc="Corral", now=now - 5000)
        state["groups"]["grp_p"]["status"] = "split"
        state["groups"]["grp_p"]["last_split_at"] = now - 3600
        state["groups"]["grp_p"]["split_children"] = ["grp_c1", "grp_c2"]
        state["groups"]["grp_c1"] = state_machine.make_group_record(
            name="Corral · Remote", desc="Remote", now=now - 4000, parent_domain_id="grp_p", parent_domain_name="Corral"
        )
        state["groups"]["grp_c2"] = state_machine.make_group_record(
            name="Corral · UI", desc="UI", now=now - 4000, parent_domain_id="grp_p", parent_domain_name="Corral"
        )
        state["groups"]["grp_other"] = state_machine.make_group_record(name="Other", desc="Other", now=now - 4000)
        state["assignments"]["pi:old"] = {
            "group_id": "grp_p",
            "input_fp": "v1:old",
            "title_state": "stable",
            "source": "llm",
            "pinned": False,
            "assigned_at": now - 100_000,
        }
        self.store.save_direct(state, now=now)

        seen_prompts: list[str] = []

        def handler(track: str, prompt: str) -> llm.LlmCallResult:
            seen_prompts.append(prompt)
            return llm.LlmCallResult(
                ok=True,
                parsed={"decisions": {"s1": {"action": "assign_active", "gid": "g1", "fit": "fit"}}},
                model="fake",
            )

        resurrected = [_sess("pi:old", title="Remote reconnect fix", mtime=now - 30)]
        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(handler),
            session_fetcher=lambda: resurrected,
            title_loader=lambda: {},
            clock=self.clock,
        )
        res = engine.refresh(force=True)
        self.assertEqual(res["actions"]["fast_assigned"], 1)
        # Prompt must include ONLY parent's children, NOT unrelated "Other".
        self.assertTrue(seen_prompts)
        self.assertIn("Corral · Remote", seen_prompts[0])
        self.assertNotIn("Other", seen_prompts[0])
        self.assertEqual(self.store.load()["assignments"]["pi:old"]["group_id"], "grp_c1")

    def test_sections_unify_other_dedup_sort_interleave_and_preserve_legacy(self) -> None:
        import copy as _copy

        now = self.clock.now
        state = self.store.load()
        state["groups"]["grp_a"] = state_machine.make_group_record(name="Alpha", desc="Alpha work", now=now - 500)
        state["groups"]["grp_b"] = state_machine.make_group_record(name="Beta", desc="Beta work", now=now - 500)
        state["group_order"] = ["grp_a", "grp_b"]
        for key, gid, assigned_at in (
            ("pi:a1", "grp_a", now - 300),
            ("pi:a2", "grp_a", now - 290),
            ("pi:b1", "grp_b", now - 280),
        ):
            state["assignments"][key] = {
                "group_id": gid,
                "input_fp": f"v1:{key.split(':')[1]}",
                "title_state": "stable",
                "source": "llm",
                "pinned": False,
                "assigned_at": assigned_at,
            }
        raw = [
            _sess("pi:a1", title="Alpha one", mtime=now - 100, project="Alpha"),
            _sess("pi:a2", title="Alpha two", mtime=now - 110, project="Alpha"),
            _sess("pi:b1", title="Beta one", mtime=now - 300, project="Beta"),
            _sess("pi:fb_old", title="Older other", mtime=now - 250, project="Misc"),
            _sess("pi:fb_mid", title="Mid other", mtime=now - 200, project="Misc"),
        ]
        new_raw = _sess(
            "claude:new",
            title="New Session",
            mtime=now - 150,
            project="Fresh",
            live=True,
        )
        new_raw["ref"] = "ref-new"
        new_raw["user_intent"] = ""
        new_raw["first_user_msg"] = ""
        new_raw["last_user"] = ""
        raw.append(new_raw)
        active, pinned = ingest.normalize_and_filter_sessions(raw, now=now)

        # Duplicate staging key appears in fallback with an older timestamp/ref; sections keep newest.
        stale_dup = _copy.deepcopy(next(item for item in active if item["key"] == "claude:new"))
        stale_dup["live"] = False
        stale_dup["is_staging_new"] = False
        stale_dup["title"] = "Stale duplicate"
        stale_dup["ref"] = "ref-stale"
        stale_dup["mtime"] = now - 400
        stale_dup["effective_active_at"] = now - 400
        active.append(stale_dup)

        # Pinned duplicate overlaps a topic member and is older than every section; pinned still wins.
        pinned_dup = _copy.deepcopy(next(item for item in active if item["key"] == "pi:a1"))
        pinned_dup["ref"] = "ref-pinned"
        pinned_dup["mtime"] = now - 500
        pinned_dup["effective_active_at"] = now - 500
        pinned.append(pinned_dup)

        snap = state_machine.project_snapshot(state, active, pinned, now=now)
        sections = snap["sections"]
        self.assertEqual(
            [section["kind"] for section in sections],
            ["pinned_active", "topic", "other", "topic"],
        )
        self.assertEqual(sections[0]["id"], state_machine.PINNED_ACTIVE_SECTION_ID)
        self.assertEqual(sections[1]["id"], "grp_a")
        self.assertEqual(sections[2]["id"], state_machine.OTHER_SECTION_ID)
        self.assertEqual(sections[3]["id"], "grp_b")
        for section in sections:
            self.assertEqual(set(section.keys()), {"id", "name", "sessions", "last_active_at", "kind"})

        pinned_keys = [item["key"] for item in sections[0]["sessions"]]
        self.assertEqual(pinned_keys, ["pi:a1"])
        self.assertEqual(sections[0]["sessions"][0]["ref"], "ref-pinned")
        self.assertEqual(sections[0]["last_active_at"], now - 500)
        self.assertEqual([item["key"] for item in sections[1]["sessions"]], ["pi:a2"])
        self.assertEqual(
            [item["key"] for item in sections[2]["sessions"]],
            ["claude:new", "pi:fb_mid", "pi:fb_old"],
        )
        self.assertEqual(sections[2]["sessions"][0]["ref"], "ref-new")
        self.assertEqual(sections[2]["last_active_at"], now - 150)
        self.assertEqual([item["key"] for item in sections[3]["sessions"]], ["pi:b1"])

        all_section_keys = [item["key"] for section in sections for item in section["sessions"]]
        self.assertEqual(len(all_section_keys), len(set(all_section_keys)))

        # Legacy fields remain intact for old clients.
        self.assertEqual([grp["id"] for grp in snap["groups"]], ["grp_a", "grp_b"])
        self.assertIn("desc", snap["groups"][0])
        self.assertEqual([item["key"] for item in snap["staging_new"]], ["claude:new"])
        self.assertEqual(
            [item["key"] for item in snap["fallback_recent"]],
            ["pi:fb_mid", "pi:fb_old", "claude:new"],
        )
        self.assertEqual([item["key"] for item in snap["pinned_active"]], ["pi:a1"])

    def test_sections_other_slot_stays_stable_within_debounce_and_promotes_after_jump(self) -> None:
        now = self.clock.now
        state = self.store.load()
        state["groups"]["grp_a"] = state_machine.make_group_record(name="Alpha", desc="A", now=now - 500)
        state["groups"]["grp_b"] = state_machine.make_group_record(name="Beta", desc="B", now=now - 500)
        state["group_order"] = ["grp_a", "grp_b"]
        for key, gid in (("pi:a1", "grp_a"), ("pi:b1", "grp_b")):
            state["assignments"][key] = {
                "group_id": gid,
                "input_fp": f"v1:{key.split(':')[1]}",
                "title_state": "stable",
                "source": "llm",
                "pinned": False,
                "assigned_at": now - 300,
            }

        def sessions(fb_mtime: float, b_mtime: float) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
            raw = [
                _sess("pi:a1", title="Alpha task", mtime=now - 100, project="Alpha"),
                _sess("pi:b1", title="Beta task", mtime=b_mtime, project="Beta"),
                _sess("pi:fb1", title="Other task", mtime=fb_mtime, project="Misc"),
            ]
            return ingest.normalize_and_filter_sessions(raw, now=now)

        # Initial sync lacks order_member_ts so it seats all timestamps by recency.
        active, pinned = sessions(now - 200, now - 300)
        state_machine.sync_stable_order(state, active, now=now, pinned_active=pinned)
        self.assertEqual(state["section_order"], ["grp_a", state_machine.OTHER_SECTION_ID, "grp_b"])
        snap1 = state_machine.project_snapshot(state, active, pinned, now=now)
        self.assertEqual(
            [section["id"] for section in snap1["sections"]],
            ["grp_a", state_machine.OTHER_SECTION_ID, "grp_b"],
        )

        # Minor live ticks (< 60s) keep established relative slots stable.
        active_small, pinned_small = sessions(now - 170, now - 260)
        state_machine.sync_stable_order(state, active_small, now=now, pinned_active=pinned_small)
        self.assertEqual(state["group_order"], ["grp_a", "grp_b"])
        self.assertEqual(state["section_order"], ["grp_a", state_machine.OTHER_SECTION_ID, "grp_b"])

        # Activity advancing >= 60s (e.g. resumed session) promotes both topic and Other by recency.
        active2, pinned2 = sessions(now - 5, now - 20)
        state_machine.sync_stable_order(state, active2, now=now, pinned_active=pinned2)
        self.assertEqual(state["group_order"], ["grp_b", "grp_a"])
        self.assertEqual(
            state["section_order"],
            [state_machine.OTHER_SECTION_ID, "grp_b", "grp_a"],
        )
        snap2 = state_machine.project_snapshot(state, active2, pinned2, now=now)
        self.assertEqual(
            [section["id"] for section in snap2["sections"]],
            [state_machine.OTHER_SECTION_ID, "grp_b", "grp_a"],
        )

        # Explicit rebase also orders by current recency.
        state_machine.sync_stable_order(state, active2, now=now, pinned_active=pinned2, rebase=True)
        self.assertEqual(state["group_order"], ["grp_b", "grp_a"])
        self.assertEqual(
            state["section_order"],
            [state_machine.OTHER_SECTION_ID, "grp_b", "grp_a"],
        )

    def test_empty_snapshot_emits_empty_sections_and_omits_empty_other(self) -> None:
        now = self.clock.now
        snap = state_machine.project_snapshot(self.store.load(), [], [], now=now)
        self.assertEqual(snap["sections"], [])
        self.assertEqual(snap["groups"], [])
        self.assertEqual(snap["staging_new"], [])
        self.assertEqual(snap["fallback_recent"], [])
        self.assertEqual(snap["pinned_active"], [])

        state = self.store.load()
        state["groups"]["grp_a"] = state_machine.make_group_record(name="Alpha", desc="A", now=now - 100)
        state["assignments"]["pi:a1"] = {
            "group_id": "grp_a",
            "input_fp": "v1:a1",
            "title_state": "stable",
            "source": "llm",
            "pinned": False,
            "assigned_at": now - 100,
        }
        active, pinned = ingest.normalize_and_filter_sessions(
            [_sess("pi:a1", title="Alpha task", mtime=now - 100, project="Alpha")],
            now=now,
        )
        snap2 = state_machine.project_snapshot(state, active, pinned, now=now)
        self.assertEqual([section["kind"] for section in snap2["sections"]], ["topic"])
        self.assertEqual([section["id"] for section in snap2["sections"]], ["grp_a"])


class LlmPipelineAndResilienceTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.store = SmartlistStore(Path(self.tmp.name) / "smartlist")
        self.clock = _FakeClock()

    def test_title_upgrade_triggers_single_reevaluation(self) -> None:
        now = self.clock.now
        state = self.store.load()
        state["groups"]["grp_a"] = state_machine.make_group_record(name="Alpha", desc="Alpha work", now=now)
        state["groups"]["grp_b"] = state_machine.make_group_record(name="Beta", desc="Beta work", now=now)
        state["assignments"]["claude:keep_b"] = {
            "group_id": "grp_b",
            "input_fp": "v1:keep_b",
            "title_state": "stable",
            "source": "llm",
            "pinned": False,
            "assigned_at": now - 30,
        }
        self.store.save_direct(state, now=now)

        # Initially fallback title, older than 45s -> eligible for Fast Track.
        current_sessions = [
            _sess("claude:x1", title="temp", mtime=now - 60, title_state="fallback"),
            _sess("claude:keep_b", title="Beta anchor", mtime=now - 30, title_state="stable"),
        ]
        fast_calls = 0

        def handler(track: str, _prompt: str) -> llm.LlmCallResult:
            nonlocal fast_calls
            if track == "fast":
                fast_calls += 1
                gid = "g1" if fast_calls == 1 else "g2"
                return llm.LlmCallResult(
                    ok=True,
                    parsed={"decisions": {"s1": {"action": "assign_active", "gid": gid, "fit": "fit"}}},
                    model="fake",
                )
            return llm.LlmCallResult(ok=True, parsed={"merges": [], "desc_updates": {}}, model="fake")

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(handler),
            session_fetcher=lambda: current_sessions,
            title_loader=lambda: {},
            clock=self.clock,
        )
        engine.refresh(force=True)
        self.assertEqual(self.store.load()["assignments"]["claude:x1"]["group_id"], "grp_a")

        # Upgrade title fallback -> stable -> triggers exactly ONE re-evaluation.
        current_sessions[0]["title"] = "Beta payment refactor"
        current_sessions[0]["title_state"] = "stable"
        engine.refresh(force=True)
        self.assertEqual(fast_calls, 2)
        self.assertEqual(self.store.load()["assignments"]["claude:x1"]["group_id"], "grp_b")

        # Subsequent refresh must NOT re-evaluate again.
        engine.refresh(force=True)
        self.assertEqual(fast_calls, 2)

    def test_truncated_llm_preserves_previous_snapshot_and_records_audit(self) -> None:
        now = self.clock.now
        state = self.store.load()
        state["groups"]["grp_a"] = state_machine.make_group_record(name="Alpha", desc="Alpha work", now=now)
        state["assignments"]["pi:k1"] = {
            "group_id": "grp_a",
            "input_fp": "v1:k1",
            "title_state": "stable",
            "source": "llm",
            "pinned": False,
            "assigned_at": now - 60,
        }
        self.store.save_direct(state, now=now)

        sessions = [
            _sess("pi:k1", title="Existing", mtime=now - 60),
            _sess("pi:k2", title="New session", mtime=now - 30),
        ]

        def trunc_handler(_track: str, _prompt: str) -> llm.LlmCallResult:
            return llm.LlmCallResult(
                ok=False,
                error_reason="truncated",
                finish_reason="length",
                model="budget-chat",
                channel="gateway",
                latency_ms=420,
            )

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(trunc_handler),
            session_fetcher=lambda: sessions,
            title_loader=lambda: {},
            clock=self.clock,
        )
        res = engine.refresh(force=True)
        self.assertEqual(res["snapshot"]["groups"][0]["id"], "grp_a")
        self.assertEqual([s["key"] for s in res["snapshot"]["fallback_recent"]], ["pi:k2"])
        st = self.store.load()
        self.assertEqual(st["failure_state"]["reason"], "truncated")
        audit = self.store.read_recent_audit(limit=5)
        self.assertEqual(len(audit), 1)
        self.assertEqual(audit[0]["parse_status"], "truncated")
        self.assertEqual(audit[0]["finish_reason"], "length")
        # Privacy guarantee: no raw prompt or title text in audit.jsonl.
        raw_audit = self.store.audit_path.read_text(encoding="utf-8")
        self.assertNotIn("New session", raw_audit)

    def test_two_phase_cold_start_bootstrap_for_over_12_sessions(self) -> None:
        now = self.clock.now
        sessions = [_sess(f"claude:b{i}", title=f"Task {i}", mtime=now - i * 30) for i in range(1, 15)]
        tracks_seen: list[str] = []

        def handler(track: str, _prompt: str) -> llm.LlmCallResult:
            tracks_seen.append(track)
            if track == "bootstrap":
                sids = [f"s{i}" for i in range(1, 10)] if len(tracks_seen) == 1 else [f"s{i}" for i in range(1, 6)]
                return llm.LlmCallResult(
                    ok=True,
                    parsed={
                        "groups": [
                            {"name": "Corral", "desc": "Corral tasks", "sids": sids[: len(sids) // 2 + 1]},
                            {"name": "Infra", "desc": "Infra tasks", "sids": sids[len(sids) // 2 + 1 :]},
                        ],
                        "unassigned": [],
                    },
                    model="fake",
                )
            if track == "consolidate":
                return llm.LlmCallResult(ok=True, parsed={"merges": [], "desc_updates": {}}, model="fake")
            return llm.LlmCallResult(ok=True, parsed={"decisions": {}}, model="fake")

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(handler),
            session_fetcher=lambda: sessions,
            title_loader=lambda: {},
            clock=self.clock,
        )
        res = engine.refresh(force=True)
        self.assertEqual(tracks_seen[:2], ["bootstrap", "bootstrap"])
        self.assertIn("consolidate", tracks_seen)
        self.assertEqual(res["actions"]["bootstrap_created"], 2)
        self.assertEqual(len(res["snapshot"]["groups"]), 2)

    def test_bootstrap_bisects_truncated_chunk_instead_of_aborting(self) -> None:
        now = self.clock.now
        sessions = [_sess(f"claude:t{i}", title=f"Task {i}", mtime=now - i * 30) for i in range(1, 15)]
        bootstrap_sizes: list[int] = []

        def handler(track: str, prompt: str) -> llm.LlmCallResult:
            if track == "bootstrap":
                sids = re.findall(r"\b(s\d+)\b", prompt.split("Sessions:", 1)[-1])
                bootstrap_sizes.append(len(sids))
                if len(sids) >= 9:
                    return llm.LlmCallResult(
                        ok=False, error_reason="truncated", finish_reason="length", model="fake"
                    )
                return llm.LlmCallResult(
                    ok=True,
                    parsed={
                        "groups": [{"name": "Corral", "desc": "Corral tasks", "sids": sids}],
                        "unassigned": [],
                    },
                    model="fake",
                )
            return llm.LlmCallResult(ok=True, parsed={"merges": [], "desc_updates": {}}, model="fake")

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(handler),
            session_fetcher=lambda: sessions,
            title_loader=lambda: {},
            clock=self.clock,
        )
        res = engine.refresh(force=True)
        self.assertEqual(bootstrap_sizes, [9, 4, 5, 5])
        self.assertIsNone(res["snapshot"]["failure_state"]["reason"])
        self.assertEqual(len(res["snapshot"]["groups"]), 1)
        self.assertEqual(res["snapshot"]["groups"][0]["session_count"], 14)

    def test_keep_unassigned_does_not_retrigger_fast_or_flush_until_input_changes(self) -> None:
        now = self.clock.now
        state = self.store.load()
        state["groups"]["grp_1"] = state_machine.make_group_record(name="Corral", desc="Corral work", now=now - 1000)
        state["assignments"]["claude:existing"] = {
            "group_id": "grp_1",
            "input_fp": "v1:existing",
            "title_state": "stable",
            "source": "llm",
            "pinned": False,
            "assigned_at": now - 1000,
        }
        self.store.save_direct(state, now=now - 1000)

        sessions = [
            _sess("claude:existing", title="Fix Corral bug", mtime=now - 500),
            _sess("antigravity:greeting", title="Morning Greeting", mtime=now - 600),
        ]
        calls: list[str] = []

        def handler(track: str, prompt: str) -> llm.LlmCallResult:
            calls.append(track)
            if track == "fast":
                return llm.LlmCallResult(
                    ok=True,
                    parsed={"decisions": {"s1": {"action": "unassigned", "fit": "no_fit"}}},
                    model="fake",
                )
            if track == "flush":
                return llm.LlmCallResult(
                    ok=True,
                    parsed={"reactivate": [], "create": [], "keep_unassigned": ["s1"]},
                    model="fake",
                )
            return llm.LlmCallResult(ok=True, parsed={}, model="fake")

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(handler),
            session_fetcher=lambda: sessions,
            title_loader=lambda: {},
            clock=self.clock,
        )
        # First pass: fast marks unassigned; buffer age is 0 so no flush yet.
        engine.refresh(force=False)
        self.assertEqual(calls, ["fast"])

        # Advance 10 minutes: flush runs once and keeps unassigned; fast must NOT re-run.
        self.clock.advance(600)
        engine.refresh(force=False)
        self.assertEqual(calls, ["fast", "flush"])

        # Subsequent polls (even 10 minutes later) must NOT call fast or flush again.
        self.clock.advance(600)
        engine.refresh(force=False)
        self.assertEqual(calls, ["fast", "flush"])

        # Once the session title/intent changes, fast + flush re-evaluate.
        sessions[1] = _sess("antigravity:greeting", title="Fix Corral search", mtime=self.clock.now - 10)
        engine.refresh(force=False)
        self.assertEqual(calls, ["fast", "flush", "fast", "flush"])


class RpcAndCliTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.store = SmartlistStore(Path(self.tmp.name) / "smartlist")
        self.clock = _FakeClock()

    def test_rpc_readonly_enforcement_and_watch_events(self) -> None:
        now = self.clock.now
        sessions = [
            _sess("pi:r1", title="RPC test 1", mtime=now - 10),
            _sess("pi:r2", title="RPC test 2", mtime=now - 20),
        ]
        emitted: list[dict[str, Any]] = []

        def handler(track: str, _prompt: str) -> llm.LlmCallResult:
            if track == "flush":
                return llm.LlmCallResult(
                    ok=True,
                    parsed={
                        "reactivate": [],
                        "create": [{"name": "RPC", "desc": "RPC work", "sids": ["s1", "s2"]}],
                        "keep_unassigned": [],
                    },
                    model="fake",
                )
            return llm.LlmCallResult(ok=True, parsed={"decisions": {}}, model="fake")

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(handler),
            session_fetcher=lambda: sessions,
            title_loader=lambda: {},
            clock=self.clock,
        )
        server = SmartlistRpcServer(engine, emit_fn=emitted.append, poll_interval_sec=0.2)
        try:
            # Readonly client can call snapshot, status, watch, unwatch.
            snap = server.handle_request("smartlist.watch", {}, readonly=True)
            self.assertEqual(len(snap["fallback_recent"]), 2)
            st = server.handle_request("smartlist.status", {}, readonly=True)
            self.assertEqual(st["revision"], 0)

            # Readonly client is rejected on smartlist.refresh.
            with self.assertRaises(Exception) as ctx:
                server.handle_request("smartlist.refresh", {}, readonly=True)
            self.assertEqual(getattr(ctx.exception, "code", ""), "unauthorized")

            # Full-access client triggers refresh -> emits smartlist event to watcher.
            refreshed = server.handle_request("smartlist.refresh", {"force": True}, readonly=False)
            self.assertEqual(len(refreshed["snapshot"]["groups"]), 1)
            self.assertTrue(any(f.get("event") is True and f.get("channel") == "smartlist" for f in emitted))

            self.assertEqual(server.handle_request("smartlist.unwatch", {}, readonly=True), {"ok": True})
        finally:
            server.stop()

    def test_cli_list_status_reset_commands(self) -> None:
        now = self.clock.now
        state = self.store.load()
        state["groups"]["grp_1"] = state_machine.make_group_record(
            name="PinnedDomain", desc="Locked", now=now, locked_name=True
        )
        state["assignments"]["pi:p1"] = {
            "group_id": "grp_1",
            "input_fp": "v1:p1",
            "title_state": "stable",
            "source": "user",
            "pinned": True,
            "assigned_at": now,
        }
        self.store.save_direct(state, now=now)

        sessions = [_sess("pi:p1", title="Pinned task", mtime=now - 20)]
        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(
                lambda _t, _p: llm.LlmCallResult(ok=False, error_reason="missing_config"),
                available=False,
            ),
            session_fetcher=lambda: sessions,
            title_loader=lambda: {},
            clock=self.clock,
        )

        buf = io.StringIO()
        old_stdout = sys.stdout
        try:
            sys.stdout = buf
            rc = cli.main(["smartlist", "list", "--format", "tsv"], engine=engine)
        finally:
            sys.stdout = old_stdout
        self.assertEqual(rc, 0)
        self.assertIn("PinnedDomain", buf.getvalue())

        # Reset without --yes fails with confirmation_required.
        buf2 = io.StringIO()
        try:
            sys.stdout = buf2
            rc2 = cli.main(["sl", "reset", "--json"], engine=engine)
        finally:
            sys.stdout = old_stdout
        self.assertEqual(rc2, 2)
        self.assertEqual(json.loads(buf2.getvalue())["error"]["code"], "confirmation_required")

        # Reset with --yes preserves locked group & pinned assignment.
        buf3 = io.StringIO()
        try:
            sys.stdout = buf3
            rc3 = cli.main(["sl", "reset", "--yes", "--json"], engine=engine)
        finally:
            sys.stdout = old_stdout
        self.assertEqual(rc3, 0)
        data = json.loads(buf3.getvalue())["data"]
        self.assertTrue(data["reset"])
        self.assertGreaterEqual(data["preserved_locks"], 2)

    def test_rpc_empty_watch_and_refresh_emit_authoritative_sections(self) -> None:
        now = self.clock.now
        sessions: list[dict[str, Any]] = []
        emitted: list[dict[str, Any]] = []
        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(
                lambda _t, _p: llm.LlmCallResult(ok=False, error_reason="missing_config"),
                available=False,
            ),
            session_fetcher=lambda: list(sessions),
            title_loader=lambda: {},
            clock=self.clock,
        )
        server = SmartlistRpcServer(engine, emit_fn=emitted.append, poll_interval_sec=10.0)
        try:
            snapshot = server.handle_request("smartlist.snapshot", {}, readonly=True)
            self.assertEqual(snapshot["sections"], [])
            watched = server.handle_request("smartlist.watch", {}, readonly=True)
            self.assertEqual(watched["sections"], [])

            sessions.append(_sess("pi:r1", title="Alpha task", mtime=now - 10, project="Alpha"))
            refreshed = server.handle_request("smartlist.refresh", {"force": True}, readonly=False)
            sections = refreshed["snapshot"]["sections"]
            self.assertEqual([section["kind"] for section in sections], ["other"])
            self.assertEqual(sections[0]["id"], state_machine.OTHER_SECTION_ID)
            self.assertEqual([item["key"] for item in sections[0]["sessions"]], ["pi:r1"])
            self.assertEqual(sections[0]["sessions"][0]["ref"], "pi:r1")
            events = [
                frame
                for frame in emitted
                if frame.get("event") is True and frame.get("channel") == "smartlist"
            ]
            self.assertTrue(events)
            self.assertEqual(events[-1]["data"]["sections"][0]["kind"], "other")
            self.assertEqual(events[-1]["data"]["sections"][0]["sessions"][0]["key"], "pi:r1")
        finally:
            server.stop()

    def test_cli_tsv_honors_sections_including_empty_array(self) -> None:
        def member(key: str, ref: str) -> dict[str, Any]:
            return {
                "key": key,
                "ref": ref,
                "title": key,
                "runtime": key.split(":", 1)[0],
                "mtime": 10.0,
                "effective_active_at": 10.0,
                "live": False,
                "attention_kind": "none",
                "project": "P",
            }

        snapshot = {
            "revision": 9,
            "groups": [
                {
                    "id": "grp_legacy",
                    "name": "LegacyGroup",
                    "parent_domain_name": "Parent",
                    "sessions": [member("pi:legacy", "L")],
                }
            ],
            "fallback_recent": [member("pi:legacy_fb", "LF")],
            "pinned_active": [member("pi:legacy_pin", "LP")],
            "sections": [
                {
                    "id": state_machine.PINNED_ACTIVE_SECTION_ID,
                    "name": "Pinned Active",
                    "kind": "pinned_active",
                    "last_active_at": 1.0,
                    "sessions": [member("pi:pinned", "P1")],
                },
                {
                    "id": "grp_topic",
                    "name": "Topic",
                    "kind": "topic",
                    "last_active_at": 2.0,
                    "sessions": [member("pi:topic", "T1")],
                },
                {
                    "id": state_machine.OTHER_SECTION_ID,
                    "name": "Other",
                    "kind": "other",
                    "last_active_at": 3.0,
                    "sessions": [member("pi:other1", "O1"), member("pi:other2", "O2")],
                },
            ],
        }
        output = cli._format_list_tsv(snapshot)
        row_keys = [
            line.split("\t")[3]
            for line in output.splitlines()
            if line and not line.startswith("#") and not line.startswith("group_id\t")
        ]
        self.assertEqual(row_keys, ["pi:pinned", "pi:topic", "pi:other1", "pi:other2"])
        self.assertNotIn("pi:legacy", output)
        self.assertIn("# revision=9 groups=1 fallback=2 pinned_active=1", output)

        empty_snapshot = {**snapshot, "sections": []}
        empty_output = cli._format_list_tsv(empty_snapshot)
        empty_rows = [
            line
            for line in empty_output.splitlines()
            if line and not line.startswith("#") and not line.startswith("group_id\t")
        ]
        self.assertEqual(empty_rows, [])
        self.assertEqual(empty_output.splitlines()[-1], "# revision=9 groups=0 fallback=0 pinned_active=0")


class PluginLifecycleAndRpcBridgeIntegrationTests(unittest.TestCase):
    """End-to-end integration with native Rust `corral` plugin lifecycle and stdio RPC bridge."""

    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.xdg = Path(self.tmp.name) / "xdg"
        self.cli_root = _PLUGIN_ROOT.parent.parent
        self.corral_bin = self._resolve_corral_bin()
        self.staged_plugin = self._stage_installable_plugin()

    def _resolve_corral_bin(self) -> str:
        candidates = [
            self.cli_root / "corral-rs" / "target" / "debug" / "corral",
            self.cli_root / "corral-rs" / "target" / "release" / "corral",
            Path.home() / ".local" / "bin" / "corral",
        ]
        for cand in candidates:
            if cand.is_file() and os.access(cand, os.X_OK):
                return str(cand)
        import shutil

        found = shutil.which("corral")
        if found:
            return found
        self.skipTest("native Rust `corral` binary not found in target/ or PATH")
        raise AssertionError("unreachable")

    def _stage_installable_plugin(self) -> Path:
        staged = Path(self.tmp.name) / "staged-smartlist"
        bin_dir = staged / "bin"
        bin_dir.mkdir(parents=True, exist_ok=True)
        for fname in ("plugin.json", "describe.json"):
            src_file = _PLUGIN_ROOT / fname
            if src_file.is_file():
                (staged / fname).write_text(src_file.read_text(encoding="utf-8"), encoding="utf-8")

        wrapper = bin_dir / "corral-smartlist"
        src_dir = _PLUGIN_ROOT / "src"
        wrapper.write_text(
            "#!/bin/sh\n"
            f'PYTHONPATH="{src_dir}${{PYTHONPATH:+:$PYTHONPATH}}" '
            f'exec "{sys.executable}" -c "import sys; from corral_smartlist.cli import main; sys.exit(main())" "$@"\n',
            encoding="utf-8",
        )
        wrapper.chmod(0o755)
        return staged

    def _run_corral(self, *args: str, extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
        env = dict(os.environ)
        env["XDG_CONFIG_HOME"] = str(self.xdg)
        env["CORRAL_SMARTLIST_STATE_DIR"] = str(self.xdg / "corral" / "smartlist")
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [self.corral_bin, *args],
            capture_output=True,
            text=True,
            env=env,
        )

    def test_install_enable_disable_doctor_describe_and_rpc_bridge(self) -> None:
        inst = self._run_corral("plugin", "install", str(self.staged_plugin), "--json")
        self.assertEqual(inst.returncode, 0, inst.stderr or inst.stdout)
        self.assertEqual(json.loads(inst.stdout)["data"]["name"], "smartlist")

        listed = self._run_corral("plugin", "list", "--json")
        self.assertEqual(listed.returncode, 0, listed.stderr or listed.stdout)
        plugin_names = [item["name"] for item in json.loads(listed.stdout)["data"]["plugins"]]
        self.assertIn("smartlist", plugin_names)

        desc = self._run_corral("describe", "smartlist", "--json")
        self.assertEqual(desc.returncode, 0, desc.stderr or desc.stdout)
        desc_payload = json.loads(desc.stdout)
        self.assertTrue(desc_payload["ok"])

        st = self._run_corral("sl", "status", "--json")
        self.assertEqual(st.returncode, 0, st.stderr or st.stdout)
        self.assertTrue(json.loads(st.stdout)["ok"])

        doc = self._run_corral("plugin", "doctor", "--json")
        self.assertEqual(doc.returncode, 0, doc.stderr or doc.stdout)
        doc_data = json.loads(doc.stdout)["data"]
        self.assertTrue(doc_data.get("healthy", doc_data.get("ok", True)))

        # Verify installed index.json entrypoint + rpc_args serve stdio JSONL RPC end-to-end.
        index_path = self.xdg / "corral" / "plugins" / "index.json"
        self.assertTrue(index_path.is_file(), f"missing plugin index: {index_path}")
        index = json.loads(index_path.read_text(encoding="utf-8"))
        entry = index["plugins"]["smartlist"]
        self.assertEqual(index["remote_namespaces"].get("smartlist."), "smartlist")

        rpc_env = dict(os.environ)
        rpc_env["XDG_CONFIG_HOME"] = str(self.xdg)
        rpc_env["CORRAL_SMARTLIST_STATE_DIR"] = str(self.xdg / "corral" / "smartlist")
        rpc_env["CORRAL_BIN"] = self.corral_bin
        proc = subprocess.Popen(
            [entry["entrypoint"], *entry.get("rpc_args", ["--rpc-stdio"])],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=rpc_env,
        )
        try:
            assert proc.stdin is not None and proc.stdout is not None

            def rpc_call(req_id: int, method: str, params: dict[str, Any], readonly: bool = False) -> dict[str, Any]:
                proc.stdin.write(
                    json.dumps({"id": req_id, "method": method, "params": params, "readonly": readonly}) + "\n"
                )
                proc.stdin.flush()
                line = proc.stdout.readline()
                self.assertTrue(line.strip(), f"empty response for {method}")
                return json.loads(line)

            res_status = rpc_call(1, "smartlist.status", {}, readonly=True)
            self.assertTrue(res_status["ok"], res_status)
            self.assertEqual(res_status["data"]["revision"], 0)

            res_snap = rpc_call(2, "smartlist.snapshot", {}, readonly=True)
            self.assertTrue(res_snap["ok"], res_snap)
            self.assertIn("groups", res_snap["data"])

            res_refresh_ro = rpc_call(3, "smartlist.refresh", {}, readonly=True)
            self.assertFalse(res_refresh_ro["ok"])
            self.assertEqual(res_refresh_ro["error"]["code"], "unauthorized")

            res_watch = rpc_call(4, "smartlist.watch", {}, readonly=True)
            self.assertTrue(res_watch["ok"], res_watch)
            res_unwatch = rpc_call(5, "smartlist.unwatch", {}, readonly=True)
            self.assertTrue(res_unwatch["ok"], res_unwatch)
        finally:
            if proc.stdin:
                proc.stdin.close()
            if proc.stdout:
                proc.stdout.close()
            if proc.stderr:
                proc.stderr.close()
            proc.wait(timeout=5)

        dis = self._run_corral("plugin", "disable", "smartlist", "--json")
        self.assertEqual(dis.returncode, 0, dis.stderr or dis.stdout)
        rm = self._run_corral("plugin", "remove", "smartlist", "--json")
        self.assertEqual(rm.returncode, 0, rm.stderr or rm.stdout)


class SmartlistReviewRegressionsTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.store = SmartlistStore(Path(self.tmp.name) / "smartlist")
        self.clock = _FakeClock()

    def test_source_signature_fast_path_skips_fetch_and_revision_bump(self) -> None:
        now = self.clock.now
        state = self.store.load()
        state["groups"]["grp_1"] = state_machine.make_group_record(name="Corral", desc="Core", now=now - 100)
        state["assignments"]["pi:s1"] = {
            "group_id": "grp_1",
            "input_fp": "v1:s1",
            "title_state": "stable",
            "source": "llm",
            "pinned": False,
            "assigned_at": now - 100,
        }
        self.store.save_direct(state, now=now - 100)

        fetch_count = 0
        current_sig = ["sidebar-snapshot.json:100:50:1"]

        def fetcher() -> list[dict[str, Any]]:
            nonlocal fetch_count
            fetch_count += 1
            return [_sess("pi:s1", title="Fix bug", mtime=now - 50)]

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(lambda _t, _p: llm.LlmCallResult(ok=True, parsed={"decisions": {}})),
            session_fetcher=fetcher,
            title_loader=lambda: {},
            signature_prober=lambda: current_sig[0],
            clock=self.clock,
        )
        first = engine.refresh(force=False)
        self.assertEqual(fetch_count, 1)
        rev1 = first["revision"]

        second = engine.refresh(force=False)
        self.assertEqual(fetch_count, 1)
        self.assertEqual(second["actions"]["llm_skipped_reason"], "unchanged")
        self.assertEqual(second["revision"], rev1)

        # Changing signature triggers a real fetch again.
        current_sig[0] = "sidebar-snapshot.json:200:55:1"
        engine.refresh(force=False)
        self.assertEqual(fetch_count, 2)

    def test_bootstrap_preserves_original_group_name_casing_across_chunks(self) -> None:
        now = self.clock.now
        sessions = [_sess(f"claude:b{i}", title=f"Corral task {i}", mtime=now - i * 10) for i in range(14)]
        seen_prompts: list[str] = []

        def handler(track: str, prompt: str) -> llm.LlmCallResult:
            if track == "bootstrap":
                seen_prompts.append(prompt)
                n = len(re.findall(r'"sid":\s*"s\d+"', prompt))
                sids = [f"s{i}" for i in range(1, n + 1)]
                return llm.LlmCallResult(
                    ok=True,
                    parsed={
                        "groups": [{"name": "CorralSync", "desc": "Sync", "sids": sids}],
                        "unassigned": [],
                    },
                    model="fake",
                )
            return llm.LlmCallResult(ok=True, parsed={"merges": [], "desc_updates": {}}, model="fake")

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(handler),
            session_fetcher=lambda: sessions,
            title_loader=lambda: {},
            clock=self.clock,
        )
        engine.refresh(force=True)
        self.assertGreaterEqual(len(seen_prompts), 2)
        self.assertIn('"CorralSync"', seen_prompts[1])
        self.assertNotIn('"corralsync"', seen_prompts[1])

    def test_title_upgrade_unassigned_evicts_stale_fallback_assignment(self) -> None:
        now = self.clock.now
        state = self.store.load()
        state["groups"]["grp_1"] = state_machine.make_group_record(name="Corral", desc="Core", now=now - 500)
        state["assignments"]["pi:u1"] = {
            "group_id": "grp_1",
            "input_fp": "v1:old",
            "title_state": "fallback",
            "source": "llm",
            "pinned": False,
            "assigned_at": now - 500,
        }
        self.store.save_direct(state, now=now - 500)

        sessions = [_sess("pi:u1", title="Unrelated tax receipt", title_state="stable", mtime=now - 10)]

        def handler(track: str, _prompt: str) -> llm.LlmCallResult:
            if track == "fast":
                return llm.LlmCallResult(
                    ok=True,
                    parsed={"decisions": {"s1": {"action": "unassigned", "fit": "no_fit"}}},
                    model="fake",
                )
            return llm.LlmCallResult(ok=True, parsed={"reactivate": [], "create": [], "keep_unassigned": ["s1"]})

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(handler),
            session_fetcher=lambda: sessions,
            title_loader=lambda: {},
            clock=self.clock,
        )
        res = engine.refresh(force=False)
        saved = self.store.load()
        self.assertNotIn("pi:u1", saved["assignments"])
        self.assertIn("pi:u1", saved["unassigned_since"])
        self.assertEqual(len(res["snapshot"]["groups"]), 0)
        self.assertEqual(len(res["snapshot"]["fallback_recent"]), 1)

    def test_consolidate_rejects_merging_source_group_with_pinned_session(self) -> None:
        active_groups = {
            "grp_a": state_machine.make_group_record(name="Alpha", desc="A", now=100.0),
            "grp_b": state_machine.make_group_record(name="Beta", desc="B", now=100.0),
        }
        gid_map = {"g1": "grp_a", "g2": "grp_b"}
        validated, err = llm.validate_consolidate_response(
            {"merges": [{"target_gid": "g1", "source_gids": ["g2"]}], "desc_updates": {}},
            gid_map,
            active_groups,
            pinned_group_ids={"grp_b"},
        )
        self.assertIsNone(validated)
        self.assertEqual(err, "schema_rejected")

    def test_prompt_rows_include_distinct_latest_msg(self) -> None:
        now = self.clock.now
        raw = [
            {
                "key": "antigravity:s1",
                "runtime": "antigravity",
                "title": "Colab CLI 教学对比",
                "first_user_msg": "接入 Terminal MCP 后可以调用 google-colab-cli",
                "last_user": "我一个月1000的CU够跑多久？L4相当于哪款显卡？",
                "cwd": "/Users/test/Codes",
                "mtime": now - 60,
                "live": True,
                "attention": "none",
            },
            {
                "key": "antigravity:s2",
                "runtime": "antigravity",
                "title": "Same msg",
                "first_user_msg": "same prompt",
                "last_user": "same prompt",
                "cwd": "/Users/test/Codes",
                "mtime": now - 120,
                "live": True,
                "attention": "none",
            },
        ]
        active, _ = ingest.normalize_and_filter_sessions(raw, now=now)
        rows, _ = llm._session_prompt_rows(active, now=now)
        self.assertEqual(rows[0]["latest_msg"], "我一个月1000的CU够跑多久？L4相当于哪款显卡？")
        self.assertNotIn("latest_msg", rows[1])

    def test_consolidate_reassigns_and_evicts_misfits_respecting_pins(self) -> None:
        now = self.clock.now
        state = self.store.load()
        state["groups"]["grp_mcp"] = state_machine.make_group_record(
            name="Agent MCP", desc="Sandbox MCP server", now=now - 100
        )
        state["groups"]["grp_sync"] = state_machine.make_group_record(
            name="AgentSync", desc="AgentSync app", now=now - 100
        )
        state["assignments"]["pi:mcp1"] = {
            "group_id": "grp_mcp",
            "input_fp": "v1:1",
            "title_state": "stable",
            "source": "llm",
            "pinned": False,
            "assigned_at": now - 50,
        }
        state["assignments"]["pi:colab"] = {
            "group_id": "grp_mcp",
            "input_fp": "v1:2",
            "title_state": "stable",
            "source": "llm",
            "pinned": False,
            "assigned_at": now - 50,
        }
        state["assignments"]["pi:pinned_misfit"] = {
            "group_id": "grp_mcp",
            "input_fp": "v1:3",
            "title_state": "stable",
            "source": "llm",
            "pinned": True,
            "assigned_at": now - 50,
        }
        state["assignments"]["pi:sync_misfit"] = {
            "group_id": "grp_mcp",
            "input_fp": "v1:4",
            "title_state": "stable",
            "source": "llm",
            "pinned": False,
            "assigned_at": now - 50,
        }
        self.store.update_merged(lambda _cur: state, now=now)

        sessions = [
            _sess("pi:mcp1", title="Build terminal MCP", mtime=now - 10),
            _sess("pi:colab", title="Colab GPU billing", mtime=now - 20),
            _sess("pi:pinned_misfit", title="Pinned item", mtime=now - 30),
            _sess("pi:sync_misfit", title="AgentSync E2E", mtime=now - 40),
        ]

        def handler(track: str, prompt: str) -> llm.LlmCallResult:
            self.assertEqual(track, "consolidate")
            # Parse member sids from prompt so test does not hardcode ordering.
            payload_start = prompt.index("Groups:\n") + len("Groups:\n")
            groups_data = json.loads(prompt[payload_start:].strip())
            sid_by_title: dict[str, str] = {}
            gid_by_name: dict[str, str] = {}
            for g in groups_data:
                gid_by_name[g["name"]] = g["gid"]
                for m in g.get("members") or []:
                    sid_by_title[m["title"]] = m["sid"]
            return llm.LlmCallResult(
                ok=True,
                parsed={
                    "merges": [],
                    "desc_updates": {},
                    "reassignments": [
                        {"sid": sid_by_title["Colab GPU billing"], "target_gid": None},
                        {"sid": sid_by_title["Pinned item"], "target_gid": None},
                        {"sid": sid_by_title["AgentSync E2E"], "target_gid": gid_by_name["AgentSync"]},
                    ],
                },
                model="fake",
            )

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(handler),
            session_fetcher=lambda: sessions,
            title_loader=lambda: {},
            clock=self.clock,
        )
        res = engine.refresh(consolidate=True, force=True)
        saved = self.store.load()
        self.assertEqual(res["actions"]["reassignments"], 2)
        self.assertNotIn("pi:colab", saved["assignments"])
        self.assertIn("pi:colab", saved["unassigned_since"])
        self.assertEqual(saved["assignments"]["pi:pinned_misfit"]["group_id"], "grp_mcp")
        self.assertEqual(saved["assignments"]["pi:sync_misfit"]["group_id"], "grp_sync")

    def test_async_rpc_refresh_returns_immediately_and_pushes_event(self) -> None:
        import threading as _threading

        now = self.clock.now
        sessions = [
            _sess("pi:a1", title="Async refresh 1", mtime=now - 10),
            _sess("pi:a2", title="Async refresh 2", mtime=now - 20),
        ]
        emitted: list[dict[str, Any]] = []
        done = _threading.Event()

        def handler(track: str, _prompt: str) -> llm.LlmCallResult:
            if track == "flush":
                return llm.LlmCallResult(
                    ok=True,
                    parsed={
                        "reactivate": [],
                        "create": [{"name": "AsyncDomain", "desc": "Async", "sids": ["s1", "s2"]}],
                        "keep_unassigned": [],
                    },
                    model="fake",
                )
            return llm.LlmCallResult(ok=True, parsed={"decisions": {}}, model="fake")

        def on_emit(frame: dict[str, Any]) -> None:
            emitted.append(frame)
            if frame.get("event") is True and frame.get("channel") == "smartlist":
                if frame.get("data", {}).get("groups"):
                    done.set()

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(handler),
            session_fetcher=lambda: sessions,
            title_loader=lambda: {},
            clock=self.clock,
        )
        server = SmartlistRpcServer(engine, emit_fn=on_emit, poll_interval_sec=10.0)
        try:
            server.handle_request("smartlist.watch", {}, readonly=True)
            ack = server.handle_request("smartlist.refresh", {"force": True, "async": True}, readonly=False)
            self.assertTrue(ack["accepted"])
            self.assertTrue(ack["running"])
            self.assertTrue(done.wait(timeout=3.0), f"expected async push event, got {emitted}")
        finally:
            server.stop()

    def test_zero_sessions_refresh_skips_missing_config_failure_and_state_churn(self) -> None:
        transport = _ScriptedTransport(
            lambda _t, _p: llm.LlmCallResult(ok=False, error_reason="missing_config"),
            available=False,
        )
        engine = SmartlistEngine(
            store=self.store,
            transport=transport,
            session_fetcher=lambda: [],
            title_loader=lambda: {},
            signature_prober=lambda: "sidebar-snapshot.json:missing|session-attention.sqlite3:missing|titles.json:missing",
            clock=self.clock,
        )
        res1 = engine.refresh(force=False)
        self.assertEqual(res1["actions"]["llm_skipped_reason"], "no_work")
        self.assertIsNone(res1["snapshot"]["failure_state"]["reason"])
        self.assertEqual(res1["revision"], 0)
        self.assertFalse(self.store.groups_path.exists())

        res2 = engine.refresh(force=False)
        self.assertEqual(res2["actions"]["llm_skipped_reason"], "no_work")
        self.assertIsNone(res2["snapshot"]["failure_state"]["reason"])
        self.assertEqual(res2["revision"], 0)

    def test_async_rpc_refresh_emits_completion_event_even_when_snapshot_unchanged(self) -> None:
        import threading as _threading

        emitted: list[dict[str, Any]] = []
        done = _threading.Event()

        def on_emit(frame: dict[str, Any]) -> None:
            emitted.append(frame)
            if frame.get("event") is True and frame.get("channel") == "smartlist":
                done.set()

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(
                lambda _t, _p: llm.LlmCallResult(ok=False, error_reason="missing_config"),
                available=False,
            ),
            session_fetcher=lambda: [],
            title_loader=lambda: {},
            clock=self.clock,
        )
        server = SmartlistRpcServer(engine, emit_fn=on_emit, poll_interval_sec=10.0)
        try:
            server.handle_request("smartlist.watch", {}, readonly=True)
            ack = server.handle_request("smartlist.refresh", {"force": False, "async": True}, readonly=False)
            self.assertTrue(ack["accepted"])
            self.assertTrue(ack["running"])
            self.assertTrue(done.wait(timeout=3.0), f"expected completion event for unchanged snapshot, got {emitted}")
        finally:
            server.stop()

    def test_host_persisted_stable_order_prevents_mtime_jump_and_force_rebases(self) -> None:
        now = self.clock.now
        state = self.store.load()
        state["groups"]["grp_a"] = state_machine.make_group_record(name="Alpha", desc="A", now=now - 500)
        state["groups"]["grp_b"] = state_machine.make_group_record(name="Beta", desc="B", now=now - 600)
        state["assignments"]["pi:a1"] = {
            "group_id": "grp_a",
            "input_fp": "v1:a1",
            "title_state": "stable",
            "source": "llm",
            "pinned": False,
            "assigned_at": now - 500,
        }
        state["assignments"]["pi:a2"] = {
            "group_id": "grp_a",
            "input_fp": "v1:a2",
            "title_state": "stable",
            "source": "llm",
            "pinned": False,
            "assigned_at": now - 550,
        }
        state["assignments"]["pi:b1"] = {
            "group_id": "grp_b",
            "input_fp": "v1:b1",
            "title_state": "stable",
            "source": "llm",
            "pinned": False,
            "assigned_at": now - 600,
        }
        self.store.save_direct(state, now=now - 500, bump_revision=False)

        sessions_box = [
            [
                _sess("pi:a1", title="A1", mtime=now - 100, project="Alpha"),
                _sess("pi:a2", title="A2", mtime=now - 200, project="Alpha"),
                _sess("pi:b1", title="B1", mtime=now - 300, project="Beta"),
            ]
        ]
        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(lambda _t, _p: llm.LlmCallResult(ok=True, parsed={}), available=False),
            session_fetcher=lambda: list(sessions_box[0]),
            title_loader=lambda: {},
            clock=self.clock,
        )
        r1 = engine.refresh(force=False)
        self.assertEqual([g["id"] for g in r1["snapshot"]["groups"]], ["grp_a", "grp_b"])
        self.assertEqual([s["key"] for s in r1["snapshot"]["groups"][0]["sessions"]], ["pi:a1", "pi:a2"])
        rev1 = r1["revision"]

        # Minor live mtime tick (< 60s): order MUST stay locked AND revision MUST NOT churn.
        self.clock.advance(10.0)
        sessions_box[0] = [
            _sess("pi:a1", title="A1", mtime=now - 100, project="Alpha"),
            _sess("pi:a2", title="A2", mtime=now - 170, project="Alpha", live=True, attention="working"),
            _sess("pi:b1", title="B1", mtime=now - 260, project="Beta", live=True, attention="working"),
        ]
        r2 = engine.refresh(force=False)
        self.assertEqual([g["id"] for g in r2["snapshot"]["groups"]], ["grp_a", "grp_b"])
        self.assertEqual([s["key"] for s in r2["snapshot"]["groups"][0]["sessions"]], ["pi:a1", "pi:a2"])
        self.assertEqual(r2["revision"], rev1)

        # Resumed session jumping >= 60s ahead promotes naturally without needing force=True.
        self.clock.advance(10.0)
        sessions_box[0] = [
            _sess("pi:a1", title="A1", mtime=now - 100, project="Alpha"),
            _sess("pi:a2", title="A2", mtime=now + 5, project="Alpha", live=True, attention="working"),
            _sess("pi:b1", title="B1", mtime=now + 9, project="Beta", live=True, attention="working"),
        ]
        r3 = engine.refresh(force=False)
        self.assertEqual([g["id"] for g in r3["snapshot"]["groups"]], ["grp_b", "grp_a"])
        self.assertEqual([s["key"] for s in r3["snapshot"]["groups"][1]["sessions"]], ["pi:a2", "pi:a1"])

        # Explicit user refresh (force=True) also rebases order to current recency.
        r4 = engine.refresh(force=True)
        self.assertEqual([g["id"] for g in r4["snapshot"]["groups"]], ["grp_b", "grp_a"])
        self.assertEqual([s["key"] for s in r4["snapshot"]["groups"][1]["sessions"]], ["pi:a2", "pi:a1"])

    def test_legacy_frozen_state_without_seated_timestamps_auto_rebases(self) -> None:
        now = self.clock.now
        state = self.store.load()
        state["groups"]["grp_old"] = state_machine.make_group_record(name="Old", desc="O", now=now - 900)
        state["groups"]["grp_new"] = state_machine.make_group_record(name="New", desc="N", now=now - 900)
        # Simulate legacy frozen state: grp_old was stuck at index 0 despite grp_new being more recent.
        state["group_order"] = ["grp_old", "grp_new"]
        state["member_order"] = {"grp_old": ["pi:old_1", "pi:old_2"], "grp_new": ["pi:new_1"]}
        state.pop("order_group_ts", None)
        state.pop("order_member_ts", None)
        for key, gid in (("pi:old_1", "grp_old"), ("pi:old_2", "grp_old"), ("pi:new_1", "grp_new")):
            state["assignments"][key] = {
                "group_id": gid,
                "input_fp": f"v1:{key}",
                "title_state": "stable",
                "source": "llm",
                "pinned": False,
                "assigned_at": now - 900,
            }
        active, pinned = ingest.normalize_and_filter_sessions(
            [
                _sess("pi:old_1", title="Old 1", mtime=now - 500, project="Old"),
                _sess("pi:old_2", title="Old 2 (resumed)", mtime=now - 60, project="Old"),
                _sess("pi:new_1", title="New 1", mtime=now - 10, project="New"),
            ],
            now=now,
        )
        state_machine.sync_stable_order(state, active, now=now, pinned_active=pinned)
        self.assertEqual(state["group_order"], ["grp_new", "grp_old"])
        self.assertEqual(state["member_order"]["grp_old"], ["pi:old_2", "pi:old_1"])
        self.assertIn("pi:old_2", state["order_member_ts"])
        self.assertIn("grp_new", state["order_group_ts"])

    def test_cooldown_split_streak_does_not_churn_revision_or_disable_fast_path(self) -> None:
        now = self.clock.now
        state = self.store.load()
        grp = state_machine.make_group_record(name="Corral", desc="Core", now=now - 5000)
        grp["split_checked_count"] = 10
        grp["split_cooldown_until"] = now + 10_000
        state["groups"]["grp_big"] = grp
        state["split_streaks"] = {
            "grp_big": {"checks": 99, "first_seen_at": now - 1000, "last_seen_at": now - 10}
        }
        raw_sessions = []
        for i in range(10):
            skey = f"pi:s{i}"
            state["assignments"][skey] = {
                "group_id": "grp_big",
                "input_fp": f"v1:s{i}",
                "title_state": "stable",
                "source": "llm",
                "pinned": False,
                "assigned_at": now - 500 - i,
            }
            raw_sessions.append(_sess(skey, title=f"Task {i}", mtime=now - 100 - i, project="Corral"))
        self.store.save_direct(state, now=now - 50, bump_revision=False)

        fetch_calls = 0
        sig_box = ["sidebar-snapshot.json:100:50:1"]

        def fetch() -> list[dict[str, Any]]:
            nonlocal fetch_calls
            fetch_calls += 1
            return list(raw_sessions)

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(lambda _t, _p: llm.LlmCallResult(ok=True, parsed={}), available=False),
            session_fetcher=fetch,
            title_loader=lambda: {},
            signature_prober=lambda: sig_box[0],
            clock=self.clock,
        )
        r1 = engine.refresh(force=False)
        self.assertEqual(fetch_calls, 1)
        rev1 = r1["revision"]
        # Cooldown streak should be cleared rather than incremented forever.
        self.assertEqual(self.store.load()["split_streaks"], {})

        # Subsequent unchanged poll hits fast path and keeps revision constant.
        self.clock.advance(10.0)
        r2 = engine.refresh(force=False)
        self.assertEqual(fetch_calls, 1)
        self.assertEqual(r2["actions"]["llm_skipped_reason"], "unchanged")
        self.assertEqual(r2["revision"], rev1)

    def test_rpc_snapshot_sig_ignores_volatile_mtime_and_last_active_at(self) -> None:
        import copy as _copy

        base = {
            "schema_version": 1,
            "revision": 5,
            "generated_at": 1000.0,
            "groups": [
                {
                    "id": "grp_a",
                    "name": "Alpha",
                    "last_active_at": 900.0,
                    "sessions": [{"key": "pi:1", "title": "Fix", "mtime": 900.0, "live": True, "attention_kind": "working"}],
                }
            ],
            "staging_new": [],
            "fallback_recent": [],
            "pinned_active": [],
            "failure_state": {"reason": None},
        }
        ticked = _copy.deepcopy(base)
        ticked["generated_at"] = 1010.0
        ticked["groups"][0]["last_active_at"] = 1009.0
        ticked["groups"][0]["sessions"][0]["mtime"] = 1009.0
        self.assertEqual(SmartlistRpcServer._snapshot_sig(base), SmartlistRpcServer._snapshot_sig(ticked))

        # Real status change still changes the signature.
        status_changed = _copy.deepcopy(ticked)
        status_changed["groups"][0]["sessions"][0]["attention_kind"] = "unread"
        self.assertNotEqual(SmartlistRpcServer._snapshot_sig(base), SmartlistRpcServer._snapshot_sig(status_changed))

    def test_rpc_snapshot_sig_tracks_sections_order_and_ignores_volatile_section_fields(self) -> None:
        import copy as _copy

        base = {
            "schema_version": 1,
            "revision": 5,
            "generated_at": 1000.0,
            "groups": [],
            "staging_new": [],
            "fallback_recent": [],
            "pinned_active": [],
            "sections": [
                {
                    "id": "grp_a",
                    "name": "Alpha",
                    "kind": "topic",
                    "last_active_at": 900.0,
                    "sessions": [
                        {
                            "key": "pi:1",
                            "ref": "REF1",
                            "title": "Fix",
                            "mtime": 900.0,
                            "effective_active_at": 900.0,
                            "live": True,
                            "attention_kind": "working",
                        }
                    ],
                },
                {
                    "id": "__other__",
                    "name": "Other",
                    "kind": "other",
                    "last_active_at": 800.0,
                    "sessions": [
                        {
                            "key": "pi:2",
                            "ref": "REF2",
                            "title": "Loose",
                            "mtime": 800.0,
                            "effective_active_at": 800.0,
                            "live": False,
                            "attention_kind": "none",
                        }
                    ],
                },
            ],
            "failure_state": {"reason": None},
        }
        ticked = _copy.deepcopy(base)
        ticked["generated_at"] = 1010.0
        ticked["sections"][0]["last_active_at"] = 1009.0
        ticked["sections"][0]["sessions"][0]["mtime"] = 1009.0
        self.assertEqual(SmartlistRpcServer._snapshot_sig(base), SmartlistRpcServer._snapshot_sig(ticked))

        reordered = _copy.deepcopy(base)
        reordered["sections"] = list(reversed(reordered["sections"]))
        self.assertNotEqual(SmartlistRpcServer._snapshot_sig(base), SmartlistRpcServer._snapshot_sig(reordered))

        ref_changed = _copy.deepcopy(base)
        ref_changed["sections"][0]["sessions"][0]["ref"] = "REF-NEW"
        self.assertNotEqual(SmartlistRpcServer._snapshot_sig(base), SmartlistRpcServer._snapshot_sig(ref_changed))

        emptied = _copy.deepcopy(base)
        emptied["sections"] = []
        self.assertNotEqual(SmartlistRpcServer._snapshot_sig(base), SmartlistRpcServer._snapshot_sig(emptied))
        self.assertEqual(SmartlistRpcServer._snapshot_sig(emptied), SmartlistRpcServer._snapshot_sig({**emptied, "generated_at": 1011.0}))

    def test_unambiguous_project_cwd_preplaces_new_live_session_without_staging_bounce(self) -> None:
        now = self.clock.now
        state = self.store.load()
        state["groups"]["grp_wf"] = state_machine.make_group_record(name="Waterfallnotes", desc="Notes", now=now - 500)
        state["groups"]["grp_cr"] = state_machine.make_group_record(name="Corral", desc="CLI", now=now - 500)
        state["assignments"]["pi:wf1"] = {
            "group_id": "grp_wf",
            "input_fp": "v1:wf1",
            "title_state": "stable",
            "source": "llm",
            "pinned": False,
            "assigned_at": now - 400,
        }
        state["assignments"]["pi:cr1"] = {
            "group_id": "grp_cr",
            "input_fp": "v1:cr1",
            "title_state": "stable",
            "source": "llm",
            "pinned": False,
            "assigned_at": now - 400,
        }
        state["group_order"] = ["grp_cr", "grp_wf"]
        state["member_order"] = {"grp_cr": ["pi:cr1"], "grp_wf": ["pi:wf1"]}
        self.store.save_direct(state, now=now - 300, bump_revision=False)

        raw = [
            _sess("pi:wf1", title="Optimize canvas", mtime=now - 300, project="Waterfallnotes"),
            _sess("pi:cr1", title="Fix sidebar", mtime=now - 200, project="Corral"),
            # Brand-new live session in Waterfallnotes (not yet title-ready, fallback title).
            _sess(
                "claude:wf_new",
                title="Optimize layout",
                mtime=now - 2,
                project="Waterfallnotes",
                live=True,
                title_state="fallback",
            ),
        ]
        norm_active, norm_pinned = ingest.normalize_and_filter_sessions(raw, now=now)
        snap = state_machine.project_snapshot(self.store.load(), norm_active, norm_pinned, now=now)
        self.assertEqual(snap["staging_new"], [])
        self.assertEqual([g["id"] for g in snap["groups"]], ["grp_cr", "grp_wf"])
        self.assertEqual(
            [(section["id"], section["kind"]) for section in snap["sections"]],
            [("grp_cr", "topic"), ("grp_wf", "topic")],
        )
        wf_group = snap["groups"][1]
        self.assertEqual([s["key"] for s in wf_group["sessions"]], ["claude:wf_new", "pi:wf1"])
        wf_section = next(section for section in snap["sections"] if section["id"] == "grp_wf")
        self.assertEqual([s["key"] for s in wf_section["sessions"]], ["claude:wf_new", "pi:wf1"])

    def test_idle_host_fallback_window_groups_weekend_sessions_when_36h_empty(self) -> None:
        now = self.clock.now
        # Simulate Monday morning: latest sessions are 65h old (Friday evening),
        # plus one 20-day-old session outside the 14-day fallback window.
        raw = [
            _sess("pi:fri1", title="撰写周报", mtime=now - 65 * 3600, project="Codes"),
            _sess("pi:fri2", title="检查周报定时任务", mtime=now - 66 * 3600, project="Codes"),
            _sess("pi:old", title="Ancient task", mtime=now - 20 * 24 * 3600, project="Codes"),
        ]
        norm_active, norm_pinned = ingest.normalize_and_filter_sessions(raw, now=now)
        self.assertEqual([s["key"] for s in norm_active], ["pi:fri1", "pi:fri2"])
        self.assertEqual(norm_pinned, [])

        def handler(track: str, _prompt: str) -> llm.LlmCallResult:
            if track == "flush":
                return llm.LlmCallResult(
                    ok=True,
                    parsed={
                        "reactivate": [],
                        "create": [{"name": "周报自动化", "desc": "周报撰写与定时任务", "sids": ["s1", "s2"]}],
                        "keep_unassigned": [],
                    },
                    model="fake",
                )
            return llm.LlmCallResult(ok=True, parsed={"decisions": {}}, model="fake")

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(handler),
            session_fetcher=lambda: list(raw),
            title_loader=lambda: {},
            clock=self.clock,
        )
        res = engine.refresh(force=True)
        snap = res["snapshot"]
        self.assertEqual(len(snap["groups"]), 1)
        self.assertEqual(snap["groups"][0]["name"], "周报自动化")
        self.assertEqual([s["key"] for s in snap["groups"][0]["sessions"]], ["pi:fri1", "pi:fri2"])

    def test_async_rpc_refresh_emits_refreshing_true_then_false_on_completion(self) -> None:
        import threading as _threading

        now = self.clock.now
        sessions = [
            _sess("pi:r1", title="Task 1", mtime=now - 10),
            _sess("pi:r2", title="Task 2", mtime=now - 20),
        ]
        emitted: list[dict[str, Any]] = []
        done = _threading.Event()

        def handler(track: str, _prompt: str) -> llm.LlmCallResult:
            if track == "flush":
                return llm.LlmCallResult(
                    ok=True,
                    parsed={
                        "reactivate": [],
                        "create": [{"name": "Work", "desc": "Work", "sids": ["s1", "s2"]}],
                        "keep_unassigned": [],
                    },
                    model="fake",
                )
            return llm.LlmCallResult(ok=True, parsed={"decisions": {}}, model="fake")

        def on_emit(frame: dict[str, Any]) -> None:
            emitted.append(frame)
            if frame.get("event") is True and frame.get("channel") == "smartlist":
                if frame.get("data", {}).get("refreshing") is False:
                    done.set()

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(handler),
            session_fetcher=lambda: sessions,
            title_loader=lambda: {},
            clock=self.clock,
        )
        server = SmartlistRpcServer(engine, emit_fn=on_emit, poll_interval_sec=10.0)
        try:
            watch_snap = server.handle_request("smartlist.watch", {}, readonly=True)
            self.assertFalse(watch_snap["refreshing"])
            ack = server.handle_request("smartlist.refresh", {"force": True, "async": True}, readonly=False)
            self.assertTrue(ack["running"])
            self.assertTrue(ack["snapshot"]["refreshing"])
            self.assertTrue(done.wait(timeout=3.0), f"expected final refreshing=false push, got {emitted}")
            final_events = [
                f for f in emitted if f.get("event") is True and f.get("channel") == "smartlist"
            ]
            self.assertTrue(final_events)
            self.assertFalse(final_events[-1]["data"]["refreshing"])
        finally:
            server.stop()

    def test_probe_and_temp_e2e_sessions_filtered_at_ingest(self) -> None:
        now = self.clock.now
        raw = [
            _sess("pi:echo", title="ASTRA-OK echo test", user_intent="Reply with exactly: ASTRA-OK", mtime=now - 10),
            {
                **_sess("codex:e2e", title="Verify streaming", user_intent="Check stream", mtime=now - 20),
                "cwd": "/private/var/folders/vh/xyz/T/corral-e2e-codex-cwd-zo1zbfmn",
            },
            {
                **_sess("pi:steer", title="Delivery test", user_intent="Run delivery", mtime=now - 30),
                "cwd": "/private/var/folders/vh/xyz/T/cr-steer-accept-qp7s9ljx/pi",
            },
            _sess("pi:real", title="Fix sidebar layout", user_intent="Adjust sidebar spacing", mtime=now - 40),
        ]
        active, _ = ingest.normalize_and_filter_sessions(raw, now=now)
        self.assertEqual([s["key"] for s in active], ["pi:real"])

    def test_flush_demotes_singleton_and_rogue_split_creates_without_failing_batch(self) -> None:
        sid_map = {"s1": "pi:1", "s2": "pi:2", "s3": "pi:3", "s4": "pi:4", "s5": "pi:5"}
        gid_map = {"g1": "grp_dormant"}
        validated, err = llm.validate_flush_response(
            {
                "reactivate": [{"gid": "g1", "sids": ["s1"]}],
                "create": [
                    {"name": "Forenote", "desc": "Forenote app", "sids": ["s2", "s3"]},
                    {"name": "NeatSwitch Drag", "desc": "Single task", "sids": ["s4"]},
                    {"name": "Corral · Fake Child", "desc": "Rogue child", "sids": ["s5"]},
                ],
                "keep_unassigned": [],
            },
            sid_map,
            gid_map,
            blocked_parent_prefixes=["Corral"],
        )
        self.assertIsNone(err)
        assert validated is not None
        self.assertEqual(len(validated["reactivate"]), 1)
        self.assertEqual([c["name"] for c in validated["create"]], ["Forenote"])
        self.assertEqual(set(validated["keep_unassigned"]), {"pi:4", "pi:5"})

    def test_flush_trigger_ignores_already_flushed_old_unassigned_sessions(self) -> None:
        now = self.clock.now
        state = self.store.load()
        state["groups"]["grp_a"] = state_machine.make_group_record(name="Corral", desc="Corral", now=now - 5000)
        state["assignments"]["pi:a1"] = {
            "group_id": "grp_a",
            "input_fp": "v1:a1",
            "title_state": "stable",
            "source": "llm",
            "pinned": False,
            "assigned_at": now - 5000,
        }
        old1 = _sess("pi:old1", title="Chrome cleanup", mtime=now - 3600)
        old2 = _sess("pi:old2", title="Shell gate", mtime=now - 3500)
        norm_old, _ = ingest.normalize_and_filter_sessions([old1, old2], now=now)
        for s in norm_old:
            state["unassigned_since"][s["key"]] = now - 3600
            state["unassigned_fp"][s["key"]] = s["input_fp"]
            state["unassigned_flushed_fp"][s["key"]] = s["input_fp"]
        self.store.save_direct(state, now=now - 100)

        sessions = [
            _sess("pi:a1", title="Corral work", mtime=now - 100),
            old1,
            old2,
            _sess("pi:new1", title="One-off icon design", mtime=now - 60),
        ]
        tracks: list[str] = []

        def handler(track: str, _prompt: str) -> llm.LlmCallResult:
            tracks.append(track)
            if track == "fast":
                return llm.LlmCallResult(
                    ok=True,
                    parsed={"decisions": {"s1": {"action": "unassigned", "fit": "no_fit"}}},
                    model="fake",
                )
            return llm.LlmCallResult(
                ok=True,
                parsed={"reactivate": [], "create": [], "keep_unassigned": ["s1", "s2", "s3"]},
                model="fake",
            )

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(handler),
            session_fetcher=lambda: list(sessions),
            title_loader=lambda: {},
            clock=self.clock,
        )
        # Only 1 brand-new unflushed session (age 0s): must run fast ONLY, NOT flush immediately.
        engine.refresh(force=False)
        self.assertEqual(tracks, ["fast"])

        # After 6 minutes, the single unflushed session ages past FLUSH_MAX_AGE_SECONDS -> flush runs once.
        self.clock.advance(360)
        engine.refresh(force=False)
        self.assertEqual(tracks, ["fast", "flush"])

    def test_consolidate_merges_shrunk_sibling_subgroups_and_collapses_single_child_parent(self) -> None:
        now = self.clock.now
        state = self.store.load()
        state["groups"]["grp_p"] = state_machine.make_group_record(name="Corral", desc="Corral", now=now - 5000)
        state["groups"]["grp_p"]["status"] = "split"
        state["groups"]["grp_p"]["last_split_at"] = now - 3600
        state["groups"]["grp_p"]["split_children"] = ["grp_c1", "grp_c2"]
        state["groups"]["grp_c1"] = state_machine.make_group_record(
            name="Corral · UI", desc="UI", now=now - 4000, parent_domain_id="grp_p", parent_domain_name="Corral"
        )
        state["groups"]["grp_c2"] = state_machine.make_group_record(
            name="Corral · Shortcuts", desc="Keys", now=now - 4000, parent_domain_id="grp_p", parent_domain_name="Corral"
        )
        for skey, gid in [("pi:s1", "grp_c1"), ("pi:s2", "grp_c1"), ("pi:s3", "grp_c2")]:
            state["assignments"][skey] = {
                "group_id": gid,
                "input_fp": f"v1:{skey}",
                "title_state": "stable",
                "source": "llm",
                "pinned": False,
                "assigned_at": now - 100,
            }
        self.store.save_direct(state, now=now - 50)

        sessions = [
            _sess("pi:s1", title="UI 1", mtime=now - 10),
            _sess("pi:s2", title="UI 2", mtime=now - 20),
            _sess("pi:s3", title="Shortcut fix", mtime=now - 30),
        ]

        def handler(track: str, prompt: str) -> llm.LlmCallResult:
            self.assertEqual(track, "consolidate")
            payload = json.loads(prompt.split("Groups:\n", 1)[-1].strip())
            gid_by_name = {g["name"]: g["gid"] for g in payload}
            return llm.LlmCallResult(
                ok=True,
                parsed={
                    "merges": [{"target_gid": gid_by_name["Corral · UI"], "source_gids": [gid_by_name["Corral · Shortcuts"]]}],
                    "desc_updates": {},
                    "reassignments": [],
                },
                model="fake",
            )

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(handler),
            session_fetcher=lambda: sessions,
            title_loader=lambda: {},
            clock=self.clock,
        )
        res = engine.refresh(consolidate=True, force=True)
        self.assertEqual(res["actions"]["merges"], 1)
        # Only 1 child left after merge -> parent auto-collapses cleanly back to root "Corral".
        self.assertIn("grp_p", res["actions"]["collapses"])
        self.assertEqual([g["id"] for g in res["snapshot"]["groups"]], ["grp_p"])
        self.assertEqual(res["snapshot"]["groups"][0]["session_count"], 3)

    def test_fragmentation_triggers_early_consolidation_and_name_updates(self) -> None:
        now = self.clock.now
        state = self.store.load()
        state["last_consolidation_at"] = now - 3600  # 1h ago (< 6h regular, >= 30m fragmentation cooldown)
        sessions = []
        for i in range(1, 7):
            gid = f"grp_{i}"
            state["groups"][gid] = state_machine.make_group_record(
                name=f"App{i} Bug Fix", desc=f"Bug {i}", now=now - 1000
            )
            skey = f"pi:f{i}"
            state["assignments"][skey] = {
                "group_id": gid,
                "input_fp": f"v1:f{i}",
                "title_state": "stable",
                "source": "llm",
                "pinned": False,
                "assigned_at": now - 1000,
            }
            sessions.append(_sess(skey, title=f"Fix {i}", mtime=now - i * 10))
        self.store.save_direct(state, now=now - 100)

        tracks: list[str] = []

        def handler(track: str, prompt: str) -> llm.LlmCallResult:
            tracks.append(track)
            payload = json.loads(prompt.split("Groups:\n", 1)[-1].strip())
            g1 = payload[0]["gid"]
            g2 = payload[1]["gid"]
            return llm.LlmCallResult(
                ok=True,
                parsed={
                    "merges": [{"target_gid": g1, "source_gids": [g2]}],
                    "desc_updates": {},
                    "name_updates": {g1: "App1"},
                    "reassignments": [],
                },
                model="fake",
            )

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(handler),
            session_fetcher=lambda: sessions,
            title_loader=lambda: {},
            clock=self.clock,
        )
        res = engine.refresh(force=False)
        self.assertEqual(tracks, ["consolidate"])
        self.assertEqual(res["actions"]["merges"], 1)
        self.assertEqual(self.store.load()["groups"]["grp_1"]["name"], "App1")

    def test_post_bootstrap_dissolves_singleton_groups_into_fallback_recent(self) -> None:
        now = self.clock.now
        sessions = [_sess(f"claude:b{i}", title=f"Task {i}", mtime=now - i * 30) for i in range(1, 15)]

        def handler(track: str, prompt: str) -> llm.LlmCallResult:
            if track == "bootstrap":
                sids = re.findall(r'"sid":\s*"(s\d+)"', prompt)
                if len(sids) >= 9:
                    return llm.LlmCallResult(
                        ok=True,
                        parsed={
                            "groups": [
                                {"name": "Corral", "desc": "Corral work", "sids": sids[:-1]},
                                {"name": "OneOffSingleton", "desc": "Lone task", "sids": [sids[-1]]},
                            ],
                            "unassigned": [],
                        },
                        model="fake",
                    )
                return llm.LlmCallResult(
                    ok=True,
                    parsed={
                        "groups": [{"name": "Corral", "desc": "Corral work", "sids": sids}],
                        "unassigned": [],
                    },
                    model="fake",
                )
            return llm.LlmCallResult(ok=True, parsed={"merges": [], "desc_updates": {}}, model="fake")

        engine = SmartlistEngine(
            store=self.store,
            transport=_ScriptedTransport(handler),
            session_fetcher=lambda: sessions,
            title_loader=lambda: {},
            clock=self.clock,
        )
        res = engine.refresh(force=True)
        snap = res["snapshot"]
        self.assertEqual([g["name"] for g in snap["groups"]], ["Corral"])
        self.assertEqual(snap["groups"][0]["session_count"], 13)
        self.assertEqual(len(snap["fallback_recent"]), 1)
        saved = self.store.load()
        self.assertTrue(all(g["name"] != "OneOffSingleton" for g in saved["groups"].values()))

    def test_local_cli_transport_falls_through_failed_runtime_and_remembers_working_one(self) -> None:
        transport = llm.LocalCliLlmTransport()
        attempts: list[str] = []

        def fake_which(exe: str) -> str | None:
            return f"/fake/bin/{exe}" if exe in {"claude", "pi"} else None

        def fake_run_ephemeral(
            argv: list[str],
            prompt: str,
            timeout: int,
            cwd: Path,
            env: dict[str, str],
        ) -> str | None:
            exe = Path(argv[0]).name
            attempts.append(exe)
            if exe == "claude":
                return None  # e.g. claude installed but not logged in
            return '{"groups": [], "unassigned": []}'

        with (
            mock.patch.object(llm.shutil, "which", side_effect=fake_which),
            mock.patch.object(llm, "_run_ephemeral_cli", side_effect=fake_run_ephemeral),
            mock.patch.object(llm, "config_dir", return_value=Path(self.tmp.name)),
        ):
            r1 = transport.complete("test prompt", track="fast")
            self.assertTrue(r1.ok)
            self.assertEqual(r1.model, "pi")
            self.assertEqual(attempts, ["claude", "pi"])

            # Second call starts directly with remembered working runtime (`pi`).
            attempts.clear()
            r2 = transport.complete("test prompt 2", track="fast")
            self.assertTrue(r2.ok)
            self.assertEqual(r2.model, "pi")
            self.assertEqual(attempts, ["pi"])

    def test_dynamic_working_set_scales_with_activity_and_retires_prior_wave(self) -> None:
        now = self.clock.now

        # 1. Quiet day: 4 sessions across 18h are all retained (no forced trimming).
        quiet = [
            _sess("pi:q0", title="Quiet active", mtime=now - 600, live=True, attention="working"),
            _sess("pi:q1", title="Quiet 1.5h", mtime=now - 5400),
            _sess("pi:q2", title="Quiet 3h", mtime=now - 3 * 3600),
            _sess("pi:q3", title="Quiet 18h", mtime=now - 18 * 3600),
        ]
        active_quiet, _ = ingest.normalize_and_filter_sessions(quiet, now=now)
        self.assertEqual([s["key"] for s in active_quiet], ["pi:q0", "pi:q1", "pi:q2", "pi:q3"])

        # 2. Busy afternoon after 10h sleep gap: current wave (10 sessions) retires yesterday's finished wave (20 sessions).
        today_wave = [
            _sess(f"pi:t{i}", title=f"Today task {i}", mtime=now - (i + 1) * 600, project="Corral")
            for i in range(10)
        ]
        yesterday_wave = [
            _sess(f"pi:y{i}", title=f"Yesterday task {i}", mtime=now - (14 * 3600 + i * 600), project="Corral")
            for i in range(20)
        ]
        active_busy, _ = ingest.normalize_and_filter_sessions(today_wave + yesterday_wave, now=now)
        busy_keys = {s["key"] for s in active_busy}
        self.assertTrue({f"pi:t{i}" for i in range(10)}.issubset(busy_keys))
        self.assertFalse(any(k.startswith("pi:y") for k in busy_keys))

        # 3. Morning resumption (17h idle, 0 new sessions): prior wave's tail stays visible for resumption.
        morning_now = now + 17 * 3600
        active_morning, _ = ingest.normalize_and_filter_sessions(today_wave, now=morning_now)
        self.assertEqual(len(active_morning), 10)

        # 4. Early ramp-up (3 new sessions after 10h gap < min wave threshold 6): preserves recent prior wave tail.
        ramp_now = now + 10 * 3600
        new_three = [
            _sess(f"pi:n{i}", title=f"Morning start {i}", mtime=ramp_now - (i + 1) * 600, live=True)
            for i in range(3)
        ]
        active_ramp, _ = ingest.normalize_and_filter_sessions(new_three + today_wave, now=ramp_now)
        ramp_keys = {s["key"] for s in active_ramp}
        self.assertTrue({"pi:n0", "pi:n1", "pi:n2"}.issubset(ramp_keys))
        self.assertTrue(any(k.startswith("pi:t") for k in ramp_keys))

        # 5. Open-loop exemption + safety cap: working/waiting/unread never dropped even with 55 open-loop items.
        open_loop_burst = [
            _sess(
                f"pi:ol{i}",
                title=f"Open loop {i}",
                mtime=now - (i + 1) * 60,
                live=(i % 3 != 2),
                attention=("working" if i % 3 == 0 else ("waiting" if i % 3 == 1 else "unread")),
            )
            for i in range(55)
        ]
        active_open, _ = ingest.normalize_and_filter_sessions(open_loop_burst, now=now)
        self.assertEqual(len(active_open), 55)
        self.assertEqual(ingest.DEFAULT_MAX_ACTIVE_SESSIONS, 48)

        # 6. Idle-host 14d fallback caps at DEFAULT_FALLBACK_MAX_ACTIVE_SESSIONS (15) and trims stale waves.
        weekend_idle = [
            _sess(f"pi:w{i}", title=f"Weekend task {i}", mtime=now - (48 * 3600 + i * 300), project="Corral")
            for i in range(40)
        ]
        active_fallback, _ = ingest.normalize_and_filter_sessions(weekend_idle, now=now)
        self.assertLessEqual(len(active_fallback), ingest.DEFAULT_FALLBACK_MAX_ACTIVE_SESSIONS)
        self.assertEqual(ingest.DEFAULT_FALLBACK_MAX_ACTIVE_SESSIONS, 15)

    def test_dynamic_activation_double_threshold_hysteresis_prevents_boundary_flicker(self) -> None:
        now = self.clock.now
        # Construct 26 tight finished sessions: around rank 22..25 scores sit in the [0.20, 0.28) hysteresis band.
        raw = [
            _sess(f"pi:h{i:02d}", title=f"Burst item {i}", mtime=now - (i + 1) * 60, project="Corral")
            for i in range(28)
        ]
        fresh_active, _ = ingest.normalize_and_filter_sessions(raw, now=now, previously_active_keys=None)
        fresh_keys = {s["key"] for s in fresh_active}
        # Rank 23: 2^(-23/12) * ~0.996 = ~0.264 -> below enter (0.28), above exit (0.20).
        self.assertNotIn("pi:h23", fresh_keys)
        # When already in the active working set, hysteresis keeps pi:h23 until it drops below exit (0.20).
        held_active, _ = ingest.normalize_and_filter_sessions(
            raw,
            now=now,
            previously_active_keys=fresh_keys | {"pi:h23", "pi:h27"},
        )
        held_keys = {s["key"] for s in held_active}
        self.assertIn("pi:h23", held_keys)
        # Rank 27: 2^(-27/12) = ~0.210 -> still >= 0.20, push it past 2h rel_age so score drops < 0.20.
        raw_aged = list(raw)
        raw_aged[-1] = _sess("pi:h27", title="Burst item 27", mtime=now - 3 * 3600, project="Corral")
        after_drop, _ = ingest.normalize_and_filter_sessions(
            raw_aged,
            now=now,
            previously_active_keys=held_keys,
        )
        self.assertNotIn("pi:h27", {s["key"] for s in after_drop})

    def test_empty_live_placeholder_expires_after_15_minutes(self) -> None:
        now = self.clock.now
        fresh_blank = {
            "key": "antigravity:blank_fresh",
            "runtime": "antigravity",
            "title": "Antigravity · 新会话",
            "mtime": now - 5 * 60,
            "live": True,
            "initiated_by": "human",
        }
        stale_blank = {
            "key": "antigravity:blank_stale",
            "runtime": "antigravity",
            "title": "Antigravity · 新会话",
            "mtime": now - 20 * 60,
            "live": True,
            "initiated_by": "human",
        }
        active, _ = ingest.normalize_and_filter_sessions([fresh_blank, stale_blank], now=now)
        self.assertEqual([s["key"] for s in active], ["antigravity:blank_fresh"])

    def test_cold_singleton_topic_folds_into_other_while_preserving_assignment(self) -> None:
        now = self.clock.now
        state = self.store.load()
        state["groups"]["grp_cold"] = state_machine.make_group_record(name="Cold Topic", desc="Old chore", now=now - 7200)
        state["groups"]["grp_fresh"] = state_machine.make_group_record(name="Fresh Topic", desc="Recent chore", now=now - 600)
        state["groups"]["grp_live"] = state_machine.make_group_record(name="Live Topic", desc="Live chore", now=now - 7200)
        state["groups"]["grp_locked"] = state_machine.make_group_record(name="Locked Topic", desc="Pinned name", now=now - 7200)
        state["groups"]["grp_locked"]["locked_name"] = True
        for key, gid in (
            ("pi:cold1", "grp_cold"),
            ("pi:fresh1", "grp_fresh"),
            ("pi:live1", "grp_live"),
            ("pi:locked1", "grp_locked"),
        ):
            state["assignments"][key] = {
                "group_id": gid,
                "input_fp": f"v1:{key}",
                "title_state": "stable",
                "source": "llm",
                "pinned": False,
                "assigned_at": now - 7200,
            }
        raw = [
            _sess("pi:cold1", title="Old finished chore", mtime=now - 2 * 3600, live=False, attention="none"),
            _sess("pi:fresh1", title="Just finished chore", mtime=now - 10 * 60, live=False, attention="none"),
            _sess("pi:live1", title="Old live chore", mtime=now - 2 * 3600, live=True, attention="none"),
            _sess("pi:locked1", title="Old locked chore", mtime=now - 2 * 3600, live=False, attention="none"),
        ]
        active, pinned = ingest.normalize_and_filter_sessions(raw, now=now)
        snap = state_machine.project_snapshot(state, active, pinned, now=now)
        topic_ids = {sec["id"] for sec in snap["sections"] if sec["kind"] == "topic"}
        self.assertNotIn("grp_cold", topic_ids)
        self.assertEqual(topic_ids, {"grp_fresh", "grp_live", "grp_locked"})
        other_sec = next(sec for sec in snap["sections"] if sec["kind"] == "other")
        self.assertEqual([s["key"] for s in other_sec["sessions"]], ["pi:cold1"])
        # Underlying assignment is preserved; adding a second session restores grp_cold automatically.
        self.assertEqual(state["assignments"]["pi:cold1"]["group_id"], "grp_cold")
        state["assignments"]["pi:cold2"] = {
            "group_id": "grp_cold",
            "input_fp": "v1:pi:cold2",
            "title_state": "stable",
            "source": "llm",
            "pinned": False,
            "assigned_at": now - 60,
        }
        raw2 = raw + [_sess("pi:cold2", title="Follow-up chore", mtime=now - 60, live=True, attention="working")]
        active2, pinned2 = ingest.normalize_and_filter_sessions(raw2, now=now)
        snap2 = state_machine.project_snapshot(state, active2, pinned2, now=now)
        topic_ids2 = {sec["id"] for sec in snap2["sections"] if sec["kind"] == "topic"}
        self.assertIn("grp_cold", topic_ids2)


if __name__ == "__main__":
    unittest.main()
