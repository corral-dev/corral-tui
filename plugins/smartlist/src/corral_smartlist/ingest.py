"""Zero-coupling session ingestion from Corral Core and Layer 1 candidate filtering."""

from __future__ import annotations

import hashlib
import json
import math
import os
import re
import subprocess
import tempfile
import time
from collections.abc import Iterable
from pathlib import Path
from typing import Any

from corral_smartlist.errors import EXIT_ERROR, SmartlistError
from corral_smartlist.storage import cache_dir

DEFAULT_SESSION_TTL_SECONDS = 36 * 3600.0
DEFAULT_FALLBACK_SESSION_TTL_SECONDS = 14 * 24 * 3600.0
DEFAULT_MAX_ACTIVE_SESSIONS = 48
DEFAULT_FALLBACK_MAX_ACTIVE_SESSIONS = 15

# Dynamic working-set activation model (Mylyn event-rank DOI + ACT-R relative decay + work-wave gap).
ACTIVATION_RANK_HALF_LIFE = 12.0
ACTIVATION_REL_TIME_HALF_LIFE_HOURS = 10.0
ACTIVATION_LIVE_BOOST = 1.5
ACTIVATION_WAVE_GAP_HOURS = 4.0
ACTIVATION_WAVE_MIN_CURRENT_COUNT = 6
ACTIVATION_PRIOR_WAVE_FACTOR = 0.35
ACTIVATION_ENTER_THRESHOLD = 0.28
ACTIVATION_EXIT_THRESHOLD = 0.20
STAGING_PLACEHOLDER_TTL_SECONDS = 15 * 60.0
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


def _load_sessions_from_sidebar_snapshot(
    cache_root: Path | None = None,
    *,
    limit: int = DEFAULT_FETCH_LIMIT,
) -> list[dict[str, Any]] | None:
    """Fallback reader over ``sidebar-snapshot.json`` for TUI-only installs (e.g. Windows)."""
    root = cache_root if cache_root is not None else cache_dir()
    path = root / "sidebar-snapshot.json"
    if not path.is_file():
        return None
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if not isinstance(raw, dict):
        return None
    sessions_map = raw.get("sessions")
    if not isinstance(sessions_map, dict):
        return None
    items: list[dict[str, Any]] = []
    for rt_name, rows in sessions_map.items():
        if not isinstance(rows, list):
            continue
        for entry in rows:
            if not isinstance(entry, dict):
                continue
            source = str(entry.get("source") or rt_name or "").strip()
            sid = str(entry.get("id") or "").strip()
            if not source or not sid:
                continue
            title = str(entry.get("native_title") or entry.get("fallback_title") or "").strip()
            items.append(
                {
                    "key": f"{source}:{sid}",
                    "id": sid,
                    "runtime": source,
                    "title": title,
                    "status": str(entry.get("status_tag") or ""),
                    "live": bool(entry.get("live")),
                    "keepalive_name": entry.get("keepalive_name"),
                    "mtime": float(entry.get("mtime") or entry.get("file_mtime") or 0.0),
                    "file_mtime": float(entry.get("file_mtime") or entry.get("mtime") or 0.0),
                    "cwd": str(entry.get("cwd") or ""),
                    "cwd_display": str(entry.get("cwd_display") or ""),
                    "first_user_msg": str(entry.get("first_user_msg") or ""),
                    "last_user": str(entry.get("last_user_msg") or ""),
                }
            )
    items.sort(key=lambda r: float(r.get("mtime") or 0.0), reverse=True)
    return items[: max(200, int(limit))]


def fetch_corral_sessions(
    *,
    corral_bin: str | None = None,
    limit: int = DEFAULT_FETCH_LIMIT,
    timeout: float = 30.0,
) -> list[dict[str, Any]]:
    """Pull authoritative live session metadata via ``$CORRAL_BIN list --json --limit 200``."""
    raw_explicit = (corral_bin or os.environ.get("CORRAL_BIN") or "").strip()
    is_win_wrapper = raw_explicit.lower().endswith((".cmd", ".bat"))
    if os.name == "nt" and corral_bin is None and (not raw_explicit or is_win_wrapper):
        snap = _load_sessions_from_sidebar_snapshot(limit=limit)
        if snap is not None:
            return snap
    binary = raw_explicit or "corral"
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
        if os.name == "nt":
            snap = _load_sessions_from_sidebar_snapshot(limit=limit)
            if snap is not None:
                return snap
        raise SmartlistError(
            "core_ingest_failed",
            f"Failed invoking Corral CLI ({binary}): {exc}",
            EXIT_ERROR,
            retryable=True,
        ) from exc
    if proc.returncode != 0:
        if os.name == "nt":
            snap = _load_sessions_from_sidebar_snapshot(limit=limit)
            if snap is not None:
                return snap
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


def _apply_dynamic_working_set(
    active: list[dict[str, Any]],
    *,
    now: float,
    previously_active_keys: set[str] | None,
    safety_cap: int | None,
) -> list[dict[str, Any]]:
    """Select the active working set via event-rank DOI, relative time decay, and work-wave boundaries.

    Open-loop sessions (``working`` / ``waiting`` / ``unread`` and fresh ``is_staging_new`` placeholders)
    are always retained. Remaining sessions are scored without a rigid daily Top-K cutoff; double-threshold
    hysteresis (enter ``0.28`` / exit ``0.20``) prevents boundary flicker across refreshes.
    """
    if not active:
        return []

    newest_ts = active[0]["effective_active_at"]
    newest_age_h = max(0.0, (now - newest_ts) / 3600.0)

    first_gap_idx: int | None = None
    for idx in range(len(active) - 1):
        gap_h = (active[idx]["effective_active_at"] - active[idx + 1]["effective_active_at"]) / 3600.0
        if gap_h >= ACTIVATION_WAVE_GAP_HOURS:
            first_gap_idx = idx + 1
            break

    in_fresh_resume = newest_age_h >= ACTIVATION_WAVE_GAP_HOURS
    attenuate_after_idx: int | None = None
    if first_gap_idx is not None and (in_fresh_resume or first_gap_idx >= ACTIVATION_WAVE_MIN_CURRENT_COUNT):
        attenuate_after_idx = first_gap_idx

    must_keep: list[dict[str, Any]] = []
    scored_keep: list[tuple[float, dict[str, Any]]] = []

    for idx, sess in enumerate(active):
        is_open_loop = (
            sess["attention_kind"] in {"working", "waiting", "unread"}
            or bool(sess.get("is_staging_new"))
        )
        if is_open_loop:
            must_keep.append(sess)
            continue

        rel_age_h = max(0.0, (newest_ts - sess["effective_active_at"]) / 3600.0)
        rank_factor = math.pow(2.0, -idx / ACTIVATION_RANK_HALF_LIFE)
        time_factor = 1.0 / (1.0 + (rel_age_h / ACTIVATION_REL_TIME_HALF_LIFE_HOURS))
        state_boost = ACTIVATION_LIVE_BOOST if sess["live"] else 1.0
        wave_factor = (
            ACTIVATION_PRIOR_WAVE_FACTOR
            if (attenuate_after_idx is not None and idx >= attenuate_after_idx)
            else 1.0
        )
        score = state_boost * rank_factor * time_factor * wave_factor
        threshold = (
            ACTIVATION_EXIT_THRESHOLD
            if (previously_active_keys is not None and sess["key"] in previously_active_keys)
            else ACTIVATION_ENTER_THRESHOLD
        )
        if score >= threshold:
            scored_keep.append((score, sess))

    if safety_cap is not None and (len(must_keep) + len(scored_keep)) > safety_cap:
        remaining_slots = max(0, safety_cap - len(must_keep))
        scored_keep.sort(key=lambda pair: (-pair[0], -pair[1]["effective_active_at"], pair[1]["key"]))
        scored_keep = scored_keep[:remaining_slots]

    selected = must_keep + [sess for _, sess in scored_keep]
    selected.sort(key=lambda item: (-item["effective_active_at"], item["key"]))
    return selected


def normalize_and_filter_sessions(
    raw_sessions: list[dict[str, Any]],
    *,
    now: float | None = None,
    session_ttl: float = DEFAULT_SESSION_TTL_SECONDS,
    fallback_session_ttl: float = DEFAULT_FALLBACK_SESSION_TTL_SECONDS,
    max_active_sessions: int | None = DEFAULT_MAX_ACTIVE_SESSIONS,
    title_cache: dict[str, dict[str, Any]] | None = None,
    previously_active_keys: Iterable[str] | None = None,
) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Apply Layer 1 eligibility filtering and dynamic working-set activation.

    ``active_sessions`` contains eligible human sessions within ``session_ttl`` (default 36 h)
    selected by the dynamic activation + work-wave model (exempting open-loop ``working`` /
    ``waiting`` / ``unread`` sessions). When zero eligible sessions fall within ``session_ttl``
    (e.g., Monday morning after a weekend or a secondary machine idle > 36 h), automatically falls
    back to eligible sessions within ``fallback_session_ttl`` (default 14 d) under the same dynamic
    model so Smart List organizes the latest work wave rather than dumping stale history.
    ``pinned_active`` contains stale (> ``session_ttl``) sessions that are actively working or
    waiting for user input, isolated from the LLM taxonomy and split counts. Idle stale live
    panes (``attention_kind == "none"``) are excluded so forgotten keepalive panes do not flood
    the top of Smart List.
    """
    ts = float(time.time() if now is None else now)
    titles_map = title_cache if title_cache is not None else {}
    prev_active_set = (
        {str(k) for k in previously_active_keys if k}
        if previously_active_keys is not None
        else None
    )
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

        is_staging_new = _is_staging_new_placeholder(raw, title, user_intent)
        age = ts - effective_at
        if is_staging_new and age > STAGING_PLACEHOLDER_TTL_SECONDS:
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
            "is_staging_new": is_staging_new,
            "input_fp": compute_input_fingerprint(title, user_intent, project, title_state),
        }

        if age <= session_ttl:
            active.append(record)
        else:
            if age <= effective_fallback_ttl:
                fallback_window.append(record)
            if attention in {"working", "waiting"}:
                pinned_active.append(record)

    used_fallback_window = False
    if not active and fallback_window:
        used_fallback_window = True
        active = fallback_window
        promoted_keys = {s["key"] for s in active}
        pinned_active = [s for s in pinned_active if s["key"] not in promoted_keys]

    active.sort(key=lambda item: (-item["effective_active_at"], item["key"]))
    effective_cap = (
        min(max_active_sessions, DEFAULT_FALLBACK_MAX_ACTIVE_SESSIONS)
        if (used_fallback_window and max_active_sessions is not None)
        else max_active_sessions
    )
    active = _apply_dynamic_working_set(
        active,
        now=ts,
        previously_active_keys=prev_active_set,
        safety_cap=effective_cap,
    )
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
