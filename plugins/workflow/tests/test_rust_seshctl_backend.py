"""Tests for the native Rust ``seshctl`` CLI backend in ``corral_workflow.engine``."""

from __future__ import annotations

import asyncio
import json
import os
import sqlite3
import stat
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from corral_workflow.engine import AgentSessionRef, LocalControllerBackend, _SeshCtlError
from corral_workflow.state_bridge import seshctl_bin
from corral_workflow.store import WorkflowStore


def _write_fake_seshctl(script_dir: Path, log_path: Path) -> Path:
    """Write a small Python executable that mimics Rust ``seshctl`` JSON envelopes."""
    shim = script_dir / "fake-seshctl"
    shim.write_text(
        f"""#!{sys.executable}
import json, os, sys
from pathlib import Path

args = sys.argv[1:]
stdin_text = sys.stdin.read() if not sys.stdin.isatty() else ""
log_file = Path({str(log_path)!r})
with log_file.open("a", encoding="utf-8") as fh:
    fh.write(json.dumps({{"args": args, "stdin": stdin_text, "live_sock": os.environ.get("SESHCTL_LIVE_STREAM_SOCKET", "")}}) + "\\n")

mode = os.environ.get("FAKE_SESHCTL_MODE", "ok")
if args[:2] == ["doctor", "--json"]:
    if mode == "doctor_acp":
        print(json.dumps({{
            "ok": True,
            "data": {{
                "inbound_acp": [
                    {{"runtime": "opencode", "enabled": True, "available": True}},
                    {{"runtime": "antigravity", "enabled": True, "available": True}},
                    {{"runtime": "codex", "enabled": True, "available": False}},
                    {{"runtime": "cursor", "enabled": False, "available": False}},
                ]
            }},
        }}))
        sys.exit(0)
    print(json.dumps({{"ok": False, "error": {{"code": "usage_error", "message": "doctor disabled in fake"}}}}))
    sys.exit(2)
if args[:2] == ["session", "create"]:
    print(json.dumps({{
        "ok": True,
        "data": {{
            "session": {{
                "id": "ses_local_42",
                "runtime": "codex",
                "cwd": "/tmp/proj",
                "native_id": None,
                "instance_id": "inst_keepalive_42",
            }}
        }},
    }}))
    sys.exit(0)
if args[:2] == ["session", "resume"]:
    if mode == "resume_conflict":
        print(json.dumps({{
            "ok": False,
            "error": {{"code": "conflict", "message": "cwd mismatch"}},
        }}))
        sys.exit(4)
    if mode == "resume_wrong_runtime":
        print(json.dumps({{
            "ok": True,
            "data": {{
                "session": {{
                    "id": "ses_local_42",
                    "runtime": "claude",
                    "cwd": "/tmp/proj",
                    "native_id": "nat_42",
                    "instance_id": "inst_keepalive_42",
                }}
            }},
        }}))
        sys.exit(0)
    print(json.dumps({{
        "ok": True,
        "data": {{
            "session": {{
                "id": "ses_local_42",
                "runtime": "codex",
                "cwd": "/tmp/proj",
                "native_id": "nat_42",
                "instance_id": "inst_keepalive_42",
            }}
        }},
    }}))
    sys.exit(0)
if args[:2] == ["run", "submit"]:
    print(json.dumps({{
        "ok": True,
        "data": {{"run": {{"run_id": "run_99", "request_id": "req_1"}}}},
    }}))
    sys.exit(0)
if args[:2] == ["run", "wait"]:
    if mode == "wait_timeout":
        print(json.dumps({{
            "ok": False,
            "error": {{"code": "wait_timeout", "message": "timed out"}},
        }}))
        sys.exit(6)
    print(json.dumps({{
        "ok": True,
        "data": {{
            "run": {{
                "run_id": "run_99",
                "state": "completed",
                "final_response": "done via rust seshctl",
                "evidence": "seshkit",
                "error": None,
            }}
        }},
    }}))
    sys.exit(0)
if args[:2] == ["session", "close"]:
    print(json.dumps({{"ok": True, "data": {{"status": "closed"}}}}))
    sys.exit(0)

print(json.dumps({{"ok": False, "error": {{"code": "usage_error", "message": "unexpected args"}}}}))
sys.exit(2)
""",
        encoding="utf-8",
    )
    shim.chmod(shim.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return shim


class RustSeshCtlBackendTests(unittest.TestCase):
    def test_lifecycle_passes_actor_auto_approve_stdin_and_works_without_python_seshctl(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "wf"
            store = WorkflowStore(root)
            log_path = Path(tmp) / "calls.jsonl"
            shim = _write_fake_seshctl(Path(tmp), log_path)
            backend = LocalControllerBackend(store, seshctl_path=str(shim))

            async def _exercise() -> None:
                # Block any legacy Python `seshctl` import to prove zero dependency.
                with mock.patch.dict(sys.modules, {"seshctl": None, "seshctl.controller": None}):
                    sess = await backend.create_session(
                        runtime="codex",
                        cwd="/tmp/proj",
                        model="gpt-5",
                        wf_id="wf_1",
                        node_id="node_1",
                        actor="workflow:wf_1:node_1",
                    )
                    self.assertEqual(sess.session_id, "ses_local_42")
                    self.assertEqual(sess.keepalive_name, "inst_keepalive_42")

                    outcome = await backend.run_turn(
                        sess,
                        prompt="line 1\nline 2 with --flags",
                        request_id="wf_1:node_1:a1",
                        timeout=45.0,
                        actor="workflow:wf_1:node_1",
                    )
                    self.assertEqual(outcome.state, "completed")
                    self.assertEqual(outcome.final_response, "done via rust seshctl")
                    self.assertTrue(outcome.had_tool_activity)

                    await backend.close_session(sess, actor="workflow:wf_1:node_1")

            asyncio.run(_exercise())

            calls = [json.loads(line) for line in log_path.read_text(encoding="utf-8").splitlines() if json.loads(line)["args"][:1] != ["doctor"]]
            self.assertEqual(len(calls), 4)
            self.assertTrue(calls[0]["live_sock"].endswith("live-stream.sock"))
            create_args = calls[0]["args"]
            self.assertIn("--auto-approve", create_args)
            self.assertIn("--actor", create_args)
            self.assertEqual(create_args[create_args.index("--actor") + 1], "workflow:wf_1:node_1")
            self.assertEqual(create_args[create_args.index("--namespace") + 1], "workflow")
            self.assertEqual(create_args[create_args.index("--root") + 1], str(root / "control"))
            self.assertEqual(create_args[create_args.index("--model") + 1], "gpt-5")
            self.assertNotIn("--backend", create_args)

            submit_call = calls[1]
            self.assertIn("--prompt-file", submit_call["args"])
            self.assertIn("--auto-approve", submit_call["args"])
            self.assertEqual(submit_call["args"][submit_call["args"].index("--prompt-file") + 1], "-")
            self.assertEqual(submit_call["stdin"], "line 1\nline 2 with --flags")
            self.assertNotIn("line 1", " ".join(submit_call["args"]))

            close_args = calls[3]["args"]
            self.assertEqual(close_args[close_args.index("--actor") + 1], "workflow:wf_1:node_1")

    def test_opt_in_acp_runtimes_passes_backend_acp_only_for_selected_runtime(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "wf"
            store = WorkflowStore(root)
            log_path = Path(tmp) / "calls.jsonl"
            shim = _write_fake_seshctl(Path(tmp), log_path)
            backend = LocalControllerBackend(store, seshctl_path=str(shim), acp_runtimes={"opencode"})

            async def _exercise() -> None:
                await backend.create_session(
                    runtime="opencode",
                    cwd="/tmp/proj",
                    model=None,
                    wf_id="wf_acp",
                    node_id="n1",
                    actor="workflow:wf_acp:n1",
                )
                await backend.create_session(
                    runtime="codex",
                    cwd="/tmp/proj",
                    model=None,
                    wf_id="wf_acp",
                    node_id="n2",
                    actor="workflow:wf_acp:n2",
                )

            asyncio.run(_exercise())
            calls = [json.loads(line) for line in log_path.read_text(encoding="utf-8").splitlines()]
            self.assertIn("--backend", calls[0]["args"])
            self.assertEqual(calls[0]["args"][calls[0]["args"].index("--backend") + 1], "acp")
            self.assertNotIn("--backend", calls[1]["args"])

    def test_auto_discovers_available_acp_runtimes_and_honors_disable_override(self) -> None:
        from corral_workflow.engine import _ACP_DISCOVERY_CACHE

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "wf"
            store = WorkflowStore(root)
            log_path = Path(tmp) / "calls.jsonl"
            shim = _write_fake_seshctl(Path(tmp), log_path)
            _ACP_DISCOVERY_CACHE.pop(str(shim), None)

            with mock.patch.dict(os.environ, {"FAKE_SESHCTL_MODE": "doctor_acp"}, clear=False):
                os.environ.pop("CORRAL_WORKFLOW_ACP_RUNTIMES", None)
                backend = LocalControllerBackend(store, seshctl_path=str(shim))
                self.assertEqual(backend._acp_runtimes, {"opencode", "antigravity"})

                async def _exercise() -> None:
                    await backend.create_session(
                        runtime="antigravity",
                        cwd="/tmp/proj",
                        model=None,
                        wf_id="wf_auto",
                        node_id="n1",
                        actor="workflow:wf_auto:n1",
                    )
                    await backend.create_session(
                        runtime="codex",
                        cwd="/tmp/proj",
                        model=None,
                        wf_id="wf_auto",
                        node_id="n2",
                        actor="workflow:wf_auto:n2",
                    )

                asyncio.run(_exercise())

            calls = [
                json.loads(line)
                for line in log_path.read_text(encoding="utf-8").splitlines()
                if json.loads(line)["args"][:1] != ["doctor"]
            ]
            self.assertIn("--backend", calls[0]["args"])
            self.assertEqual(calls[0]["args"][calls[0]["args"].index("--backend") + 1], "acp")
            self.assertNotIn("--backend", calls[1]["args"])

            with mock.patch.dict(
                os.environ,
                {"FAKE_SESHCTL_MODE": "doctor_acp", "CORRAL_WORKFLOW_ACP_RUNTIMES": "none"},
                clear=False,
            ):
                disabled = LocalControllerBackend(store, seshctl_path=str(shim))
                self.assertEqual(disabled._acp_runtimes, set())

    def test_resume_fails_closed_on_conflict_or_runtime_mismatch_and_timeout_is_unknown(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "wf"
            store = WorkflowStore(root)
            log_path = Path(tmp) / "calls.jsonl"
            shim = _write_fake_seshctl(Path(tmp), log_path)
            backend = LocalControllerBackend(store, seshctl_path=str(shim))

            async def _exercise() -> None:
                with mock.patch.dict(os.environ, {"FAKE_SESHCTL_MODE": "resume_conflict"}):
                    with self.assertRaises(_SeshCtlError) as ctx:
                        await backend.resume_session(
                            session_ref="codex:nat_42",
                            keepalive_name="inst_keepalive_42",
                            runtime="codex",
                            cwd="/tmp/other",
                            model=None,
                            wf_id="wf_1",
                            node_id="node_1",
                            actor="workflow:wf_1:node_1",
                        )
                    self.assertEqual(ctx.exception.code, "conflict")

                with mock.patch.dict(os.environ, {"FAKE_SESHCTL_MODE": "resume_wrong_runtime"}):
                    with self.assertRaises(_SeshCtlError) as ctx2:
                        await backend.resume_session(
                            session_ref="codex:nat_42",
                            keepalive_name="inst_keepalive_42",
                            runtime="codex",
                            cwd="/tmp/proj",
                            model=None,
                            wf_id="wf_1",
                            node_id="node_1",
                            actor="workflow:wf_1:node_1",
                        )
                    self.assertEqual(ctx2.exception.code, "conflict")

                with mock.patch.dict(os.environ, {"FAKE_SESHCTL_MODE": "wait_timeout"}):
                    outcome = await backend.run_turn(
                        AgentSessionRef(
                            session_id="ses_local_42",
                            runtime="codex",
                            session_ref="codex:nat_42",
                            keepalive_name="inst_keepalive_42",
                        ),
                        prompt="ping",
                        request_id="wf_1:node_1:a2",
                        timeout=1.0,
                        actor="workflow:wf_1:node_1",
                    )
                    self.assertEqual(outcome.state, "unknown")
                    self.assertEqual(outcome.error_code, "wait_timeout")

            asyncio.run(_exercise())

    def test_real_installed_rust_seshctl_reads_legacy_workflow_store_and_records_actor(self) -> None:
        real_bin = seshctl_bin()
        if not Path(real_bin).is_file():
            self.skipTest("installed rust seshctl binary not found")

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "wf"
            control_dir = root / "control"
            control_dir.mkdir(parents=True, exist_ok=True)
            db_path = control_dir / "sessions.workflow.sqlite3"
            conn = sqlite3.connect(str(db_path))
            conn.executescript(
                """
                PRAGMA user_version=1;
                CREATE TABLE sessions(
                    id TEXT PRIMARY KEY, runtime TEXT NOT NULL, cwd TEXT NOT NULL,
                    native_id TEXT, instance_id TEXT, pane TEXT, title TEXT, history_path TEXT,
                    identity_evidence TEXT, status TEXT NOT NULL, actor TEXT NOT NULL,
                    created_at REAL NOT NULL, updated_at REAL NOT NULL);
                CREATE TABLE audit(
                    seq INTEGER PRIMARY KEY AUTOINCREMENT, actor TEXT NOT NULL, action TEXT NOT NULL,
                    target TEXT NOT NULL, timestamp REAL NOT NULL);
                """
            )
            conn.execute(
                """
                INSERT INTO sessions(id,runtime,cwd,native_id,instance_id,pane,title,history_path,
                    identity_evidence,status,actor,created_at,updated_at)
                VALUES('ses_legacy_1','opencode','/tmp/proj_a','nat_legacy_1','inst_legacy_1',
                    NULL,NULL,'/nonexistent/history.json',NULL,'closed','legacy-actor',1.0,1.0)
                """
            )
            conn.commit()
            conn.close()

            store = WorkflowStore(root)
            backend = LocalControllerBackend(store, seshctl_path=real_bin)

            async def _exercise() -> None:
                # Resuming by legacy instance_id with wrong cwd must fail closed with conflict
                # (proving exact lookup by instance_id worked and did not fall back to fresh creation).
                with self.assertRaises(_SeshCtlError) as ctx:
                    await backend.resume_session(
                        session_ref="opencode:nat_legacy_1",
                        keepalive_name="inst_legacy_1",
                        runtime="opencode",
                        cwd="/tmp/proj_b",
                        model=None,
                        wf_id="wf_mig",
                        node_id="n1",
                        actor="workflow:wf_mig:n1",
                    )
                self.assertEqual(ctx.exception.code, "conflict")

                # Resuming by runtime:native_id alone with wrong cwd also resolves the exact row.
                with self.assertRaises(_SeshCtlError) as ctx2:
                    await backend.resume_session(
                        session_ref="opencode:nat_legacy_1",
                        keepalive_name=None,
                        runtime="opencode",
                        cwd="/tmp/proj_b",
                        model=None,
                        wf_id="wf_mig",
                        node_id="n1",
                        actor="workflow:wf_mig:n1",
                    )
                self.assertEqual(ctx2.exception.code, "conflict")

                # Closing by legacy instance_id records the explicit workflow actor in audit.
                await backend.close_session(
                    AgentSessionRef(
                        session_id="inst_legacy_1",
                        runtime="opencode",
                        session_ref="opencode:nat_legacy_1",
                        keepalive_name="inst_legacy_1",
                    ),
                    actor="workflow:wf_mig:n1",
                )

            asyncio.run(_exercise())

            conn = sqlite3.connect(str(db_path))
            audit_rows = conn.execute(
                "SELECT actor, action, target FROM audit ORDER BY seq DESC LIMIT 1"
            ).fetchall()
            conn.close()
            self.assertEqual(audit_rows, [("workflow:wf_mig:n1", "session.close", "ses_legacy_1")])


if __name__ == "__main__":
    unittest.main()
