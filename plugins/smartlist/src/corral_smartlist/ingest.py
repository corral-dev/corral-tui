"""Zero-coupling session ingestion from Corral Core and Layer 1 candidate filtering."""

from __future__ import annotations

import hashlib
import json
import os
import re
import subprocess
import tempfile
import time
from pathlib import Path
from typing import Any

from corral_smartlist.errors import EXIT_ERROR, SmartlistError
from corral_smartlist.storage import cache_dir

DEFAULT_SESSION_TTL_SECONDS = 36 * 3600.0
DEFAULT_FALLBACK_SESSION_TTL_SECONDS = 14 * 24 * 3600.0
DEFAULT_MAX_ACTIVE_SESSIONS = 24
DEFAULT_FETCH_LIMIT = 200
DEFAULT_FETCH_FIELDS = (
    "ref,key,id,runtime,title,status,attention,live,keepalive_name,"
    "mtime,file_mtime,cwd,cwd_display,first_user_msg,last_user,initiated_by,origin"
)

_AUTOMATION_EVIDENCE_MARKERS = (
    "codex.thread_source=subagent",
    "seshkit.relation=subagent",
    "corral.agent_header",
    "corral.run_marker",
)
_HANDOFF_PREFIX = "corral.handoff_wrapper"
_BARE_COMMAND_RE = re.compile(r"^[/!]?[a-z0-9._-]{1,24}$", re.IGNORECASE)
_PLACEHOLDER_TITLE_RE = re.compile(
    r"^(?:[a-z0-9_\s-]{1,24}\s*[·•:\-]\s*)?(?:新会话|new\s+session|untitled(?:\s+session)?|empty\s+session)$",
    re.IGNORECASE,
)
_HIDDEN_PROMPT_PREFIXES = ("[corral-smartlist:", "[corral-wf:")
_PROBE_PROMPT_RE = re.compile(r"^(?:please\s+)?reply\s+(?:with\s+)?exact(?:ly)?\s*[:：]", re.IGNORECASE)
_TEMP_PATH_PREFIXES = ("/tmp/", "/private/tmp/", "/var/folders/", "/private/var/folders/")
_TEMP_TEST_DIR_MARKERS = ("corral-e2e-", "cr-steer-accept-", "corral-test-")
_CORRAL_ENV_PREFIXES = ("CORRAL_", "PICKUP_", "SC_")


def _corral_env(suffix: str) -> str | None:
    for prefix in _CORRAL_ENV_PREFIXES:
        value = os.environ.get(f"{prefix}{suffix}")
        if value is not None and value.strip():
            return value
    return None


def _home_dir() -> str:
    home = os.environ.get("HOME")
    if home:
        return home
    userprofile = os.environ.get("USERPROFILE")
    if userprofile:
        return userprofile
    return tempfile.gettempdir()


def _default_xdg_state_dir() -> str:
    xdg = os.environ.get("XDG_STATE_HOME")
    if xdg and xdg.strip():
        return os.path.join(xdg, "corral")
    return os.path.join(_home_dir(), ".local", "state", "corral")


def _state_dir() -> str:
    explicit = _corral_env("STATE_DIR")
    if explicit is not None:
        return explicit
    return _default_xdg_state_dir()


def _coco_workspace_roots() -> list[str]:
    explicit = _corral_env("COCO_DIR")
    if explicit is not None:
        return [explicit]
    roots = [
        os.path.join(_state_dir(), "coco"),
        os.path.join(_default_xdg_state_dir(), "coco"),
    ]
    deduped: list[str] = []
    for root in roots:
        if root not in deduped:
            deduped.append(root)
    return deduped


def _coco_workspace_dir() -> str:
    return _coco_workspace_roots()[0]


def _path_matches_coco_root(norm: str, root: str) -> bool:
    root_norm = root.rstrip("/\\")
    if norm == root_norm:
        return True
    if norm.startswith(root_norm):
        rest = norm[len(root_norm) :]
        return rest.startswith("/") or rest.startswith("\\")
    return False


def is_coco_workspace_cwd(cwd: str) -> bool:
    """Mirror Rust ``paths::is_coco_workspace_cwd`` path-boundary semantics."""
    trimmed = str(cwd or "").strip()
    if not trimmed:
        return False
    home = _home_dir()
    if trimmed == "~":
        expanded = home
    elif trimmed.startswith("~/"):
        expanded = f"{home}/{trimmed[2:]}"
    else:
        expanded = trimmed
    norm = expanded.rstrip("/\\")
    if not norm:
        return False
    for root in _coco_workspace_roots():
        if _path_matches_coco_root(norm, root):
            return True
        try:
            canonical_root = str(Path(root).resolve(strict=True))
        except (OSError, RuntimeError):
            continue
        if _path_matches_coco_root(norm, canonical_root):
            return True
    return False


def _is_coco_session(raw: dict[str, Any]) -> bool:
    scope = str(raw.get("scope") or "").strip().lower()
    if scope == "coco":
        return True
    cwd = str(raw.get("cwd") or raw.get("cwd_display") or "")
    return is_coco_workspace_cwd(cwd)


def probe_source_signature(cache_root: Path | None = None) -> str:
    """Stat-only (< 1 ms) change probe over Core's snapshot, attention, and title cache files."""
    root = cache_root if cache_root is not None else cache_dir()
    targets = [
        root / "sidebar-snapshot.json",
        root / "session-attention.sqlite3",
        root / "session-attention.sqlite3-wal",
        root / "titles.json",
    ]
    parts: list[str] = []
    for path in targets:
        try:
            st = path.stat()
            parts.append(f"{path.name}:{st.st_mtime_ns}:{st.st_size}:{st.st_ino}")
        except OSError:
            parts.append(f"{path.name}:missing")
    return "|".join(parts)


def load_title_states(cache_root: Path | None = None) -> dict[str, dict[str, Any]]:
    """Read optional ``titles.json`` from ``$CORRAL_CACHE_DIR`` for ``title_state`` enrichment."""
    root = cache_root if cache_root is not None else cache_dir()
    path = root / "titles.json"
    if not path.is_file():
        return {}
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    if not isinstance(raw, dict):
        return {}
    entries = raw.get("entries") if isinstance(raw.get("entries"), dict) else raw
    out: dict[str, dict[str, Any]] = {}
    for key, value in entries.items():
        if isinstance(key, str) and isinstance(value, dict):
            out[key] = value
    return out


def fetch_corral_sessions(
    *,
    corral_bin: str | None = None,
    limit: int = DEFAULT_FETCH_LIMIT,
    timeout: float = 30.0,
) -> list[dict[str, Any]]:
    """Pull authoritative live session metadata via ``$CORRAL_BIN list --json --limit 200``."""
    binary = (corral_bin or os.environ.get("CORRAL_BIN") or "corral").strip()
    base_cmd = [binary, "list", "--json", "--limit", str(max(200, int(limit)))]
    cmd = [*base_cmd, "--fields", DEFAULT_FETCH_FIELDS]
    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            encoding="utf-8",
            timeout=timeout,
        )
        if proc.returncode != 0 and "--fields" in (proc.stderr or proc.stdout or ""):
            proc = subprocess.run(
                base_cmd,
                capture_output=True,
                text=True,
                encoding="utf-8",
                timeout=timeout,
            )
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise SmartlistError(
            "core_ingest_failed",
            f"Failed invoking Corral CLI ({binary}): {exc}",
            EXIT_ERROR,
            retryable=True,
        ) from exc
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout or "").strip()[:300]
        raise SmartlistError(
            "core_ingest_failed",
            f"Corral list exited with {proc.returncode}: {detail}",
            EXIT_ERROR,
            retryable=True,
        )
    try:
        payload = json.loads(proc.stdout)
    except ValueError as exc:
        raise SmartlistError(
            "core_ingest_invalid_json",
            f"Corral list returned invalid JSON: {exc}",
            EXIT_ERROR,
            retryable=True,
        ) from exc
    if isinstance(payload, list):
        return [item for item in payload if isinstance(item, dict)]
    if isinstance(payload, dict):
        if payload.get("ok") is False:
            err = payload.get("error") if isinstance(payload.get("error"), dict) else {}
            raise SmartlistError(
                str(err.get("code") or "core_ingest_failed"),
                str(err.get("message") or "Corral list returned an error."),
                EXIT_ERROR,
                retryable=True,
            )
        data = payload.get("data")
        if isinstance(data, dict) and isinstance(data.get("sessions"), list):
            return [item for item in data["sessions"] if isinstance(item, dict)]
        if isinstance(payload.get("sessions"), list):
            return [item for item in payload["sessions"] if isinstance(item, dict)]
    return []


def canonical_session_key(raw: dict[str, Any]) -> str:
    explicit = str(raw.get("key") or "").strip()
    if explicit and ":" in explicit:
        return explicit
    runtime = str(raw.get("runtime") or raw.get("source") or "").strip()
    sid = str(raw.get("id") or "").strip()
    if runtime and sid:
        return f"{runtime}:{sid}"
    ref = str(raw.get("ref") or raw.get("corral_id") or "").strip()
    return ref


def _extract_origin(raw: dict[str, Any]) -> tuple[str, list[str]]:
    origin = raw.get("origin")
    initiated_by = str(raw.get("initiated_by") or "").strip().lower()
    evidence: list[str] = []
    if isinstance(origin, dict):
        if not initiated_by:
            initiated_by = str(origin.get("initiated_by") or "").strip().lower()
        raw_ev = origin.get("evidence")
        if isinstance(raw_ev, list):
            evidence.extend(str(item) for item in raw_ev if item)
        elif isinstance(raw_ev, str) and raw_ev:
            evidence.append(raw_ev)
    raw_top_ev = raw.get("evidence")
    if isinstance(raw_top_ev, list):
        evidence.extend(str(item) for item in raw_top_ev if item)
    elif isinstance(raw_top_ev, str) and raw_top_ev:
        evidence.append(raw_top_ev)
    return initiated_by or "human", evidence


def _is_automation_noise(raw: dict[str, Any]) -> bool:
    initiated_by, evidence = _extract_origin(raw)
    has_handoff = any(ev.startswith(_HANDOFF_PREFIX) for ev in evidence)
    if initiated_by == "system":
        return True
    if not has_handoff:
        for ev in evidence:
            for marker in _AUTOMATION_EVIDENCE_MARKERS:
                if marker in ev:
                    return True
    return False


def _is_temp_test_cwd(raw_cwd: str) -> bool:
    cwd = raw_cwd.strip().lower()
    if not cwd or not cwd.startswith(_TEMP_PATH_PREFIXES):
        return False
    return any(marker in cwd for marker in _TEMP_TEST_DIR_MARKERS)


def _is_low_intent(raw: dict[str, Any], title: str, user_intent: str, title_state: str) -> bool:
    if title_state == "insufficient":
        return True
    if raw.get("is_shell") or str(raw.get("runtime") or "").strip().lower() == "shell":
        return True
    if _is_temp_test_cwd(str(raw.get("cwd") or raw.get("cwd_display") or "")):
        return True
    for prefix in _HIDDEN_PROMPT_PREFIXES:
        if title.startswith(prefix) or user_intent.startswith(prefix):
            return True
    if user_intent.strip() and _PROBE_PROMPT_RE.match(user_intent.strip()):
        return True
    combined = (user_intent or title).strip()
    if not combined:
        return True
    if not title.strip() and _BARE_COMMAND_RE.match(combined):
        return True
    if not user_intent.strip() and _PLACEHOLDER_TITLE_RE.match(title.strip()):
        return not bool(raw.get("live"))
    return False


def _is_staging_new_placeholder(raw: dict[str, Any], title: str, user_intent: str) -> bool:
    return bool(raw.get("live")) and not user_intent.strip() and bool(_PLACEHOLDER_TITLE_RE.match(title.strip()))


def _effective_active_at(raw: dict[str, Any]) -> float:
    mtime = float(raw.get("mtime") or 0.0)
    file_mtime = float(raw.get("file_mtime") or 0.0)
    if mtime <= 0.0:
        return file_mtime if file_mtime > 0.0 else 0.0
    live = bool(raw.get("live"))
    return max(mtime, file_mtime) if live else mtime


def _derive_project(raw: dict[str, Any]) -> str:
    explicit = str(raw.get("project") or "").strip()
    if explicit:
        return explicit
    cwd_display = str(raw.get("cwd_display") or raw.get("cwd") or "").strip()
    if not cwd_display:
        return ""
    cleaned = cwd_display.rstrip("/")
    return Path(cleaned).name or cleaned


def _attention_kind(raw: dict[str, Any]) -> str:
    val = str(raw.get("attention_kind") or raw.get("attention") or "").strip().lower()
    if val in {"", "none", "null"}:
        return "none"
    return val


def compute_input_fingerprint(title: str, user_intent: str, project: str, title_state: str) -> str:
    blob = f"{title_state}|{title.strip()}|{user_intent.strip()[:240]}|{project.strip()}"
    digest = hashlib.sha256(blob.encode("utf-8")).hexdigest()[:16]
    return f"v1:{digest}"


def normalize_and_filter_sessions(
    raw_sessions: list[dict[str, Any]],
    *,
    now: float | None = None,
    session_ttl: float = DEFAULT_SESSION_TTL_SECONDS,
    fallback_session_ttl: float = DEFAULT_FALLBACK_SESSION_TTL_SECONDS,
    max_active_sessions: int | None = DEFAULT_MAX_ACTIVE_SESSIONS,
    title_cache: dict[str, dict[str, Any]] | None = None,
) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Apply Layer 1 eligibility filtering and split into ``(active_sessions, pinned_active)``.

    ``active_sessions`` contains eligible human sessions within ``session_ttl`` (default 36 h).
    When zero eligible sessions fall within ``session_ttl`` (e.g., Monday morning after a weekend
    or a secondary machine idle > 36 h), automatically falls back to eligible sessions within
    ``fallback_session_ttl`` (default 14 d, capped at ``max_active_sessions``) so Smart List still
    organizes recent workstreams rather than dumping everything into ungrouped Recent Other.
    ``pinned_active`` contains stale (> ``session_ttl``) sessions that are actively working or
    waiting for user input, isolated from the LLM taxonomy and split counts. Idle stale live
    panes (``attention_kind == "none"``) are excluded so forgotten keepalive panes do not flood
    the top of Smart List.
    """
    ts = float(time.time() if now is None else now)
    titles_map = title_cache if title_cache is not None else {}
    active: list[dict[str, Any]] = []
    fallback_window: list[dict[str, Any]] = []
    pinned_active: list[dict[str, Any]] = []
    seen_keys: set[str] = set()
    effective_fallback_ttl = max(float(session_ttl), float(fallback_session_ttl))

    for raw in raw_sessions:
        if not isinstance(raw, dict):
            continue
        if _is_coco_session(raw):
            continue
        key = canonical_session_key(raw)
        if not key or key in seen_keys:
            continue
        seen_keys.add(key)

        if raw.get("superseded_by"):
            continue
        if bool(raw.get("provisional")):
            continue
        if _is_automation_noise(raw):
            continue

        effective_at = _effective_active_at(raw)
        if effective_at <= 0.0:
            continue

        cached_title = titles_map.get(key) if isinstance(titles_map.get(key), dict) else {}
        title_state = str(
            raw.get("title_state")
            or cached_title.get("state")
            or cached_title.get("title_state")
            or ("stable" if str(raw.get("title") or "").strip() else "fallback")
        ).strip().lower()
        title = str(raw.get("title") or cached_title.get("title") or "").strip()
        user_intent = str(
            raw.get("user_intent")
            or raw.get("first_user_msg")
            or raw.get("last_user")
            or raw.get("summary")
            or ""
        ).strip()
        last_user = str(raw.get("last_user") or "").strip()
        if _is_low_intent(raw, title, user_intent, title_state):
            continue

        runtime = str(raw.get("runtime") or raw.get("source") or key.split(":", 1)[0]).strip()
        project = _derive_project(raw)
        cwd = str(raw.get("cwd") or raw.get("cwd_display") or "").strip()
        live = bool(raw.get("live"))
        attention = _attention_kind(raw)

        record = {
            "key": key,
            "ref": str(raw.get("ref") or raw.get("corral_id") or key),
            "runtime": runtime,
            "title": title or user_intent[:80],
            "title_state": title_state,
            "user_intent": user_intent[:300],
            "last_user": last_user[:240],
            "project": project,
            "cwd": cwd,
            "mtime": float(raw.get("mtime") or effective_at),
            "effective_active_at": effective_at,
            "live": live,
            "attention_kind": attention,
            "keepalive_name": str(raw.get("keepalive_name") or "") or None,
            "is_staging_new": _is_staging_new_placeholder(raw, title, user_intent),
            "input_fp": compute_input_fingerprint(title, user_intent, project, title_state),
        }

        age = ts - effective_at
        if age <= session_ttl:
            active.append(record)
        else:
            if age <= effective_fallback_ttl:
                fallback_window.append(record)
            if attention in {"working", "waiting"}:
                pinned_active.append(record)

    if not active and fallback_window:
        active = fallback_window
        promoted_keys = {s["key"] for s in active}
        pinned_active = [s for s in pinned_active if s["key"] not in promoted_keys]

    active.sort(key=lambda item: (-item["effective_active_at"], item["key"]))
    if max_active_sessions is not None and len(active) > max_active_sessions:
        priority = [s for s in active if s["live"] or s["attention_kind"] != "none" or s.get("is_staging_new")]
        priority_keys = {s["key"] for s in priority}
        rest = [s for s in active if s["key"] not in priority_keys]
        remaining_slots = max(0, max_active_sessions - len(priority))
        active = priority + rest[:remaining_slots]
        active.sort(key=lambda item: (-item["effective_active_at"], item["key"]))
    pinned_active.sort(key=lambda item: (-item["effective_active_at"], item["key"]))
    return active, pinned_active


def compact_member_summary(session: dict[str, Any]) -> dict[str, Any]:
    """Compact member summary embedded in ``smartlist.snapshot`` to avoid Core's 80-row truncation."""
    return {
        "key": session["key"],
        "ref": session.get("ref") or session["key"],
        "title": session["title"],
        "runtime": session["runtime"],
        "mtime": session["mtime"],
        "effective_active_at": session["effective_active_at"],
        "live": bool(session.get("live")),
        "attention_kind": session.get("attention_kind") or "none",
        "project": session.get("project") or "",
    }
