"""Dynamic Domain Area state machine, redirect resolution, and local TTL projection."""

from __future__ import annotations

import time
import uuid
from typing import Any

from corral_smartlist.ingest import (
    DEFAULT_SESSION_TTL_SECONDS,
    STAGING_PLACEHOLDER_TTL_SECONDS,
    compact_member_summary,
)

DORMANT_MEMORY_TTL_SECONDS = 14 * 24 * 3600.0
HYSTERESIS_COOLDOWN_SECONDS = 24 * 3600.0
COLD_SINGLETON_FOLD_AGE_SECONDS = 3600.0
SPLIT_TRIGGER_COUNT = 9
SPLIT_PERSIST_CHECKS = 2
SPLIT_PERSIST_SECONDS = 30 * 60.0
SPLIT_COOLDOWN_BYPASS_DELTA = 4
COLLAPSE_TRIGGER_COUNT = 4
ORDER_DEBOUNCE_SECONDS = 60.0
FALLBACK_ORDER_BUCKET = "__fallback__"
OTHER_SECTION_ID = "__other__"
PINNED_ACTIVE_SECTION_ID = "__pinned_active__"
OTHER_SECTION_NAME = "Other"
PINNED_ACTIVE_SECTION_NAME = "Pinned Active"
_GENERIC_PATH_NAMES = frozenset({"", "/", "~", "codes", "code", "projects", "work", "workspace", "desktop", "documents", "downloads", "tmp"})


def _normalize_project_cwd(raw_cwd: Any) -> str:
    text = str(raw_cwd or "").strip().rstrip("/")
    if not text or text in {"~", "/"}:
        return ""
    tail = text.rsplit("/", 1)[-1].lower()
    if tail in _GENERIC_PATH_NAMES:
        return ""
    # Require at least 3 path segments (/Users/x/repo or ~/Codes/repo) so root/home paths never match.
    parts = [p for p in text.split("/") if p]
    if len(parts) < 3:
        return ""
    return text


def _is_group_in_split_cooldown(grp: dict[str, Any], active_count: int, *, now: float) -> bool:
    last_collapse = float(grp.get("last_collapse_at") or 0.0)
    if last_collapse > 0.0 and (now - last_collapse) < HYSTERESIS_COOLDOWN_SECONDS:
        return True
    cooldown_until = float(grp.get("split_cooldown_until") or 0.0)
    checked_count = int(grp.get("split_checked_count") or 0)
    if now < cooldown_until and active_count < (checked_count + SPLIT_COOLDOWN_BYPASS_DELTA):
        return True
    return False


def has_pending_split_streak(
    state: dict[str, Any],
    active_counts: dict[str, int] | None = None,
    *,
    now: float,
) -> bool:
    """True only when a tracked split streak still needs another check and is not in cooldown."""
    streaks = state.get("split_streaks") or {}
    if not streaks:
        return False
    groups = state.get("groups") or {}
    for gid, rec in streaks.items():
        if not isinstance(rec, dict):
            continue
        grp = groups.get(gid)
        if not isinstance(grp, dict) or grp.get("status") != "active" or grp.get("parent_domain_id"):
            continue
        count = active_counts.get(gid, SPLIT_TRIGGER_COUNT) if active_counts is not None else SPLIT_TRIGGER_COUNT
        if count < SPLIT_TRIGGER_COUNT or _is_group_in_split_cooldown(grp, count, now=now):
            continue
        checks = int(rec.get("checks") or 0)
        elapsed = float(now) - float(rec.get("first_seen_at") or now)
        if checks < SPLIT_PERSIST_CHECKS and elapsed < SPLIT_PERSIST_SECONDS:
            return True
    return False


def new_group_id(prefix: str = "grp") -> str:
    return f"{prefix}_{uuid.uuid4().hex[:10]}"


def resolve_redirect(group_id: str, redirects: dict[str, str]) -> str:
    """Resolve ``group_id`` transitively through ``group_redirects`` with cycle protection."""
    current = str(group_id or "").strip()
    seen: set[str] = set()
    while current and current in redirects and current not in seen:
        seen.add(current)
        nxt = str(redirects.get(current) or "").strip()
        if not nxt or nxt == current:
            break
        current = nxt
    return current


def make_group_record(
    *,
    name: str,
    desc: str,
    now: float,
    parent_domain_id: str | None = None,
    parent_domain_name: str | None = None,
    locked_name: bool = False,
) -> dict[str, Any]:
    return {
        "name": name.strip(),
        "desc": desc.strip(),
        "status": "active",
        "parent_domain_id": parent_domain_id,
        "parent_domain_name": parent_domain_name,
        "locked_name": bool(locked_name),
        "created_at": float(now),
        "last_active_at": float(now),
        "split_checked_count": 0,
        "split_cooldown_until": 0.0,
        "last_split_at": 0.0,
        "last_collapse_at": 0.0,
        "split_children": [],
    }


def active_root_groups(state: dict[str, Any]) -> dict[str, dict[str, Any]]:
    groups = state.get("groups") or {}
    return {
        gid: grp
        for gid, grp in groups.items()
        if isinstance(grp, dict)
        and grp.get("status") == "active"
        and not grp.get("parent_domain_id")
    }


def active_assignable_groups(state: dict[str, Any]) -> dict[str, dict[str, Any]]:
    """Groups eligible to receive new assignments (excludes ``split``, ``collapsed``, and ``dormant``)."""
    groups = state.get("groups") or {}
    out: dict[str, dict[str, Any]] = {}
    for gid, grp in groups.items():
        if not isinstance(grp, dict) or grp.get("status") != "active":
            continue
        # Enforce parent/child mutual exclusion: a split parent is never assignable.
        if grp.get("split_children"):
            continue
        out[gid] = grp
    return out


def dormant_reactivation_pool(
    state: dict[str, Any],
    *,
    now: float,
    dormant_memory_ttl: float = DORMANT_MEMORY_TTL_SECONDS,
) -> dict[str, dict[str, Any]]:
    """14-day dormant root groups eligible for reactivation (excludes ``collapsed`` & ``split`` tombstones)."""
    groups = state.get("groups") or {}
    out: dict[str, dict[str, Any]] = {}
    for gid, grp in groups.items():
        if not isinstance(grp, dict):
            continue
        if grp.get("status") != "dormant":
            continue
        if grp.get("parent_domain_id"):
            continue
        last_active = float(grp.get("last_active_at") or grp.get("created_at") or 0.0)
        if (now - last_active) <= dormant_memory_ttl:
            out[gid] = grp
    return out


def update_split_streaks(
    state: dict[str, Any],
    active_counts: dict[str, int],
    *,
    now: float,
) -> None:
    """Track consecutive overflow checks per root group without churning state while in cooldown."""
    streaks = state.setdefault("split_streaks", {})
    groups = state.get("groups") or {}
    for gid in list(streaks.keys()):
        grp = groups.get(gid)
        count = active_counts.get(gid, 0)
        if (
            not isinstance(grp, dict)
            or grp.get("status") != "active"
            or grp.get("parent_domain_id")
            or count < SPLIT_TRIGGER_COUNT
            or _is_group_in_split_cooldown(grp, count, now=now)
        ):
            streaks.pop(gid, None)
    for gid, count in active_counts.items():
        grp = groups.get(gid)
        if (
            not isinstance(grp, dict)
            or grp.get("status") != "active"
            or grp.get("parent_domain_id")
            or count < SPLIT_TRIGGER_COUNT
            or _is_group_in_split_cooldown(grp, count, now=now)
        ):
            continue
        rec = streaks.get(gid)
        if isinstance(rec, dict):
            prev_checks = int(rec.get("checks") or 0)
            # Cap checks at SPLIT_PERSIST_CHECKS so steady-state polls never churn groups.json.
            if prev_checks < SPLIT_PERSIST_CHECKS:
                rec["checks"] = prev_checks + 1
                rec["last_seen_at"] = float(now)
        else:
            streaks[gid] = {
                "first_seen_at": float(now),
                "last_seen_at": float(now),
                "checks": 1,
            }


def should_split_group(
    state: dict[str, Any],
    group_id: str,
    active_count: int,
    *,
    now: float,
) -> bool:
    """Deterministic Python gate for localized split (depth <= 2, hysteresis, persistence)."""
    groups = state.get("groups") or {}
    grp = groups.get(group_id)
    if not isinstance(grp, dict):
        return False
    # Hard depth cap = 2: only root domains may split.
    if grp.get("parent_domain_id"):
        return False
    if grp.get("status") != "active":
        return False
    if active_count < SPLIT_TRIGGER_COUNT:
        return False

    streak = (state.get("split_streaks") or {}).get(group_id)
    if not isinstance(streak, dict):
        return False
    checks = int(streak.get("checks") or 0)
    elapsed = float(now) - float(streak.get("first_seen_at") or now)
    if checks < SPLIT_PERSIST_CHECKS and elapsed < SPLIT_PERSIST_SECONDS:
        return False

    last_collapse = float(grp.get("last_collapse_at") or 0.0)
    if last_collapse > 0.0 and (now - last_collapse) < HYSTERESIS_COOLDOWN_SECONDS:
        return False

    cooldown_until = float(grp.get("split_cooldown_until") or 0.0)
    checked_count = int(grp.get("split_checked_count") or 0)
    if now < cooldown_until and active_count < (checked_count + SPLIT_COOLDOWN_BYPASS_DELTA):
        return False

    return True


def apply_keep_unified(
    state: dict[str, Any],
    group_id: str,
    active_count: int,
    *,
    now: float,
) -> None:
    grp = (state.get("groups") or {}).get(group_id)
    if not isinstance(grp, dict):
        return
    grp["split_checked_count"] = int(active_count)
    grp["split_cooldown_until"] = float(now) + HYSTERESIS_COOLDOWN_SECONDS
    (state.get("split_streaks") or {}).pop(group_id, None)


def apply_split(
    state: dict[str, Any],
    parent_id: str,
    sub_groups: list[dict[str, Any]],
    *,
    now: float,
) -> list[str]:
    """Atomically split root domain ``parent_id`` into 2-4 sub-groups (>= 2 sessions each).

    Enforces:
    - Depth cap = 2 (parent must be a root domain)
    - Parent/child mutual exclusion (parent transitions to ``status="split"``)
    - Lineage tracked in ``parent_domain_id`` / ``parent_domain_name`` with natural LLM-authored display names
    """
    groups = state.setdefault("groups", {})
    assignments = state.setdefault("assignments", {})
    parent = groups.get(parent_id)
    if not isinstance(parent, dict) or parent.get("parent_domain_id") or parent.get("status") != "active":
        raise ValueError(f"Group {parent_id!r} is not an active root domain.")
    if not (2 <= len(sub_groups) <= 4):
        raise ValueError("Localized split requires between 2 and 4 sub-groups.")

    parent_name = str(parent.get("name") or "").strip()
    seen_skeys: set[str] = set()
    for sg in sub_groups:
        skeys = sg.get("session_keys") or []
        if len(skeys) < 2:
            raise ValueError("Each split sub-group must contain at least 2 sessions.")
        for skey in skeys:
            if skey in seen_skeys:
                raise ValueError(f"Duplicate session {skey!r} across split sub-groups.")
            seen_skeys.add(skey)

    child_ids: list[str] = []
    for sg in sub_groups:
        raw_sub = str(sg.get("name") or sg.get("subtopic") or "").strip()
        if not raw_sub:
            raise ValueError("Split sub-group requires a non-empty name.")
        cid = new_group_id("grp")
        groups[cid] = make_group_record(
            name=raw_sub[:80],
            desc=str(sg.get("desc") or parent.get("desc") or "").strip(),
            now=now,
            parent_domain_id=parent_id,
            parent_domain_name=parent_name,
        )
        child_ids.append(cid)
        for skey in sg["session_keys"]:
            prev = assignments.get(skey) if isinstance(assignments.get(skey), dict) else {}
            if prev.get("pinned"):
                # Never overwrite a pinned assignment's custom group unless it was on the splitting parent.
                if prev.get("group_id") != parent_id:
                    continue
            assignments[skey] = {
                "group_id": cid,
                "input_fp": str(prev.get("input_fp") or ""),
                "title_state": str(prev.get("title_state") or "stable"),
                "source": "llm",
                "pinned": bool(prev.get("pinned", False)),
                "assigned_at": float(now),
            }

    parent["status"] = "split"
    parent["split_children"] = list(child_ids)
    parent["last_split_at"] = float(now)
    parent["split_checked_count"] = 0
    parent["split_cooldown_until"] = 0.0
    (state.get("split_streaks") or {}).pop(parent_id, None)

    # Preserve spatial constancy: replace parent in place in group_order and carry member ranks.
    group_order = list(state.get("group_order") or [])
    if parent_id in group_order:
        idx = group_order.index(parent_id)
        group_order[idx : idx + 1] = list(child_ids)
        state["group_order"] = group_order
    member_order = state.setdefault("member_order", {})
    parent_members = list(member_order.pop(parent_id, []) or [])
    parent_rank = {k: i for i, k in enumerate(parent_members)}
    for cid, sg in zip(child_ids, sub_groups):
        skeys = list(sg.get("session_keys") or [])
        skeys.sort(key=lambda k: (0 if k in parent_rank else 1, parent_rank.get(k, 0)))
        member_order[cid] = skeys
    return child_ids


def _collapse_parent_children(
    state: dict[str, Any],
    pid: str,
    parent: dict[str, Any],
    children: list[str],
    active_in_children: list[str],
    active_sessions_by_key: dict[str, dict[str, Any]],
    *,
    now: float,
) -> None:
    groups = state.get("groups") or {}
    assignments = state.get("assignments") or {}
    redirects = state.setdefault("group_redirects", {})
    child_set = set(children)

    parent["status"] = "active" if active_in_children else "dormant"
    parent["split_children"] = []
    parent["last_collapse_at"] = float(now)
    if active_in_children:
        parent["last_active_at"] = max(
            float(active_sessions_by_key[skey]["effective_active_at"]) for skey in active_in_children
        )

    for cid in children:
        redirects[cid] = pid
        child_grp = groups.get(cid)
        if isinstance(child_grp, dict):
            child_grp["status"] = "collapsed"

    for _skey, asn in assignments.items():
        if not isinstance(asn, dict):
            continue
        if resolve_redirect(str(asn.get("group_id") or ""), redirects) == pid and asn.get("group_id") in child_set:
            asn["group_id"] = pid

    # Preserve spatial constancy: parent takes the earliest child slot in group_order.
    group_order = list(state.get("group_order") or [])
    first_idx: int | None = None
    next_order: list[str] = []
    for gid in group_order:
        if gid in child_set or gid == pid:
            if first_idx is None:
                first_idx = len(next_order)
                next_order.append(pid)
        else:
            next_order.append(gid)
    if first_idx is not None:
        state["group_order"] = next_order
    member_order = state.setdefault("member_order", {})
    merged_members: list[str] = []
    seen_m: set[str] = set()
    for cid in children:
        for skey in member_order.pop(cid, []) or []:
            if skey not in seen_m:
                seen_m.add(skey)
                merged_members.append(skey)
    if merged_members:
        member_order[pid] = merged_members


def evaluate_collapses(
    state: dict[str, Any],
    active_sessions_by_key: dict[str, dict[str, Any]],
    *,
    now: float,
) -> list[str]:
    """Collapse split children back into their parent when total active count <= 4 and >= 24h elapsed."""
    groups = state.get("groups") or {}
    assignments = state.get("assignments") or {}
    redirects = state.setdefault("group_redirects", {})
    collapsed_parents: list[str] = []

    for pid, parent in list(groups.items()):
        if not isinstance(parent, dict) or parent.get("status") != "split":
            continue
        children = [str(cid) for cid in (parent.get("split_children") or []) if isinstance(cid, str)]
        if not children:
            continue
        last_split_at = float(parent.get("last_split_at") or 0.0)
        if (now - last_split_at) < HYSTERESIS_COOLDOWN_SECONDS:
            continue

        child_set = set(children)
        active_in_children: list[str] = []
        for skey in active_sessions_by_key:
            asn = assignments.get(skey)
            if not isinstance(asn, dict):
                continue
            resolved_gid = resolve_redirect(str(asn.get("group_id") or ""), redirects)
            if resolved_gid in child_set:
                active_in_children.append(skey)

        if len(active_in_children) > COLLAPSE_TRIGGER_COUNT:
            continue

        _collapse_parent_children(
            state, pid, parent, children, active_in_children, active_sessions_by_key, now=now
        )
        collapsed_parents.append(pid)

    return collapsed_parents


def collapse_single_child_parents(
    state: dict[str, Any],
    active_sessions_by_key: dict[str, dict[str, Any]],
    *,
    now: float,
) -> list[str]:
    """Collapse any split parent whose remaining non-collapsed children dropped to <= 1 (e.g. after sibling merge)."""
    groups = state.get("groups") or {}
    assignments = state.get("assignments") or {}
    redirects = state.setdefault("group_redirects", {})
    collapsed_parents: list[str] = []

    for pid, parent in list(groups.items()):
        if not isinstance(parent, dict) or parent.get("status") != "split":
            continue
        children = [str(cid) for cid in (parent.get("split_children") or []) if isinstance(cid, str)]
        live_children = [
            cid
            for cid in children
            if isinstance(groups.get(cid), dict) and groups[cid].get("status") != "collapsed"
        ]
        if len(live_children) > 1:
            continue
        child_set = set(children)
        active_in_children: list[str] = []
        for skey in active_sessions_by_key:
            asn = assignments.get(skey)
            if not isinstance(asn, dict):
                continue
            resolved_gid = resolve_redirect(str(asn.get("group_id") or ""), redirects)
            if resolved_gid in child_set:
                active_in_children.append(skey)
        _collapse_parent_children(
            state, pid, parent, children, active_in_children, active_sessions_by_key, now=now
        )
        collapsed_parents.append(pid)

    return collapsed_parents


def sync_dormant_statuses(
    state: dict[str, Any],
    active_counts: dict[str, int],
    *,
    now: float,
    dormant_memory_ttl: float = DORMANT_MEMORY_TTL_SECONDS,
) -> dict[str, int]:
    """Update persisted ``active`` <-> ``dormant`` statuses and GC expired (> 14d) dormant groups."""
    groups = state.get("groups") or {}
    assignments = state.get("assignments") or {}
    redirects = state.get("group_redirects") or {}
    demoted = 0
    gc_removed = 0

    for gid, grp in list(groups.items()):
        if not isinstance(grp, dict):
            continue
        status = grp.get("status")
        if status in {"split", "collapsed"}:
            continue
        count = active_counts.get(gid, 0)
        if count > 0:
            grp["status"] = "active"
        elif status == "active":
            grp["status"] = "dormant"
            demoted += 1

    # Garbage-collect expired (> 14 days inactive) or zero-assignment orphaned dormant groups unless locked.
    referenced_gids = {
        resolve_redirect(str(asn.get("group_id") or ""), redirects)
        for asn in assignments.values()
        if isinstance(asn, dict) and asn.get("group_id")
    }
    for gid, grp in list(groups.items()):
        if not isinstance(grp, dict) or grp.get("status") != "dormant" or grp.get("locked_name"):
            continue
        last_active = float(grp.get("last_active_at") or grp.get("created_at") or 0.0)
        if (now - last_active) > dormant_memory_ttl or gid not in referenced_gids:
            groups.pop(gid, None)
            gc_removed += 1
            for old_id, target in list(redirects.items()):
                if target == gid or old_id == gid:
                    redirects.pop(old_id, None)
            for skey, asn in list(assignments.items()):
                if isinstance(asn, dict) and asn.get("group_id") == gid and not asn.get("pinned"):
                    assignments.pop(skey, None)

    return {"demoted": demoted, "gc_removed": gc_removed}


def _merge_debounced_order(
    prev_ids: list[str],
    items_ts: dict[str, float],
    prev_seated_ts: dict[str, float],
    *,
    rebase: bool,
) -> tuple[list[str], dict[str, float], bool]:
    """Keep relative order for minor ticks (< ORDER_DEBOUNCE_SECONDS) and promote new or resumed items."""
    if not items_ts:
        return [], {}, False
    if rebase or not prev_ids:
        ordered = sorted(items_ts.keys(), key=lambda k: (-items_ts[k], k))
        return ordered, {k: items_ts[k] for k in ordered}, True

    kept: list[str] = []
    promoted: list[str] = []
    seen: set[str] = set()
    for item_id in prev_ids:
        if item_id not in items_ts or item_id in seen:
            continue
        seen.add(item_id)
        prev_ts = prev_seated_ts.get(item_id)
        if prev_ts is not None and (items_ts[item_id] - float(prev_ts)) < ORDER_DEBOUNCE_SECONDS:
            kept.append(item_id)
        else:
            promoted.append(item_id)
    for item_id in items_ts:
        if item_id not in seen:
            promoted.append(item_id)

    if not promoted:
        return kept, {k: float(prev_seated_ts[k]) for k in kept}, False

    promoted.sort(key=lambda k: (-items_ts[k], k))
    promoted_set = set(promoted)
    merged = list(kept)
    for pk in promoted:
        pts = items_ts[pk]
        insert_at = len(merged)
        for idx, existing in enumerate(merged):
            if items_ts[existing] < pts:
                insert_at = idx
                break
        merged.insert(insert_at, pk)
    next_seated = {
        k: (items_ts[k] if k in promoted_set else float(prev_seated_ts[k]))
        for k in merged
    }
    return merged, next_seated, True


def sync_stable_order(
    state: dict[str, Any],
    active_sessions: list[dict[str, Any]],
    *,
    rebase: bool = False,
    now: float | None = None,
    pinned_active: list[dict[str, Any]] | None = None,
    session_ttl: float = DEFAULT_SESSION_TTL_SECONDS,
) -> None:
    """Persist recency-first host ordering with a lightweight anti-thrash debounce window.

    Existing active groups and members keep their relative slot across minor live mtime ticks
    (< ``ORDER_DEBOUNCE_SECONDS``). Newly seen items and items whose activity advances by
    >= ``ORDER_DEBOUNCE_SECONDS`` since last seating promote immediately to their recency rank.
    Legacy states lacking ``order_member_ts`` auto-rebase once so frozen orders refresh cleanly.
    """
    groups_map = state.get("groups") or {}
    pinned = list(pinned_active or [])
    if not active_sessions and not groups_map and not pinned:
        state["section_order"] = []
        state["order_group_ts"] = {}
        state["order_member_ts"] = {}
        return
    redirects = state.get("group_redirects") or {}
    assignments = state.get("assignments") or {}
    unassigned_since = state.get("unassigned_since") or {}
    has_any_groups = any(
        isinstance(g, dict) and g.get("status") in {"active", "dormant"} and not g.get("split_children")
        for g in groups_map.values()
    )

    bucket_members: dict[str, list[dict[str, Any]]] = {}
    for sess in active_sessions:
        if sess.get("is_staging_new"):
            continue
        skey = sess["key"]
        asn = assignments.get(skey)
        gid = ""
        if isinstance(asn, dict) and asn.get("group_id"):
            gid = resolve_redirect(str(asn["group_id"]), redirects)
        grp = groups_map.get(gid) if gid else None
        if isinstance(grp, dict) and grp.get("status") in {"active", "dormant"} and not grp.get("split_children"):
            bucket_members.setdefault(gid, []).append(sess)
        elif has_any_groups and not (state.get("failure_state") or {}).get("reason") and skey not in unassigned_since and sess.get("live"):
            continue
        else:
            bucket_members.setdefault(FALLBACK_ORDER_BUCKET, []).append(sess)

    prev_group_ts = (
        {str(k): float(v) for k, v in (state.get("order_group_ts") or {}).items() if isinstance(v, (int, float))}
        if isinstance(state.get("order_group_ts"), dict)
        else {}
    )
    prev_member_ts = (
        {str(k): float(v) for k, v in (state.get("order_member_ts") or {}).items() if isinstance(v, (int, float))}
        if isinstance(state.get("order_member_ts"), dict)
        else {}
    )
    effective_rebase = bool(rebase or (bucket_members and not prev_member_ts))

    active_gids = [gid for gid in bucket_members if gid != FALLBACK_ORDER_BUCKET]
    group_last_active = {
        gid: max(float(s.get("effective_active_at", s.get("mtime", 0.0))) for s in bucket_members[gid])
        for gid in active_gids
    }
    prev_group_order: list[str] = []
    seen_prev_g: set[str] = set()
    for raw_gid in list(state.get("group_order") or []):
        resolved = resolve_redirect(raw_gid, redirects)
        if resolved and resolved not in seen_prev_g:
            seen_prev_g.add(resolved)
            prev_group_order.append(resolved)
    # Also resolve redirect entries in prev_group_ts so collapsed children carry seated timestamps to parent.
    resolved_prev_group_ts: dict[str, float] = {}
    for raw_gid, ts in prev_group_ts.items():
        if raw_gid == OTHER_SECTION_ID:
            resolved_prev_group_ts[raw_gid] = ts
            continue
        resolved = resolve_redirect(raw_gid, redirects)
        if resolved:
            resolved_prev_group_ts[resolved] = max(resolved_prev_group_ts.get(resolved, ts), ts)

    next_group_order, next_group_ts, groups_promoted = _merge_debounced_order(
        prev_group_order,
        group_last_active,
        resolved_prev_group_ts,
        rebase=effective_rebase,
    )
    state["group_order"] = next_group_order

    prev_member_order = state.get("member_order") if isinstance(state.get("member_order"), dict) else {}
    next_member_order: dict[str, list[str]] = {}
    next_member_ts: dict[str, float] = {}
    for bucket, members in bucket_members.items():
        by_key = {
            s["key"]: float(s.get("effective_active_at", s.get("mtime", 0.0)))
            for s in members
        }
        prev_keys = list(prev_member_order.get(bucket) or [])
        merged_keys, bucket_seated, _ = _merge_debounced_order(
            prev_keys,
            by_key,
            prev_member_ts,
            rebase=effective_rebase,
        )
        next_member_order[bucket] = merged_keys
        next_member_ts.update(bucket_seated)
    state["member_order"] = next_member_order
    state["order_member_ts"] = next_member_ts

    # Check whether the unified Other section is new or promoted by >= ORDER_DEBOUNCE_SECONDS.
    buckets = _project_buckets(
        state,
        active_sessions,
        pinned,
        now=now,
        session_ttl=session_ttl,
    )
    other_items = list(buckets["staging_sorted"]) + list(buckets["fallback_sorted"])
    other_promoted = False
    if other_items:
        other_last_active = max(_session_effective_at(item) for item in other_items)
        prev_other_ts = resolved_prev_group_ts.get(OTHER_SECTION_ID)
        if (
            effective_rebase
            or prev_other_ts is None
            or (other_last_active - float(prev_other_ts)) >= ORDER_DEBOUNCE_SECONDS
        ):
            other_promoted = True
            next_group_ts[OTHER_SECTION_ID] = other_last_active
        else:
            next_group_ts[OTHER_SECTION_ID] = float(prev_other_ts)
    state["order_group_ts"] = next_group_ts

    if effective_rebase and now is not None:
        state["order_rebased_at"] = float(now)
    sync_section_order(
        state,
        active_sessions,
        pinned,
        now=now,
        session_ttl=session_ttl,
        rebase=(effective_rebase or groups_promoted or other_promoted),
    )


def find_unambiguous_path_group(
    grouped_members: dict[str, list[dict[str, Any]]],
    session: dict[str, Any],
) -> str | None:
    """Return the sole active group sharing a specific normalized project cwd, or None if ambiguous."""
    target_cwd = _normalize_project_cwd(session.get("cwd"))
    if not target_cwd:
        return None
    matched_gid: str | None = None
    for gid, members in grouped_members.items():
        if any(_normalize_project_cwd(m.get("cwd")) == target_cwd for m in members):
            if matched_gid is not None and matched_gid != gid:
                return None
            matched_gid = gid
    return matched_gid


def _session_effective_at(item: dict[str, Any]) -> float:
    value = item.get("effective_active_at")
    if value is None:
        value = item.get("mtime", 0.0)
    return float(value or 0.0)


def _dedup_compact_members(items: list[dict[str, Any]]) -> list[dict[str, Any]]:
    seen: set[str] = set()
    out: list[dict[str, Any]] = []
    for item in items:
        key = str(item.get("key") or "")
        if not key or key in seen:
            continue
        seen.add(key)
        out.append(item)
    return out


def _project_buckets(
    state: dict[str, Any],
    active_sessions: list[dict[str, Any]],
    pinned_active: list[dict[str, Any]],
    *,
    now: float | None = None,
    session_ttl: float = DEFAULT_SESSION_TTL_SECONDS,
) -> dict[str, Any]:
    ts = float(time.time() if now is None else now)
    groups_map = state.get("groups") or {}
    redirects = state.get("group_redirects") or {}
    assignments = state.get("assignments") or {}
    group_order = list(state.get("group_order") or [])
    member_order = state.get("member_order") if isinstance(state.get("member_order"), dict) else {}

    unassigned_since = state.get("unassigned_since") or {}
    has_any_groups = any(
        isinstance(g, dict) and g.get("status") in {"active", "dormant"} and not g.get("split_children")
        for g in groups_map.values()
    )

    grouped_members: dict[str, list[dict[str, Any]]] = {}
    staging_candidates: list[dict[str, Any]] = []
    staging_new: list[dict[str, Any]] = []
    fallback_recent: list[dict[str, Any]] = []

    has_within_primary = any(
        (ts - float(sess.get("effective_active_at", sess.get("mtime", 0.0)))) <= session_ttl
        for sess in active_sessions
    )
    effective_ttl = session_ttl if has_within_primary else max(session_ttl, DORMANT_MEMORY_TTL_SECONDS)

    for sess in active_sessions:
        eff = float(sess.get("effective_active_at", sess.get("mtime", 0.0)))
        if (ts - eff) > effective_ttl:
            continue
        if sess.get("is_staging_new"):
            if (ts - eff) <= STAGING_PLACEHOLDER_TTL_SECONDS:
                staging_candidates.append(sess)
            continue
        skey = sess["key"]
        asn = assignments.get(skey)
        gid = ""
        if isinstance(asn, dict) and asn.get("group_id"):
            gid = resolve_redirect(str(asn["group_id"]), redirects)
        grp = groups_map.get(gid) if gid else None
        if isinstance(grp, dict) and grp.get("status") in {"active", "dormant"} and not grp.get("split_children"):
            grouped_members.setdefault(gid, []).append(sess)
        elif has_any_groups and not (state.get("failure_state") or {}).get("reason") and skey not in unassigned_since and sess.get("live"):
            staging_candidates.append(sess)
        else:
            fallback_recent.append(sess)

    # Zero-latency path pre-placement: if a brand-new live session shares an unambiguous project
    # directory with a single active group, place it directly into that group instead of bouncing
    # it through the top staging_new section.
    for sess in staging_candidates:
        hinted_gid = find_unambiguous_path_group(grouped_members, sess) if grouped_members else None
        if hinted_gid is not None:
            grouped_members.setdefault(hinted_gid, []).append(sess)
        else:
            staging_new.append(sess)

    # Fold cold 1-session exited/read non-locked non-pinned topic groups into fallback_recent (Other)
    # at projection time while preserving their underlying assignments for zero-cost reactivation.
    for gid in list(grouped_members.keys()):
        members = grouped_members[gid]
        if len(members) != 1:
            continue
        sess = members[0]
        grp = groups_map.get(gid) or {}
        asn = assignments.get(sess["key"]) if isinstance(assignments.get(sess["key"]), dict) else {}
        if (
            grp.get("locked_name")
            or asn.get("pinned")
            or sess.get("live")
            or (sess.get("attention_kind") or "none") != "none"
        ):
            continue
        eff = float(sess.get("effective_active_at", sess.get("mtime", 0.0)))
        if (ts - eff) >= COLD_SINGLETON_FOLD_AGE_SECONDS:
            grouped_members.pop(gid, None)
            fallback_recent.append(sess)

    def _sort_bucket_members(bucket_id: str, items: list[dict[str, Any]]) -> list[dict[str, Any]]:
        persisted = member_order.get(bucket_id)
        if isinstance(persisted, list) and persisted:
            rank = {k: i for i, k in enumerate(persisted)}
            return sorted(
                items,
                key=lambda item: (
                    0 if item["key"] not in rank else 1,
                    rank.get(item["key"], 0),
                    -float(item.get("effective_active_at", item.get("mtime", 0.0))),
                    item["key"],
                ),
            )
        return sorted(
            items,
            key=lambda item: (
                -float(item.get("effective_active_at", item.get("mtime", 0.0))),
                item["key"],
            ),
        )

    projected_groups: list[dict[str, Any]] = []
    for gid, members in grouped_members.items():
        grp = groups_map[gid]
        members_sorted = _sort_bucket_members(gid, members)
        last_active_at = max(float(item.get("effective_active_at", item.get("mtime", 0.0))) for item in members_sorted)
        projected_groups.append(
            {
                "id": gid,
                "name": str(grp.get("name") or gid),
                "desc": str(grp.get("desc") or ""),
                "parent_domain_id": grp.get("parent_domain_id"),
                "parent_domain_name": grp.get("parent_domain_name"),
                "locked_name": bool(grp.get("locked_name", False)),
                "last_active_at": last_active_at,
                "session_count": len(members_sorted),
                "sessions": [compact_member_summary(item) for item in members_sorted],
            }
        )

    if group_order:
        g_rank: dict[str, int] = {}
        for raw_gid in group_order:
            resolved = resolve_redirect(raw_gid, redirects)
            if resolved and resolved not in g_rank:
                g_rank[resolved] = len(g_rank)
        projected_groups.sort(
            key=lambda item: (
                0 if item["id"] not in g_rank else 1,
                g_rank.get(item["id"], 0),
                -item["last_active_at"],
                item["id"],
            )
        )
    else:
        projected_groups.sort(key=lambda item: (-item["last_active_at"], item["id"]))

    staging_sorted = sorted(
        staging_new,
        key=lambda item: (-float(item.get("effective_active_at", item.get("mtime", 0.0)) or 0.0), item["key"]),
    )
    fallback_sorted = _sort_bucket_members(FALLBACK_ORDER_BUCKET, fallback_recent)
    pinned_sorted = sorted(
        pinned_active,
        key=lambda item: (-float(item.get("effective_active_at", item.get("mtime", 0.0)) or 0.0), item["key"]),
    )
    return {
        "ts": ts,
        "projected_groups": projected_groups,
        "staging_sorted": staging_sorted,
        "fallback_sorted": fallback_sorted,
        "pinned_sorted": pinned_sorted,
    }


def _order_topic_and_other_sections(
    state: dict[str, Any],
    topics: list[dict[str, Any]],
    other_section: dict[str, Any] | None,
    *,
    rebase: bool,
) -> list[dict[str, Any]]:
    if other_section is None:
        return list(topics)

    prev = state.get("section_order")
    if not rebase and isinstance(prev, list) and prev:
        prev_ids = [str(item) for item in prev if isinstance(item, str)]
        if OTHER_SECTION_ID in prev_ids:
            other_idx = prev_ids.index(OTHER_SECTION_ID)
            before_ids = prev_ids[:other_idx]
            after_ids = prev_ids[other_idx + 1 :]
            current_idx = {str(topic["id"]): idx for idx, topic in enumerate(topics)}
            insert_at: int | None = None
            for anchor in reversed(before_ids):
                if anchor in current_idx:
                    insert_at = current_idx[anchor] + 1
                    break
            if insert_at is None:
                for anchor in after_ids:
                    if anchor in current_idx:
                        insert_at = current_idx[anchor]
                        break
            if insert_at is not None:
                return topics[:insert_at] + [other_section] + topics[insert_at:]

    other_last_active = float(other_section.get("last_active_at") or 0.0)
    insert_at = len(topics)
    for idx, topic in enumerate(topics):
        if float(topic.get("last_active_at") or 0.0) < other_last_active:
            insert_at = idx
            break
    return topics[:insert_at] + [other_section] + topics[insert_at:]


def _build_sections(
    state: dict[str, Any],
    buckets: dict[str, Any],
    *,
    rebase: bool = False,
) -> list[dict[str, Any]]:
    claimed: set[str] = set()

    pinned_sessions = _dedup_compact_members(
        [compact_member_summary(item) for item in buckets["pinned_sorted"]]
    )
    pinned_section: dict[str, Any] | None = None
    if pinned_sessions:
        claimed.update(str(item["key"]) for item in pinned_sessions)
        pinned_section = {
            "id": PINNED_ACTIVE_SECTION_ID,
            "name": PINNED_ACTIVE_SECTION_NAME,
            "sessions": pinned_sessions,
            "last_active_at": max(_session_effective_at(item) for item in pinned_sessions),
            "kind": "pinned_active",
        }

    topic_sections: list[dict[str, Any]] = []
    for grp in buckets["projected_groups"]:
        sessions: list[dict[str, Any]] = []
        local_seen: set[str] = set()
        for member in grp.get("sessions") or []:
            key = str(member.get("key") or "")
            if not key or key in claimed or key in local_seen:
                continue
            local_seen.add(key)
            sessions.append(member)
        if not sessions:
            continue
        claimed.update(local_seen)
        topic_sections.append(
            {
                "id": str(grp["id"]),
                "name": str(grp.get("name") or grp["id"]),
                "sessions": sessions,
                "last_active_at": max(_session_effective_at(item) for item in sessions),
                "kind": "topic",
            }
        )

    merged_other = [
        compact_member_summary(item) for item in buckets["staging_sorted"]
    ] + [
        compact_member_summary(item) for item in buckets["fallback_sorted"]
    ]
    merged_other = [item for item in merged_other if str(item.get("key") or "") not in claimed]
    merged_other.sort(key=lambda item: (-_session_effective_at(item), str(item.get("key") or "")))
    other_sessions = _dedup_compact_members(merged_other)
    other_section: dict[str, Any] | None = None
    if other_sessions:
        other_section = {
            "id": OTHER_SECTION_ID,
            "name": OTHER_SECTION_NAME,
            "sessions": other_sessions,
            "last_active_at": max(_session_effective_at(item) for item in other_sessions),
            "kind": "other",
        }

    ordered = _order_topic_and_other_sections(state, topic_sections, other_section, rebase=rebase)
    sections: list[dict[str, Any]] = []
    if pinned_section is not None:
        sections.append(pinned_section)
    sections.extend(ordered)
    return sections


def sync_section_order(
    state: dict[str, Any],
    active_sessions: list[dict[str, Any]],
    pinned_active: list[dict[str, Any]],
    *,
    now: float | None = None,
    session_ttl: float = DEFAULT_SESSION_TTL_SECONDS,
    rebase: bool = False,
) -> list[dict[str, Any]]:
    """Persist the host-authoritative section order while leaving projection pure."""
    buckets = _project_buckets(
        state,
        active_sessions,
        pinned_active,
        now=now,
        session_ttl=session_ttl,
    )
    sections = _build_sections(state, buckets, rebase=rebase)
    state["section_order"] = [str(section["id"]) for section in sections]
    return sections


def project_snapshot(
    state: dict[str, Any],
    active_sessions: list[dict[str, Any]],
    pinned_active: list[dict[str, Any]],
    *,
    now: float | None = None,
    session_ttl: float = DEFAULT_SESSION_TTL_SECONDS,
) -> dict[str, Any]:
    """Pure read-time projection applying 36h recency decay, redirect resolution, and stable ordering.

    Never mutates ``state`` and never calls an LLM.
    """
    buckets = _project_buckets(
        state,
        active_sessions,
        pinned_active,
        now=now,
        session_ttl=session_ttl,
    )
    ts = buckets["ts"]
    projected_groups = buckets["projected_groups"]
    staging_sorted = buckets["staging_sorted"]
    fallback_sorted = buckets["fallback_sorted"]
    pinned_sorted = buckets["pinned_sorted"]
    sections = _build_sections(state, buckets, rebase=False)

    return {
        "schema_version": int(state.get("schema_version") or 1),
        "revision": int(state.get("revision") or 0),
        "generated_at": ts,
        "session_ttl_seconds": float(session_ttl),
        "staging_new": [compact_member_summary(item) for item in staging_sorted],
        "groups": projected_groups,
        "fallback_recent": [compact_member_summary(item) for item in fallback_sorted],
        "pinned_active": [compact_member_summary(item) for item in pinned_sorted],
        "sections": sections,
        "failure_state": dict(state.get("failure_state") or {}),
    }
