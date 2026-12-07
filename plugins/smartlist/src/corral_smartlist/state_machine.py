"""Dynamic Domain Area state machine, redirect resolution, and local TTL projection."""

from __future__ import annotations

import time
import uuid
from typing import Any

from corral_smartlist.ingest import DEFAULT_SESSION_TTL_SECONDS, compact_member_summary

DORMANT_MEMORY_TTL_SECONDS = 14 * 24 * 3600.0
HYSTERESIS_COOLDOWN_SECONDS = 24 * 3600.0
SPLIT_TRIGGER_COUNT = 9
SPLIT_PERSIST_CHECKS = 2
SPLIT_PERSIST_SECONDS = 30 * 60.0
SPLIT_COOLDOWN_BYPASS_DELTA = 4
COLLAPSE_TRIGGER_COUNT = 4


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
    """Track consecutive overflow checks and start timestamps per root group."""
    streaks = state.setdefault("split_streaks", {})
    groups = state.get("groups") or {}
    for gid in list(streaks.keys()):
        grp = groups.get(gid)
        if (
            not isinstance(grp, dict)
            or grp.get("status") != "active"
            or grp.get("parent_domain_id")
            or active_counts.get(gid, 0) < SPLIT_TRIGGER_COUNT
        ):
            streaks.pop(gid, None)
    for gid, count in active_counts.items():
        grp = groups.get(gid)
        if not isinstance(grp, dict) or grp.get("status") != "active" or grp.get("parent_domain_id"):
            continue
        if count >= SPLIT_TRIGGER_COUNT:
            rec = streaks.get(gid)
            if isinstance(rec, dict):
                rec["checks"] = int(rec.get("checks") or 0) + 1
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
    - Every child named ``<Parent> · <Subtopic>`` with ``parent_domain_id = parent_id``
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
        raw_sub = str(sg.get("subtopic") or sg.get("name") or "").strip()
        if not raw_sub:
            raise ValueError("Split sub-group requires a non-empty subtopic name.")
        prefix = f"{parent_name} · "
        full_name = raw_sub if raw_sub.startswith(prefix) else f"{prefix}{raw_sub}"
        cid = new_group_id("grp")
        groups[cid] = make_group_record(
            name=full_name,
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
    return child_ids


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

        # Atomic collapse-back: reactivate parent, retire children with tombstones & redirects.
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

    # Garbage-collect expired dormant groups (> 14 days inactive) unless locked.
    for gid, grp in list(groups.items()):
        if not isinstance(grp, dict) or grp.get("status") != "dormant" or grp.get("locked_name"):
            continue
        last_active = float(grp.get("last_active_at") or grp.get("created_at") or 0.0)
        if (now - last_active) > dormant_memory_ttl:
            groups.pop(gid, None)
            gc_removed += 1
            for old_id, target in list(redirects.items()):
                if target == gid or old_id == gid:
                    redirects.pop(old_id, None)
            for skey, asn in list(assignments.items()):
                if isinstance(asn, dict) and asn.get("group_id") == gid and not asn.get("pinned"):
                    assignments.pop(skey, None)

    return {"demoted": demoted, "gc_removed": gc_removed}


def project_snapshot(
    state: dict[str, Any],
    active_sessions: list[dict[str, Any]],
    pinned_active: list[dict[str, Any]],
    *,
    now: float | None = None,
    session_ttl: float = DEFAULT_SESSION_TTL_SECONDS,
) -> dict[str, Any]:
    """Pure read-time projection applying 72h recency decay, redirect resolution, and canonical ordering.

    Never mutates ``state`` and never calls an LLM.
    """
    ts = float(time.time() if now is None else now)
    groups_map = state.get("groups") or {}
    redirects = state.get("group_redirects") or {}
    assignments = state.get("assignments") or {}

    unassigned_since = state.get("unassigned_since") or {}
    has_any_groups = any(
        isinstance(g, dict) and g.get("status") in {"active", "dormant"} and not g.get("split_children")
        for g in groups_map.values()
    )

    grouped_members: dict[str, list[dict[str, Any]]] = {}
    staging_new: list[dict[str, Any]] = []
    fallback_recent: list[dict[str, Any]] = []

    for sess in active_sessions:
        eff = float(sess.get("effective_active_at", sess.get("mtime", 0.0)))
        if (ts - eff) > session_ttl:
            continue
        if sess.get("is_staging_new"):
            staging_new.append(sess)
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
            staging_new.append(sess)
        else:
            fallback_recent.append(sess)

    projected_groups: list[dict[str, Any]] = []
    for gid, members in grouped_members.items():
        grp = groups_map[gid]
        members_sorted = sorted(
            members,
            key=lambda item: (
                0 if (item.get("live") or (item.get("attention_kind") or "none") != "none") else 1,
                -float(item.get("effective_active_at", item.get("mtime", 0.0))),
                item["key"],
            ),
        )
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

    projected_groups.sort(key=lambda item: (-item["last_active_at"], item["id"]))
    staging_sorted = sorted(staging_new, key=lambda item: (-item["effective_active_at"], item["key"]))
    fallback_sorted = sorted(fallback_recent, key=lambda item: (-item["effective_active_at"], item["key"]))
    pinned_sorted = sorted(pinned_active, key=lambda item: (-item["effective_active_at"], item["key"]))

    return {
        "schema_version": int(state.get("schema_version") or 1),
        "revision": int(state.get("revision") or 0),
        "generated_at": ts,
        "session_ttl_seconds": float(session_ttl),
        "staging_new": [compact_member_summary(item) for item in staging_sorted],
        "groups": projected_groups,
        "fallback_recent": [compact_member_summary(item) for item in fallback_sorted],
        "pinned_active": [compact_member_summary(item) for item in pinned_sorted],
        "failure_state": dict(state.get("failure_state") or {}),
    }
