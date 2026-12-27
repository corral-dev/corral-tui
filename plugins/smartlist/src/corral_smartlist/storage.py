"""Atomic state persistence, advisory locking, and privacy-safe audit log for smartlist."""

from __future__ import annotations

import copy
try:
    import fcntl
except ImportError:  # Windows
    fcntl = None  # type: ignore[assignment]
try:
    import msvcrt
except ImportError:
    msvcrt = None  # type: ignore[assignment]
import json
import os
import tempfile
import time
from collections.abc import Callable
from contextlib import contextmanager
from pathlib import Path
from typing import Any

SCHEMA_VERSION = 1
AUDIT_MAX_ENTRIES = 200
_ALLOWED_AUDIT_KEYS = frozenset(
    {
        "ts",
        "track",
        "model",
        "channel",
        "latency_ms",
        "parse_status",
        "finish_reason",
        "input_sessions",
        "active_groups",
        "actions_summary",
    }
)


def config_dir() -> Path:
    configured = os.environ.get("CORRAL_CONFIG_DIR", "").strip()
    if configured:
        return Path(configured).expanduser()
    xdg = os.environ.get("XDG_CONFIG_HOME", "").strip()
    if xdg:
        return Path(xdg).expanduser() / "corral"
    return Path.home() / ".config" / "corral"


def cache_dir() -> Path:
    configured = os.environ.get("CORRAL_CACHE_DIR", "").strip()
    if configured:
        return Path(configured).expanduser()
    xdg = os.environ.get("XDG_CACHE_HOME", "").strip()
    if xdg:
        return Path(xdg).expanduser() / "corral"
    return Path.home() / ".cache" / "corral"


def state_dir(override: Path | str | None = None) -> Path:
    if override is not None:
        return Path(override).expanduser()
    configured = os.environ.get("CORRAL_SMARTLIST_STATE_DIR", "").strip()
    if configured:
        return Path(configured).expanduser()
    return config_dir() / "smartlist"


def empty_state(now: float | None = None) -> dict[str, Any]:
    ts = float(time.time() if now is None else now)
    return {
        "schema_version": SCHEMA_VERSION,
        "revision": 0,
        "updated_at": ts,
        "last_consolidation_at": 0.0,
        "groups": {},
        "group_redirects": {},
        "group_order": [],
        "section_order": [],
        "member_order": {},
        "order_group_ts": {},
        "order_member_ts": {},
        "order_rebased_at": 0.0,
        "active_session_keys": [],
        "assignments": {},
        "unassigned_since": {},
        "unassigned_fp": {},
        "unassigned_flushed_fp": {},
        "split_streaks": {},
        "failure_state": {
            "reason": None,
            "failed_at": 0.0,
            "cooldown_until": 0.0,
            "consecutive_failures": 0,
        },
        "source_signature": "",
    }


def _normalize_state(raw: Any) -> dict[str, Any]:
    base = empty_state(now=0.0)
    if not isinstance(raw, dict) or raw.get("schema_version") != SCHEMA_VERSION:
        return base
    out = copy.deepcopy(base)
    out["revision"] = int(raw.get("revision") or 0)
    out["updated_at"] = float(raw.get("updated_at") or 0.0)
    out["last_consolidation_at"] = float(raw.get("last_consolidation_at") or 0.0)
    out["groups"] = dict(raw.get("groups") or {}) if isinstance(raw.get("groups"), dict) else {}
    out["group_redirects"] = (
        {str(k): str(v) for k, v in raw.get("group_redirects", {}).items()}
        if isinstance(raw.get("group_redirects"), dict)
        else {}
    )
    raw_group_order = raw.get("group_order")
    if isinstance(raw_group_order, list):
        seen_g: set[str] = set()
        out["group_order"] = [
            gid for item in raw_group_order
            if isinstance(item, str) and (gid := item.strip()) and not (gid in seen_g or seen_g.add(gid))
        ]
    raw_member_order = raw.get("member_order")
    if isinstance(raw_member_order, dict):
        norm_members: dict[str, list[str]] = {}
        for bucket, items in raw_member_order.items():
            if not isinstance(bucket, str) or not isinstance(items, list):
                continue
            seen_m: set[str] = set()
            clean_items = [
                skey for item in items
                if isinstance(item, str) and (skey := item.strip()) and not (skey in seen_m or seen_m.add(skey))
            ]
            if clean_items:
                norm_members[bucket] = clean_items
        out["member_order"] = norm_members
    raw_section_order = raw.get("section_order")
    if isinstance(raw_section_order, list):
        seen_s: set[str] = set()
        out["section_order"] = [
            sid
            for item in raw_section_order
            if isinstance(item, str) and (sid := item.strip()) and not (sid in seen_s or seen_s.add(sid))
        ]
    out["order_group_ts"] = (
        {str(k): float(v) for k, v in raw.get("order_group_ts", {}).items() if isinstance(v, (int, float))}
        if isinstance(raw.get("order_group_ts"), dict)
        else {}
    )
    out["order_member_ts"] = (
        {str(k): float(v) for k, v in raw.get("order_member_ts", {}).items() if isinstance(v, (int, float))}
        if isinstance(raw.get("order_member_ts"), dict)
        else {}
    )
    out["order_rebased_at"] = float(raw.get("order_rebased_at") or 0.0)
    raw_active_keys = raw.get("active_session_keys")
    if isinstance(raw_active_keys, list):
        seen_a: set[str] = set()
        out["active_session_keys"] = [
            skey
            for item in raw_active_keys
            if isinstance(item, str) and (skey := item.strip()) and not (skey in seen_a or seen_a.add(skey))
        ]
    out["assignments"] = dict(raw.get("assignments") or {}) if isinstance(raw.get("assignments"), dict) else {}
    out["unassigned_since"] = (
        {str(k): float(v) for k, v in raw.get("unassigned_since", {}).items() if isinstance(v, (int, float))}
        if isinstance(raw.get("unassigned_since"), dict)
        else {}
    )
    out["unassigned_fp"] = (
        {str(k): str(v) for k, v in raw.get("unassigned_fp", {}).items() if isinstance(v, str)}
        if isinstance(raw.get("unassigned_fp"), dict)
        else {}
    )
    out["unassigned_flushed_fp"] = (
        {str(k): str(v) for k, v in raw.get("unassigned_flushed_fp", {}).items() if isinstance(v, str)}
        if isinstance(raw.get("unassigned_flushed_fp"), dict)
        else {}
    )
    out["split_streaks"] = (
        dict(raw.get("split_streaks") or {}) if isinstance(raw.get("split_streaks"), dict) else {}
    )
    fs = raw.get("failure_state")
    if isinstance(fs, dict):
        out["failure_state"] = {
            "reason": str(fs["reason"]) if fs.get("reason") else None,
            "failed_at": float(fs.get("failed_at") or 0.0),
            "cooldown_until": float(fs.get("cooldown_until") or 0.0),
            "consecutive_failures": int(fs.get("consecutive_failures") or 0),
        }
    out["source_signature"] = str(raw.get("source_signature") or "")
    return out


def _ensure_dir(path: Path) -> None:
    path.mkdir(parents=True, exist_ok=True, mode=0o700)
    try:
        os.chmod(path, 0o700)
    except OSError:
        pass


def _atomic_write_text(dest: Path, text: str, *, mode: int = 0o600) -> None:
    _ensure_dir(dest.parent)
    fd, tmp_name = tempfile.mkstemp(dir=dest.parent, prefix=f".{dest.name}.")
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(text)
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(tmp_path, mode)
        os.replace(tmp_path, dest)
    finally:
        tmp_path.unlink(missing_ok=True)


class SmartlistStore:
    """Durable state and privacy-safe audit store under ``$CORRAL_SMARTLIST_STATE_DIR``."""

    def __init__(self, root: Path | str | None = None) -> None:
        self.root = state_dir(root)

    @property
    def groups_path(self) -> Path:
        return self.root / "groups.json"

    @property
    def lock_path(self) -> Path:
        return self.root / "groups.lock"

    @property
    def worker_lock_path(self) -> Path:
        return self.root / "worker.lock"

    @property
    def audit_path(self) -> Path:
        return self.root / "audit.jsonl"

    def try_shared_lock_probe(self) -> bool:
        """Non-blocking ``LOCK_SH | LOCK_NB`` pre-check; always closes fd."""
        _ensure_dir(self.root)
        fd = os.open(self.lock_path, os.O_CREAT | os.O_RDWR, 0o600)
        try:
            if fcntl is not None:
                fcntl.flock(fd, fcntl.LOCK_SH | fcntl.LOCK_NB)
                fcntl.flock(fd, fcntl.LOCK_UN)
            elif msvcrt is not None:
                if os.lseek(fd, 0, os.SEEK_END) == 0:
                    os.write(fd, b"\0")
                os.lseek(fd, 0, os.SEEK_SET)
                msvcrt.locking(fd, msvcrt.LK_NBLCK, 1)
                os.lseek(fd, 0, os.SEEK_SET)
                msvcrt.locking(fd, msvcrt.LK_UNLCK, 1)
            return True
        except (BlockingIOError, OSError):
            return False
        finally:
            os.close(fd)

    @contextmanager
    def exclusive_lock(self, *, nonblocking: bool = False):
        """Acquire ``LOCK_EX`` on ``groups.lock`` and guarantee close on exit."""
        with self._file_lock(self.lock_path, nonblocking=nonblocking) as acquired:
            yield acquired

    @contextmanager
    def worker_lock(self, *, nonblocking: bool = False):
        """Serialize refresh workers across processes without holding ``groups.lock`` across LLM calls."""
        with self._file_lock(self.worker_lock_path, nonblocking=nonblocking) as acquired:
            yield acquired

    @contextmanager
    def _file_lock(self, path: Path, *, nonblocking: bool = False):
        _ensure_dir(self.root)
        fd = os.open(path, os.O_CREAT | os.O_RDWR, 0o600)
        acquired = False
        try:
            if fcntl is not None:
                flags = fcntl.LOCK_EX | (fcntl.LOCK_NB if nonblocking else 0)
                try:
                    fcntl.flock(fd, flags)
                    acquired = True
                except BlockingIOError:
                    yield False
                    return
            elif msvcrt is not None:
                if os.lseek(fd, 0, os.SEEK_END) == 0:
                    os.write(fd, b"\0")
                os.lseek(fd, 0, os.SEEK_SET)
                mode = msvcrt.LK_NBLCK if nonblocking else msvcrt.LK_LOCK
                try:
                    msvcrt.locking(fd, mode, 1)
                    acquired = True
                except OSError:
                    if nonblocking:
                        yield False
                        return
                    raise
            else:
                acquired = True
            yield True
        finally:
            if acquired:
                try:
                    if fcntl is not None:
                        fcntl.flock(fd, fcntl.LOCK_UN)
                    elif msvcrt is not None:
                        os.lseek(fd, 0, os.SEEK_SET)
                        msvcrt.locking(fd, msvcrt.LK_UNLCK, 1)
                except OSError:
                    pass
            os.close(fd)

    def load(self) -> dict[str, Any]:
        if not self.groups_path.is_file():
            return empty_state()
        try:
            raw = json.loads(self.groups_path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return empty_state()
        return _normalize_state(raw)

    def save_direct(
        self,
        state: dict[str, Any],
        *,
        now: float | None = None,
        bump_revision: bool = True,
    ) -> dict[str, Any]:
        """Write state directly under ``LOCK_EX`` (atomic ``os.replace``)."""
        ts = float(time.time() if now is None else now)
        with self.exclusive_lock() as ok:
            if not ok:
                return state
            out = _normalize_state(state)
            if bump_revision:
                out["revision"] = int(out.get("revision") or 0) + 1
            out["updated_at"] = ts
            _atomic_write_text(
                self.groups_path,
                json.dumps(out, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
                mode=0o600,
            )
            return out

    def update_merged(
        self,
        mutator: Callable[[dict[str, Any]], dict[str, Any] | None],
        *,
        now: float | None = None,
        bump_revision: bool = True,
    ) -> dict[str, Any]:
        """Re-read ``groups.json`` under ``LOCK_EX``, apply ``mutator``, preserve locks, and write atomically."""
        ts = float(time.time() if now is None else now)
        with self.exclusive_lock() as ok:
            if not ok:
                return self.load()
            current = self.load()
            locked_names = {
                gid: str(grp.get("name") or "")
                for gid, grp in current.get("groups", {}).items()
                if isinstance(grp, dict) and grp.get("locked_name")
            }
            pinned_assignments = {
                skey: copy.deepcopy(asn)
                for skey, asn in current.get("assignments", {}).items()
                if isinstance(asn, dict) and asn.get("pinned")
            }
            candidate = copy.deepcopy(current)
            returned = mutator(candidate)
            updated = _normalize_state(returned if returned is not None else candidate)

            # Preserve concurrent user-locked group names and pinned session assignments.
            for gid, locked_name in locked_names.items():
                if gid in updated["groups"] and isinstance(updated["groups"][gid], dict):
                    updated["groups"][gid]["name"] = locked_name
                    updated["groups"][gid]["locked_name"] = True
            for skey, pinned in pinned_assignments.items():
                existing = updated["assignments"].get(skey)
                if not isinstance(existing, dict) or not existing.get("pinned"):
                    updated["assignments"][skey] = pinned

            if bump_revision:
                updated["revision"] = max(int(current.get("revision") or 0), int(updated.get("revision") or 0)) + 1
            updated["updated_at"] = ts
            _atomic_write_text(
                self.groups_path,
                json.dumps(updated, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
                mode=0o600,
            )
            return updated

    def reset(self, *, purge_locks: bool = False, now: float | None = None) -> tuple[dict[str, Any], int]:
        """Reset derived taxonomy state; preserves locked names/pins unless ``purge_locks=True``."""
        ts = float(time.time() if now is None else now)
        with self.exclusive_lock():
            current = self.load()
            fresh = empty_state(now=ts)
            fresh["revision"] = int(current.get("revision") or 0) + 1
            preserved = 0
            if not purge_locks:
                kept_group_ids: set[str] = set()
                for skey, asn in current.get("assignments", {}).items():
                    if isinstance(asn, dict) and asn.get("pinned"):
                        fresh["assignments"][skey] = copy.deepcopy(asn)
                        gid = str(asn.get("group_id") or "")
                        if gid:
                            kept_group_ids.add(gid)
                        preserved += 1
                for gid, grp in current.get("groups", {}).items():
                    if isinstance(grp, dict) and (grp.get("locked_name") or gid in kept_group_ids):
                        fresh["groups"][gid] = copy.deepcopy(grp)
                        if grp.get("locked_name"):
                            preserved += 1
            _atomic_write_text(
                self.groups_path,
                json.dumps(fresh, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
                mode=0o600,
            )
            return fresh, preserved

    def append_audit(self, entry: dict[str, Any]) -> None:
        """Append a privacy-safe operational audit record to bounded ``audit.jsonl``."""
        safe = {k: v for k, v in entry.items() if k in _ALLOWED_AUDIT_KEYS}
        safe.setdefault("ts", round(time.time(), 3))
        _ensure_dir(self.root)
        lines: list[str] = []
        if self.audit_path.is_file():
            try:
                lines = [ln for ln in self.audit_path.read_text(encoding="utf-8").splitlines() if ln.strip()]
            except OSError:
                lines = []
        lines.append(json.dumps(safe, ensure_ascii=False, separators=(",", ":")))
        if len(lines) > AUDIT_MAX_ENTRIES:
            lines = lines[-AUDIT_MAX_ENTRIES:]
        _atomic_write_text(self.audit_path, "\n".join(lines) + "\n", mode=0o600)

    def read_recent_audit(self, limit: int = 20) -> list[dict[str, Any]]:
        if not self.audit_path.is_file():
            return []
        try:
            lines = [ln for ln in self.audit_path.read_text(encoding="utf-8").splitlines() if ln.strip()]
        except OSError:
            return []
        out: list[dict[str, Any]] = []
        for ln in lines[-max(1, int(limit)) :]:
            try:
                parsed = json.loads(ln)
                if isinstance(parsed, dict):
                    out.append(parsed)
            except ValueError:
                continue
        return out
