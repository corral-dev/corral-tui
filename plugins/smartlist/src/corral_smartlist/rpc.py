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
        self._refresh_state_lock = threading.Lock()
        self._refresh_running = False
        self._refresh_rerun: tuple[bool, bool] | None = None
        self._watching = False
        self._watch_ttl: float | None = None
        self._last_sig: str | None = None
        self._stop_event = threading.Event()
        self._poller: threading.Thread | None = None
        self._worker_threads: set[threading.Thread] = set()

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
        # Exclude volatile wall-clock generated_at, group last_active_at, and per-member mtime ticks
        # so background agent activity does not spam identical taxonomy snapshots every 10s.
        def _strip_members(items: Any) -> Any:
            if not isinstance(items, list):
                return items
            return [
                {mk: mv for mk, mv in m.items() if mk != "mtime"} if isinstance(m, dict) else m
                for m in items
            ]

        stable: dict[str, Any] = {}
        for k, v in payload.items():
            if k == "generated_at":
                continue
            if k == "groups" and isinstance(v, list):
                stable[k] = [
                    {
                        gk: (_strip_members(gv) if gk == "sessions" else gv)
                        for gk, gv in grp.items()
                        if gk != "last_active_at"
                    }
                    if isinstance(grp, dict)
                    else grp
                    for grp in v
                ]
            elif k == "sections" and isinstance(v, list):
                stable[k] = [
                    {
                        sk: (_strip_members(sv) if sk == "sessions" else sv)
                        for sk, sv in sec.items()
                        if sk != "last_active_at"
                    }
                    if isinstance(sec, dict)
                    else sec
                    for sec in v
                ]
            elif k in {"staging_new", "fallback_recent", "pinned_active"}:
                stable[k] = _strip_members(v)
            else:
                stable[k] = v
        return json.dumps(stable, sort_keys=True, ensure_ascii=False)

    def _with_refreshing(self, payload: dict[str, Any], *, refreshing: bool | None = None) -> dict[str, Any]:
        out = dict(payload)
        out["refreshing"] = bool(self._refresh_running if refreshing is None else refreshing)
        return out

    def _emit_snapshot_if_changed(
        self,
        payload: dict[str, Any],
        *,
        force: bool = False,
        refreshing: bool | None = None,
    ) -> None:
        enriched = self._with_refreshing(payload, refreshing=refreshing)
        sig = self._snapshot_sig(enriched)
        emit = False
        with self._watch_lock:
            if self._watching and (force or sig != self._last_sig):
                self._last_sig = sig
                emit = True
        if emit:
            self._emit_frame({"event": True, "channel": "smartlist", "data": enriched})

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

    def _start_async_refresh(self, *, consolidate: bool, force: bool) -> bool:
        """Kick off a serialized background refresh, coalescing concurrent triggers."""
        with self._refresh_state_lock:
            if self._refresh_running:
                prev_c, prev_f = self._refresh_rerun or (False, False)
                self._refresh_rerun = (prev_c or consolidate, prev_f or force)
                return False
            self._refresh_running = True

        def _worker(init_consolidate: bool, init_force: bool) -> None:
            c, f = init_consolidate, init_force
            last_snap: dict[str, Any] | None = None
            try:
                while not self._stop_event.is_set():
                    try:
                        result = self.engine.refresh(
                            consolidate=c,
                            force=f,
                            on_progress=lambda snap: self._emit_snapshot_if_changed(
                                snap, force=True, refreshing=True
                            ),
                        )
                        snap = result.get("snapshot")
                        if isinstance(snap, dict):
                            last_snap = snap
                    except Exception:
                        pass
                    with self._refresh_state_lock:
                        nxt = self._refresh_rerun
                        self._refresh_rerun = None
                        if nxt is None:
                            self._refresh_running = False
                            break
                        c, f = nxt
            finally:
                with self._refresh_state_lock:
                    self._refresh_running = False
                    self._refresh_rerun = None
                if last_snap is None:
                    try:
                        with self._watch_lock:
                            ttl = self._watch_ttl
                        last_snap = self.engine.snapshot(session_ttl=ttl)
                    except Exception:
                        last_snap = None
                if isinstance(last_snap, dict):
                    self._emit_snapshot_if_changed(last_snap, force=True, refreshing=False)
                self._worker_threads.discard(threading.current_thread())

        t = threading.Thread(
            target=_worker,
            args=(consolidate, force),
            daemon=True,
            name="corral-smartlist-rpc-refresh",
        )
        self._worker_threads.add(t)
        t.start()
        return True

    def handle_request(self, method: str, params: dict[str, Any], *, readonly: bool = False) -> dict[str, Any]:
        ttl_hours = params.get("ttl_hours")
        ttl_sec = float(ttl_hours) * 3600.0 if isinstance(ttl_hours, (int, float)) and ttl_hours > 0 else None

        if method == "smartlist.snapshot":
            return self._with_refreshing(self.engine.snapshot(session_ttl=ttl_sec))

        if method == "smartlist.watch":
            payload = self._with_refreshing(self.engine.snapshot(session_ttl=ttl_sec))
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
            run_async = bool(params.get("async", False)) or params.get("wait") is False
            if run_async:
                self._start_async_refresh(consolidate=consolidate, force=force)
                snap = self._with_refreshing(self.engine.snapshot(session_ttl=ttl_sec), refreshing=True)
                return {
                    "revision": snap["revision"],
                    "snapshot": snap,
                    "accepted": True,
                    "running": True,
                }
            result = self.engine.refresh(
                consolidate=consolidate,
                force=force,
                on_progress=self._emit_snapshot_if_changed,
            )
            snap = result["snapshot"]
            self._emit_snapshot_if_changed(snap)
            return result

        raise SmartlistError("usage_error", f"Unknown smartlist RPC method: {method}", EXIT_USAGE)

    def _dispatch_request_frame(self, req_id: int, method: str, params: dict[str, Any], *, readonly: bool) -> None:
        try:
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
                except Exception as exc:
                    self._emit_frame(
                        {
                            "id": req_id,
                            "ok": False,
                            "error": {"code": "internal_error", "message": f"{type(exc).__name__}: {exc}"},
                        }
                    )
                    continue
                # Run blocking refresh off the stdin reader thread so concurrent snapshot/watch/status never stall.
                if method == "smartlist.refresh" and not readonly and not (
                    bool(params.get("async", False)) or params.get("wait") is False
                ):
                    def _run_sync_refresh(rid: int, m: str, p: dict[str, Any], ro: bool) -> None:
                        try:
                            self._dispatch_request_frame(rid, m, p, readonly=ro)
                        finally:
                            self._worker_threads.discard(threading.current_thread())

                    t = threading.Thread(
                        target=_run_sync_refresh,
                        args=(req_id, method, params, readonly),
                        daemon=True,
                        name=f"corral-smartlist-rpc-req-{req_id}",
                    )
                    self._worker_threads.add(t)
                    t.start()
                else:
                    self._dispatch_request_frame(req_id, method, params, readonly=readonly)
        finally:
            self.stop()
        return 0

    def stop(self) -> None:
        self._stop_event.set()
        cur = threading.current_thread()
        if self._poller is not None and self._poller.is_alive() and cur is not self._poller:
            self._poller.join(timeout=1.5)
        for t in list(self._worker_threads):
            if t.is_alive() and cur is not t:
                t.join(timeout=1.5)


def run_rpc_stdio(engine: SmartlistEngine | None = None) -> int:
    server = SmartlistRpcServer(engine or SmartlistEngine())
    return server.serve_stdio()
