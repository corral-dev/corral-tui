"""On-demand newline-delimited JSON-RPC over stdio for ``corral-smartlist``."""

from __future__ import annotations

import json
import sys
import threading
from typing import Any

from corral_smartlist.engine import SmartlistEngine
from corral_smartlist.errors import EXIT_USAGE, SmartlistError

_DEFAULT_POLL_INTERVAL_SEC = 10.0


class SmartlistRpcServer:
    """Line-delimited JSON-RPC handler & event poller for ``smartlist.*`` methods."""

    def __init__(
        self,
        engine: SmartlistEngine,
        *,
        emit_fn=None,
        poll_interval_sec: float = _DEFAULT_POLL_INTERVAL_SEC,
    ) -> None:
        self.engine = engine
        self._emit_fn = emit_fn
        self._poll_interval = max(0.05, float(poll_interval_sec))
        self._write_lock = threading.Lock()
        self._watch_lock = threading.Lock()
        self._watching = False
        self._watch_ttl: float | None = None
        self._last_sig: str | None = None
        self._stop_event = threading.Event()
        self._poller: threading.Thread | None = None

    def _emit_frame(self, frame: dict[str, Any]) -> None:
        if self._emit_fn is not None:
            self._emit_fn(frame)
            return
        line = json.dumps(frame, ensure_ascii=False, separators=(",", ":")) + "\n"
        with self._write_lock:
            sys.stdout.write(line)
            sys.stdout.flush()

    def _ensure_poller(self) -> None:
        if self._poller is not None and self._poller.is_alive():
            return
        self._poller = threading.Thread(
            target=self._poll_loop,
            daemon=True,
            name="corral-smartlist-rpc-poll",
        )
        self._poller.start()

    @staticmethod
    def _snapshot_sig(payload: dict[str, Any]) -> str:
        # Exclude volatile wall-clock generated_at so unchanged projections do not spam events.
        stable = {k: v for k, v in payload.items() if k != "generated_at"}
        return json.dumps(stable, sort_keys=True, ensure_ascii=False)

    def _emit_snapshot_if_changed(self, payload: dict[str, Any]) -> None:
        sig = self._snapshot_sig(payload)
        emit = False
        with self._watch_lock:
            if self._watching and sig != self._last_sig:
                self._last_sig = sig
                emit = True
        if emit:
            self._emit_frame({"event": True, "channel": "smartlist", "data": payload})

    def _poll_loop(self) -> None:
        while not self._stop_event.wait(self._poll_interval):
            with self._watch_lock:
                watching = self._watching
                ttl = self._watch_ttl
            if not watching:
                continue
            try:
                try:
                    self.engine.refresh(
                        force=False,
                        consolidate=False,
                        on_progress=self._emit_snapshot_if_changed,
                    )
                except Exception:
                    pass
                payload = self.engine.snapshot(session_ttl=ttl)
                self._emit_snapshot_if_changed(payload)
            except Exception:
                pass

    def handle_request(self, method: str, params: dict[str, Any], *, readonly: bool = False) -> dict[str, Any]:
        ttl_hours = params.get("ttl_hours")
        ttl_sec = float(ttl_hours) * 3600.0 if isinstance(ttl_hours, (int, float)) and ttl_hours > 0 else None

        if method == "smartlist.snapshot":
            return self.engine.snapshot(session_ttl=ttl_sec)

        if method == "smartlist.watch":
            payload = self.engine.snapshot(session_ttl=ttl_sec)
            sig = self._snapshot_sig(payload)
            with self._watch_lock:
                self._watching = True
                self._watch_ttl = ttl_sec
                self._last_sig = sig
            self._ensure_poller()
            return payload

        if method == "smartlist.unwatch":
            with self._watch_lock:
                self._watching = False
                self._last_sig = None
            return {"ok": True}

        if method == "smartlist.status":
            limit = int(params.get("audit_limit") or 10)
            return self.engine.status(audit_limit=max(1, min(limit, 50)))

        if method == "smartlist.refresh":
            if readonly:
                raise SmartlistError(
                    "unauthorized",
                    "Read-only pairing cannot trigger smartlist refresh.",
                    EXIT_USAGE,
                )
            consolidate = bool(params.get("consolidate", False))
            force = bool(params.get("force", False))
            result = self.engine.refresh(consolidate=consolidate, force=force)
            snap = result["snapshot"]
            sig = self._snapshot_sig(snap)
            emit = False
            with self._watch_lock:
                if self._watching and sig != self._last_sig:
                    self._last_sig = sig
                    emit = True
            if emit:
                self._emit_frame({"event": True, "channel": "smartlist", "data": snap})
            return result

        raise SmartlistError("usage_error", f"Unknown smartlist RPC method: {method}", EXIT_USAGE)

    def serve_stdio(self, stdin=None) -> int:
        stream = stdin if stdin is not None else sys.stdin
        try:
            for raw_line in stream:
                line = raw_line.strip()
                if not line:
                    continue
                req_id = 0
                try:
                    req = json.loads(line)
                    if not isinstance(req, dict):
                        raise ValueError("Request frame must be a JSON object.")
                    req_id = int(req.get("id") or 0)
                    method = str(req.get("method") or "")
                    params = req.get("params") if isinstance(req.get("params"), dict) else {}
                    readonly = bool(req.get("readonly", False))
                    data = self.handle_request(method, params, readonly=readonly)
                    self._emit_frame({"id": req_id, "ok": True, "data": data})
                except SmartlistError as exc:
                    self._emit_frame(
                        {
                            "id": req_id,
                            "ok": False,
                            "error": {"code": exc.code, "message": exc.message},
                        }
                    )
                except Exception as exc:
                    self._emit_frame(
                        {
                            "id": req_id,
                            "ok": False,
                            "error": {"code": "internal_error", "message": f"{type(exc).__name__}: {exc}"},
                        }
                    )
        finally:
            self.stop()
        return 0

    def stop(self) -> None:
        self._stop_event.set()
        if self._poller is not None and self._poller.is_alive() and threading.current_thread() is not self._poller:
            self._poller.join(timeout=1.5)


def run_rpc_stdio(engine: SmartlistEngine | None = None) -> int:
    server = SmartlistRpcServer(engine or SmartlistEngine())
    return server.serve_stdio()
