"""Smartlist orchestration engine implementing UC1-UC8 over storage, ingest, state machine, and LLM."""

from __future__ import annotations

import copy
import json
import threading
import time
from collections.abc import Callable
from typing import Any

from corral_smartlist import llm, state_machine
from corral_smartlist.ingest import (
    DEFAULT_SESSION_TTL_SECONDS,
    fetch_corral_sessions,
    load_title_states,
    normalize_and_filter_sessions,
    probe_source_signature,
)
from corral_smartlist.storage import SmartlistStore

TITLE_READY_AGE_SECONDS = 45.0
FAST_TRACK_BATCH_SIZE = 5
FLUSH_MIN_COUNT = 2
FLUSH_BATCH_LIMIT = 20
FLUSH_MAX_AGE_SECONDS = 5 * 60.0
CONSOLIDATION_INTERVAL_SECONDS = 6 * 3600.0
FRAGMENTATION_CONSOLIDATION_COOLDOWN_SECONDS = 30 * 60.0
FRAGMENTATION_MIN_ACTIVE_GROUPS = 6
FRAGMENTATION_MIN_SINGLETONS = 4
FRAGMENTATION_SINGLETON_RATIO = 0.4
BOOTSTRAP_MIN_SESSIONS = 13
BOOTSTRAP_CHUNK_SIZE = 9
BOOTSTRAP_LOCAL_CLI_CAP = 24


def _is_flush_due(
    unassigned_since: dict[str, float],
    unassigned_flushed_fp: dict[str, str],
    sessions_by_key: dict[str, dict[str, Any]],
    *,
    has_assignable_groups: bool,
    force: bool,
    now: float,
) -> tuple[bool, list[str]]:
    """Evaluate UC3 flush gate using ONLY unflushed/changed sessions for count & age thresholds."""
    buffered_keys = [k for k in unassigned_since if k in sessions_by_key]
    if not buffered_keys:
        return False, []
    if force:
        return True, buffered_keys
    unflushed_keys = [
        k for k in buffered_keys if unassigned_flushed_fp.get(k) != sessions_by_key[k]["input_fp"]
    ]
    if not unflushed_keys:
        return False, buffered_keys
    oldest_unflushed_age = max((now - unassigned_since.get(k, now) for k in unflushed_keys), default=0.0)
    due = (
        len(unflushed_keys) >= FLUSH_MIN_COUNT
        or oldest_unflushed_age >= FLUSH_MAX_AGE_SECONDS
        or not has_assignable_groups
    )
    return due, buffered_keys


def _should_consolidate_for_fragmentation(
    state: dict[str, Any],
    active_counts: dict[str, int],
    *,
    now: float,
) -> bool:
    """Trigger early consolidation when active groups become heavily fragmented with singletons."""
    last_cons = float(state.get("last_consolidation_at") or 0.0)
    if (now - last_cons) < FRAGMENTATION_CONSOLIDATION_COOLDOWN_SECONDS:
        return False
    assignable = state_machine.active_assignable_groups(state)
    populated = [gid for gid in assignable if active_counts.get(gid, 0) > 0]
    if len(populated) < FRAGMENTATION_MIN_ACTIVE_GROUPS:
        return False
    singletons = sum(
        1
        for gid in populated
        if active_counts.get(gid, 0) == 1 and not assignable[gid].get("locked_name")
    )
    return (
        singletons >= FRAGMENTATION_MIN_SINGLETONS
        or (singletons / len(populated)) > FRAGMENTATION_SINGLETON_RATIO
    )


def _cooldown_seconds(reason: str, consecutive_failures: int) -> float:
    if reason == "missing_config":
        return 0.0
    if reason == "auth":
        return 300.0
    if reason == "rate_limited":
        return min(600.0, 60.0 * (2 ** min(consecutive_failures, 3)))
    return min(300.0, 30.0 * (2 ** min(consecutive_failures, 3)))


def _semantic_state_digest(state: dict[str, Any]) -> str:
    stable = {
        k: v
        for k, v in state.items()
        if k not in {"revision", "updated_at", "source_signature", "order_rebased_at", "order_group_ts", "order_member_ts"}
    }
    raw_groups = stable.get("groups")
    if isinstance(raw_groups, dict):
        # Volatile per-group last_active_at ticks from background agents must never churn groups.json.
        stable["groups"] = {
            gid: ({gk: gv for gk, gv in grp.items() if gk != "last_active_at"} if isinstance(grp, dict) else grp)
            for gid, grp in raw_groups.items()
        }
    return json.dumps(stable, sort_keys=True, ensure_ascii=False, separators=(",", ":"))


def _sig_has_real_files(sig: str) -> bool:
    return bool(sig) and any(not part.endswith(":missing") for part in sig.split("|"))


def _is_title_ready(session: dict[str, Any], *, now: float) -> bool:
    tstate = str(session.get("title_state") or "").lower()
    if tstate in {"stable", "failed", "insufficient"}:
        return True
    age = now - float(session.get("effective_active_at") or now)
    return age >= TITLE_READY_AGE_SECONDS


class SmartlistEngine:
    """High-level coordinator for smartlist snapshots, refresh cycles, and status."""

    def __init__(
        self,
        *,
        store: SmartlistStore | None = None,
        transport: llm.LlmTransport | None = None,
        session_fetcher: Callable[[], list[dict[str, Any]]] | None = None,
        title_loader: Callable[[], dict[str, dict[str, Any]]] | None = None,
        signature_prober: Callable[[], str] | None = None,
        clock: Callable[[], float] | None = None,
        session_ttl: float = DEFAULT_SESSION_TTL_SECONDS,
    ) -> None:
        self.store = store or SmartlistStore()
        self._transport = transport
        self._session_fetcher = session_fetcher
        self._title_loader = title_loader
        self._signature_prober = signature_prober
        self._clock = clock or time.time
        self.session_ttl = float(session_ttl)
        self._refresh_lock = threading.Lock()
        self._cached_sig: str | None = None
        self._cached_sessions: tuple[list[dict[str, Any]], list[dict[str, Any]]] | None = None

    def _now(self) -> float:
        return float(self._clock())

    def _get_transport(self) -> llm.LlmTransport:
        if self._transport is not None:
            return self._transport
        return llm.resolve_default_transport()

    @staticmethod
    def _previous_active_keys(state: dict[str, Any]) -> set[str] | None:
        raw_keys = state.get("active_session_keys")
        if isinstance(raw_keys, list) and raw_keys:
            return {str(k) for k in raw_keys if isinstance(k, str) and k}
        return None

    def _fetch_sessions(
        self,
        *,
        previously_active_keys: set[str] | None = None,
    ) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
        raw = self._session_fetcher() if self._session_fetcher is not None else fetch_corral_sessions()
        titles_map = self._title_loader() if self._title_loader is not None else load_title_states()
        return normalize_and_filter_sessions(
            raw,
            now=self._now(),
            session_ttl=self.session_ttl,
            title_cache=titles_map,
            previously_active_keys=previously_active_keys,
        )

    def snapshot(self, *, session_ttl: float | None = None) -> dict[str, Any]:
        """Return a real-time local TTL projection without calling any LLM."""
        now = self._now()
        ttl = self.session_ttl if session_ttl is None else float(session_ttl)
        state = self.store.load()
        raw = self._session_fetcher() if self._session_fetcher is not None else fetch_corral_sessions()
        titles_map = self._title_loader() if self._title_loader is not None else load_title_states()
        active, pinned = normalize_and_filter_sessions(
            raw,
            now=now,
            session_ttl=ttl,
            title_cache=titles_map,
            previously_active_keys=self._previous_active_keys(state),
        )
        return state_machine.project_snapshot(state, active, pinned, now=now, session_ttl=ttl)

    def status(self, *, audit_limit: int = 10) -> dict[str, Any]:
        state = self.store.load()
        groups = state.get("groups") or {}
        active_groups = sum(1 for g in groups.values() if isinstance(g, dict) and g.get("status") == "active")
        dormant_groups = sum(1 for g in groups.values() if isinstance(g, dict) and g.get("status") == "dormant")
        split_groups = sum(1 for g in groups.values() if isinstance(g, dict) and g.get("status") == "split")
        collapsed_groups = sum(1 for g in groups.values() if isinstance(g, dict) and g.get("status") == "collapsed")
        return {
            "schema_version": int(state.get("schema_version") or 1),
            "revision": int(state.get("revision") or 0),
            "updated_at": float(state.get("updated_at") or 0.0),
            "last_consolidation_at": float(state.get("last_consolidation_at") or 0.0),
            "active_groups": active_groups,
            "dormant_groups": dormant_groups,
            "split_groups": split_groups,
            "collapsed_groups": collapsed_groups,
            "assignments_count": len(state.get("assignments") or {}),
            "unassigned_count": len(state.get("unassigned_since") or {}),
            "failure_state": dict(state.get("failure_state") or {}),
            "recent_audit": self.store.read_recent_audit(limit=audit_limit),
        }

    def reset(self, *, purge_locks: bool = False) -> dict[str, Any]:
        fresh, preserved = self.store.reset(purge_locks=purge_locks, now=self._now())
        return {
            "reset": True,
            "revision": fresh["revision"],
            "preserved_locks": preserved,
        }

    def _record_failure(self, state: dict[str, Any], reason: str, *, now: float) -> None:
        fs = state.setdefault("failure_state", {})
        consecutive = int(fs.get("consecutive_failures") or 0) + 1
        cooldown = _cooldown_seconds(reason, consecutive)
        state["failure_state"] = {
            "reason": reason,
            "failed_at": float(now),
            "cooldown_until": float(now) + cooldown if cooldown > 0 else 0.0,
            "consecutive_failures": consecutive,
        }

    def _clear_failure(self, state: dict[str, Any]) -> None:
        state["failure_state"] = {
            "reason": None,
            "failed_at": 0.0,
            "cooldown_until": 0.0,
            "consecutive_failures": 0,
        }

    def _audit(
        self,
        *,
        track: str,
        result: llm.LlmCallResult,
        parse_status: str,
        input_sessions: int,
        active_groups: int,
        actions_summary: dict[str, Any],
    ) -> None:
        self.store.append_audit(
            {
                "ts": round(self._now(), 3),
                "track": track,
                "model": result.model,
                "channel": result.channel,
                "latency_ms": result.latency_ms,
                "parse_status": parse_status,
                "finish_reason": result.finish_reason,
                "input_sessions": input_sessions,
                "active_groups": active_groups,
                "actions_summary": actions_summary,
            }
        )

    def _active_counts(
        self,
        state: dict[str, Any],
        active_sessions: list[dict[str, Any]],
    ) -> tuple[dict[str, int], dict[str, list[dict[str, Any]]]]:
        redirects = state.get("group_redirects") or {}
        assignments = state.get("assignments") or {}
        counts: dict[str, int] = {}
        members: dict[str, list[dict[str, Any]]] = {}
        for sess in active_sessions:
            asn = assignments.get(sess["key"])
            if not isinstance(asn, dict) or not asn.get("group_id"):
                continue
            gid = state_machine.resolve_redirect(str(asn["group_id"]), redirects)
            if gid in (state.get("groups") or {}):
                counts[gid] = counts.get(gid, 0) + 1
                members.setdefault(gid, []).append(sess)
        return counts, members

    def refresh(
        self,
        *,
        consolidate: bool = False,
        force: bool = False,
        on_progress: Callable[[dict[str, Any]], None] | None = None,
    ) -> dict[str, Any]:
        """Run one serialized refresh pass (UC1-UC8) without holding ``groups.lock`` across LLM calls."""
        with self._refresh_lock, self.store.worker_lock():
            return self._refresh_locked(consolidate=consolidate, force=force, on_progress=on_progress)

    def _refresh_locked(
        self,
        *,
        consolidate: bool = False,
        force: bool = False,
        on_progress: Callable[[dict[str, Any]], None] | None = None,
    ) -> dict[str, Any]:
        now = self._now()
        sig = self._signature_prober() if self._signature_prober is not None else probe_source_signature()
        initial_state = self.store.load()
        transport = self._get_transport()

        # Check failure cooldown (missing_config retries immediately once transport is available).
        fs = initial_state.get("failure_state") or {}
        in_cooldown = False
        if not force and fs.get("reason"):
            if fs.get("reason") == "missing_config":
                in_cooldown = not transport.is_available()
            else:
                in_cooldown = now < float(fs.get("cooldown_until") or 0.0)

        actions: dict[str, Any] = {
            "bootstrap_created": 0,
            "fast_assigned": 0,
            "flush_reactivated": 0,
            "flush_created": 0,
            "splits": [],
            "keep_unified": [],
            "collapses": [],
            "merges": 0,
            "reassignments": 0,
            "llm_skipped_reason": None,
        }

        # Stat-only fast path: skip spawning `corral list` and rewriting state when source files
        # have not changed and no time-based work (consolidation, flush, split, cooldown retry) is due.
        cached_is_empty = self._cached_sessions is not None and not self._cached_sessions[0] and not self._cached_sessions[1]
        can_use_sig_fast_path = (
            not force
            and not consolidate
            and (self._session_fetcher is None or self._signature_prober is not None)
            and _sig_has_real_files(sig)
            and self._cached_sig == sig
            and self._cached_sessions is not None
            and (bool(initial_state.get("groups")) or cached_is_empty)
            and not state_machine.has_pending_split_streak(initial_state, now=now)
            and not (fs.get("reason") and not in_cooldown)
        )
        if can_use_sig_fast_path:
            cached_active, cached_pinned = self._cached_sessions
            has_primary_cached = any(
                (now - s["effective_active_at"]) <= self.session_ttl for s in cached_active
            )
            effective_cached_ttl = (
                self.session_ttl
                if has_primary_cached
                else max(self.session_ttl, state_machine.DORMANT_MEMORY_TTL_SECONDS)
            )
            cached_by_key = {
                s["key"]: s for s in cached_active if (now - s["effective_active_at"]) <= effective_cached_ttl
            }
            cached_counts, _ = self._active_counts(initial_state, list(cached_by_key.values()))
            assignable_cached = state_machine.active_assignable_groups(initial_state)
            due_consolidation = len(assignable_cached) >= 2 and (
                (now - float(initial_state.get("last_consolidation_at") or 0.0)) >= CONSOLIDATION_INTERVAL_SECONDS
                or _should_consolidate_for_fragmentation(initial_state, cached_counts, now=now)
            )
            unassigned_map = initial_state.get("unassigned_since") or {}
            unassigned_flushed = initial_state.get("unassigned_flushed_fp") or {}
            due_flush, _ = _is_flush_due(
                unassigned_map,
                unassigned_flushed,
                cached_by_key,
                has_assignable_groups=bool(assignable_cached),
                force=False,
                now=now,
            )
            if not due_consolidation and not due_flush:
                actions["llm_skipped_reason"] = "unchanged"
                snap = state_machine.project_snapshot(
                    initial_state, cached_active, cached_pinned, now=now, session_ttl=self.session_ttl
                )
                return {
                    "revision": initial_state["revision"],
                    "actions": actions,
                    "snapshot": snap,
                }

        active_sessions, pinned_active = self._fetch_sessions(
            previously_active_keys=self._previous_active_keys(initial_state)
        )
        self._cached_sig = sig
        self._cached_sessions = (active_sessions, pinned_active)
        active_by_key = {s["key"]: s for s in active_sessions}

        # Work on an in-memory copy during LLM calls, then merge atomically under LOCK_EX.
        working = copy.deepcopy(initial_state)

        # 1. Local collapse-back evaluation (requires no LLM call).
        collapses = state_machine.evaluate_collapses(working, active_by_key, now=now)
        actions["collapses"] = collapses

        # Update group last_active_at for currently active sessions.
        redirects = working.get("group_redirects") or {}
        assignments = working.setdefault("assignments", {})
        groups = working.setdefault("groups", {})
        unassigned_since = working.setdefault("unassigned_since", {})
        unassigned_fp = working.setdefault("unassigned_fp", {})
        unassigned_flushed_fp = working.setdefault("unassigned_flushed_fp", {})

        # Clean up unassigned tracking for sessions no longer active.
        for skey in list(unassigned_since.keys()):
            if skey not in active_by_key:
                unassigned_since.pop(skey, None)
        for skey in list(unassigned_fp.keys()):
            if skey not in active_by_key:
                unassigned_fp.pop(skey, None)
        for skey in list(unassigned_flushed_fp.keys()):
            if skey not in active_by_key:
                unassigned_flushed_fp.pop(skey, None)

        # Resolve resurrected sessions & classify pending sessions.
        resurrected_split_queue: dict[str, list[dict[str, Any]]] = {}
        pending_fast: list[dict[str, Any]] = []

        for sess in active_sessions:
            if sess.get("is_staging_new"):
                continue
            skey = sess["key"]
            asn = assignments.get(skey)
            if isinstance(asn, dict) and asn.get("group_id"):
                resolved_gid = state_machine.resolve_redirect(str(asn["group_id"]), redirects)
                grp = groups.get(resolved_gid)
                if isinstance(grp, dict) and grp.get("status") == "split" and grp.get("split_children"):
                    # Resurrected session whose parent split: localize strictly among active children.
                    resurrected_split_queue.setdefault(resolved_gid, []).append(sess)
                    continue
                if isinstance(grp, dict) and grp.get("status") in {"active", "dormant"}:
                    asn["group_id"] = resolved_gid
                    grp["status"] = "active"
                    grp["last_active_at"] = max(float(grp.get("last_active_at") or 0.0), sess["effective_active_at"])
                    unassigned_since.pop(skey, None)
                    # UC7: Allow one automatic re-evaluation when title upgrades fallback -> stable.
                    prev_ts = str(asn.get("title_state") or "")
                    if (
                        not asn.get("pinned")
                        and prev_ts == "fallback"
                        and sess["title_state"] == "stable"
                        and not asn.get("reevaluated_on_stable")
                    ):
                        pending_fast.append(sess)
                    continue
            # Unassigned or pointing to deleted group.
            if _is_title_ready(sess, now=now):
                if skey not in unassigned_since:
                    pending_fast.append(sess)
                elif unassigned_fp.get(skey) != sess["input_fp"] and (
                    sess["title_state"] == "stable"
                    and not (isinstance(asn, dict) and asn.get("reevaluated_on_stable"))
                ):
                    pending_fast.append(sess)

        # Zero-latency path pre-assignment for brand-new live sessions not yet title-ready:
        # if their project cwd unambiguously maps to a single active assignable group, place them
        # straight into that group with title_state="fallback" (so UC7 still runs one LLM check
        # once the stable title lands) instead of bouncing them through staging_new.
        assignable_before = state_machine.active_assignable_groups(working)
        counts_before, members_before = self._active_counts(working, active_sessions)
        if assignable_before and members_before:
            active_grouped_members = {
                gid: slist for gid, slist in members_before.items() if gid in assignable_before
            }
            for sess in active_sessions:
                if sess.get("is_staging_new") or not sess.get("live"):
                    continue
                skey = sess["key"]
                if skey in assignments or skey in unassigned_since or _is_title_ready(sess, now=now):
                    continue
                hinted_gid = state_machine.find_unambiguous_path_group(active_grouped_members, sess)
                if hinted_gid is not None:
                    assignments[skey] = {
                        "group_id": hinted_gid,
                        "input_fp": sess["input_fp"],
                        "title_state": "fallback",
                        "source": "path_hint",
                        "pinned": False,
                        "assigned_at": now,
                    }
                    groups[hinted_gid]["last_active_at"] = max(
                        float(groups[hinted_gid].get("last_active_at") or 0.0),
                        sess["effective_active_at"],
                    )
                    counts_before[hinted_gid] = counts_before.get(hinted_gid, 0) + 1
                    active_grouped_members.setdefault(hinted_gid, []).append(sess)

        # Check whether any LLM work is actually pending before testing transport availability
        # so fresh hosts with zero sessions never record spurious `missing_config` failures
        # or churn `groups.json` on periodic polls.
        would_bootstrap = not groups and len(active_sessions) >= BOOTSTRAP_MIN_SESSIONS
        would_resurrect = bool(resurrected_split_queue)
        would_fast = bool(pending_fast) and bool(assignable_before)
        projected_unassigned_since = dict(unassigned_since)
        if pending_fast and not assignable_before:
            for sess in pending_fast:
                projected_unassigned_since.setdefault(sess["key"], now)
        would_flush, _ = _is_flush_due(
            projected_unassigned_since,
            unassigned_flushed_fp,
            active_by_key,
            has_assignable_groups=bool(assignable_before),
            force=force,
            now=now,
        )
        would_split = any(
            count >= state_machine.SPLIT_TRIGGER_COUNT
            and not state_machine._is_group_in_split_cooldown(groups[gid], count, now=now)
            for gid, count in counts_before.items()
            if isinstance(groups.get(gid), dict)
            and groups[gid].get("status") == "active"
            and not groups[gid].get("parent_domain_id")
        )
        due_consolidation_before = (
            consolidate
            or (now - float(working.get("last_consolidation_at") or 0.0)) >= CONSOLIDATION_INTERVAL_SECONDS
            or _should_consolidate_for_fragmentation(working, counts_before, now=now)
        )
        would_consolidate = due_consolidation_before and len(assignable_before) >= 2 and bool(active_sessions)
        has_llm_work = (
            would_bootstrap
            or would_resurrect
            or would_fast
            or would_flush
            or would_split
            or would_consolidate
        )

        # Check if we can skip LLM work entirely.
        if not has_llm_work:
            if pending_fast and not assignable_before:
                for sess in pending_fast:
                    unassigned_since.setdefault(sess["key"], now)
            state_machine.update_split_streaks(working, counts_before, now=now)
            actions["llm_skipped_reason"] = "no_work"
        elif in_cooldown:
            actions["llm_skipped_reason"] = str(fs.get("reason") or "cooldown")
        elif not transport.is_available():
            self._record_failure(working, "missing_config", now=now)
            actions["llm_skipped_reason"] = "missing_config"
        else:
            llm_failed = False
            bootstrap_created_gids: set[str] = set()

            # UC1: Two-phase Cold-Start Bootstrap when groups are empty and > 12 active sessions.
            if not groups and len(active_sessions) >= BOOTSTRAP_MIN_SESSIONS:
                cap = BOOTSTRAP_LOCAL_CLI_CAP if transport.channel == "local_cli" else len(active_sessions)
                seed_pool = [s for s in active_sessions if not s.get("is_staging_new")][:cap]
                name_to_gid: dict[str, str] = {}
                pending_chunks: list[list[dict[str, Any]]] = [
                    seed_pool[offset : offset + BOOTSTRAP_CHUNK_SIZE]
                    for offset in range(0, len(seed_pool), BOOTSTRAP_CHUNK_SIZE)
                ]
                while pending_chunks:
                    chunk = pending_chunks.pop(0)
                    seeded_names = [str(groups[gid].get("name") or "") for gid in name_to_gid.values()]
                    prompt, sid_map = llm.build_bootstrap_prompt(chunk, seeded_names, now=now)
                    res = transport.complete(prompt, track="bootstrap")
                    if not res.ok:
                        self._audit(
                            track="bootstrap",
                            result=res,
                            parse_status=res.error_reason or "error",
                            input_sessions=len(chunk),
                            active_groups=len(groups),
                            actions_summary={"error": res.error_reason},
                        )
                        if res.error_reason == "truncated" and len(chunk) > 2:
                            mid = len(chunk) // 2
                            pending_chunks = [chunk[:mid], chunk[mid:], *pending_chunks]
                            continue
                        self._record_failure(working, res.error_reason or "unreachable", now=now)
                        llm_failed = True
                        break
                    validated, verr = llm.validate_bootstrap_response(res.parsed, sid_map)
                    if verr or validated is None:
                        self._record_failure(working, verr or "schema_rejected", now=now)
                        self._audit(
                            track="bootstrap",
                            result=res,
                            parse_status=verr or "schema_rejected",
                            input_sessions=len(chunk),
                            active_groups=len(groups),
                            actions_summary={"error": verr},
                        )
                        llm_failed = True
                        break
                    self._clear_failure(working)
                    for g_spec in validated["groups"]:
                        raw_name = g_spec["name"].strip()
                        norm_name = raw_name.lower()
                        gid = name_to_gid.get(norm_name)
                        if gid is None:
                            gid = state_machine.new_group_id("grp")
                            groups[gid] = state_machine.make_group_record(
                                name=raw_name, desc=g_spec["desc"], now=now
                            )
                            name_to_gid[norm_name] = gid
                            bootstrap_created_gids.add(gid)
                            actions["bootstrap_created"] += 1
                        for skey in g_spec["session_keys"]:
                            sess = active_by_key[skey]
                            assignments[skey] = {
                                "group_id": gid,
                                "input_fp": sess["input_fp"],
                                "title_state": sess["title_state"],
                                "source": "llm",
                                "pinned": False,
                                "assigned_at": now,
                            }
                            groups[gid]["last_active_at"] = max(
                                float(groups[gid].get("last_active_at") or 0.0), sess["effective_active_at"]
                            )
                            unassigned_since.pop(skey, None)
                    for skey in validated["unassigned"]:
                        sess = active_by_key[skey]
                        unassigned_since.setdefault(skey, now)
                        unassigned_fp[skey] = sess["input_fp"]
                    self._audit(
                        track="bootstrap",
                        result=res,
                        parse_status="ok",
                        input_sessions=len(chunk),
                        active_groups=len(state_machine.active_assignable_groups(working)),
                        actions_summary={"created": actions["bootstrap_created"]},
                    )
                    if on_progress is not None and pending_chunks:
                        try:
                            working["revision"] = int(working.get("revision") or 0) + 1
                            working["updated_at"] = self._now()
                            on_progress(
                                state_machine.project_snapshot(
                                    working, active_sessions, pinned_active, now=self._now(), session_ttl=self.session_ttl
                                )
                            )
                        except Exception:
                            pass
                if not llm_failed and len(state_machine.active_root_groups(working)) >= 2:
                    consolidate = True
                # Bootstrap already classified the active pool; clear pending_fast.
                pending_fast = []

            # UC7b: Resurrected sessions whose parent split -> localize strictly among parent's active children.
            if not llm_failed:
                for pid, sess_list in resurrected_split_queue.items():
                    parent = groups.get(pid) or {}
                    child_ids = [cid for cid in (parent.get("split_children") or []) if cid in groups]
                    child_groups = {
                        cid: groups[cid]
                        for cid in child_ids
                        if isinstance(groups.get(cid), dict) and groups[cid].get("status") == "active"
                    }
                    if not child_groups:
                        continue
                    for offset in range(0, len(sess_list), FAST_TRACK_BATCH_SIZE):
                        batch = sess_list[offset : offset + FAST_TRACK_BATCH_SIZE]
                        prompt, sid_map, gid_map = llm.build_fast_track_prompt(child_groups, batch, now=now)
                        res = transport.complete(prompt, track="fast")
                        if not res.ok:
                            self._record_failure(working, res.error_reason or "unreachable", now=now)
                            llm_failed = True
                            break
                        decisions, verr = llm.validate_fast_track_response(res.parsed, sid_map, gid_map)
                        if verr or decisions is None:
                            self._record_failure(working, verr or "schema_rejected", now=now)
                            llm_failed = True
                            break
                        self._clear_failure(working)
                        for skey, chosen_gid in decisions.items():
                            sess = active_by_key[skey]
                            if chosen_gid:
                                assignments[skey] = {
                                    "group_id": chosen_gid,
                                    "input_fp": sess["input_fp"],
                                    "title_state": sess["title_state"],
                                    "source": "llm",
                                    "pinned": False,
                                    "assigned_at": now,
                                }
                                groups[chosen_gid]["last_active_at"] = max(
                                    float(groups[chosen_gid].get("last_active_at") or 0.0),
                                    sess["effective_active_at"],
                                )
                                unassigned_since.pop(skey, None)
                                actions["fast_assigned"] += 1
                            else:
                                unassigned_since.setdefault(skey, now)

            # UC2: Fast Track Incremental Assignment (against active groups only).
            assignable = state_machine.active_assignable_groups(working)
            if not llm_failed and pending_fast:
                if not assignable:
                    # No active groups yet -> move directly into unassigned buffer for Flush.
                    for sess in pending_fast:
                        unassigned_since.setdefault(sess["key"], now)
                else:
                    for offset in range(0, len(pending_fast), FAST_TRACK_BATCH_SIZE):
                        batch = pending_fast[offset : offset + FAST_TRACK_BATCH_SIZE]
                        prompt, sid_map, gid_map = llm.build_fast_track_prompt(assignable, batch, now=now)
                        res = transport.complete(prompt, track="fast")
                        if not res.ok:
                            self._record_failure(working, res.error_reason or "unreachable", now=now)
                            self._audit(
                                track="fast",
                                result=res,
                                parse_status=res.error_reason or "error",
                                input_sessions=len(batch),
                                active_groups=len(assignable),
                                actions_summary={"error": res.error_reason},
                            )
                            llm_failed = True
                            break
                        decisions, verr = llm.validate_fast_track_response(res.parsed, sid_map, gid_map)
                        if verr or decisions is None:
                            self._record_failure(working, verr or "schema_rejected", now=now)
                            self._audit(
                                track="fast",
                                result=res,
                                parse_status=verr or "schema_rejected",
                                input_sessions=len(batch),
                                active_groups=len(assignable),
                                actions_summary={"error": verr},
                            )
                            llm_failed = True
                            break
                        self._clear_failure(working)
                        batch_assigned = 0
                        for skey, chosen_gid in decisions.items():
                            sess = active_by_key[skey]
                            prev = assignments.get(skey) if isinstance(assignments.get(skey), dict) else {}
                            reeval_flag = bool(
                                prev.get("title_state") == "fallback" and sess["title_state"] == "stable"
                            )
                            if chosen_gid:
                                assignments[skey] = {
                                    "group_id": chosen_gid,
                                    "input_fp": sess["input_fp"],
                                    "title_state": sess["title_state"],
                                    "source": "llm",
                                    "pinned": bool(prev.get("pinned", False)),
                                    "assigned_at": now,
                                    "reevaluated_on_stable": reeval_flag or bool(prev.get("reevaluated_on_stable")),
                                }
                                groups[chosen_gid]["last_active_at"] = max(
                                    float(groups[chosen_gid].get("last_active_at") or 0.0),
                                    sess["effective_active_at"],
                                )
                                unassigned_since.pop(skey, None)
                                unassigned_fp.pop(skey, None)
                                unassigned_flushed_fp.pop(skey, None)
                                batch_assigned += 1
                                actions["fast_assigned"] += 1
                            else:
                                # Omitted sids remain pending; explicit unassigned evicts non-pinned stale
                                # fallback assignment and enters the unassigned buffer.
                                if skey in assignments and not prev.get("pinned"):
                                    assignments.pop(skey, None)
                                unassigned_since.setdefault(skey, now)
                                unassigned_fp[skey] = sess["input_fp"]
                        self._audit(
                            track="fast",
                            result=res,
                            parse_status="ok",
                            input_sessions=len(batch),
                            active_groups=len(assignable),
                            actions_summary={"assigned": batch_assigned},
                        )

            # UC3: Unassigned Buffer Flush (when unflushed >= 2 or oldest unflushed >= 5 min or force).
            if not llm_failed and unassigned_since:
                assignable_for_flush = state_machine.active_assignable_groups(working)
                should_flush, buffered_keys = _is_flush_due(
                    unassigned_since,
                    unassigned_flushed_fp,
                    active_by_key,
                    has_assignable_groups=bool(assignable_for_flush),
                    force=force,
                    now=now,
                )
                if should_flush:
                    buffered_sessions = [active_by_key[k] for k in buffered_keys[:FLUSH_BATCH_LIMIT]]
                    dormant_pool = state_machine.dormant_reactivation_pool(working, now=now)
                    active_names = [str(g.get("name") or "") for g in assignable_for_flush.values()]
                    split_parent_names = [
                        str(g.get("name") or "")
                        for g in groups.values()
                        if isinstance(g, dict) and g.get("status") == "split" and g.get("name")
                    ]
                    prompt, sid_map, gid_map = llm.build_flush_prompt(
                        buffered_sessions,
                        dormant_pool,
                        active_names,
                        now=now,
                        split_parent_names=split_parent_names,
                    )
                    res = transport.complete(prompt, track="flush")
                    if not res.ok:
                        self._record_failure(working, res.error_reason or "unreachable", now=now)
                        self._audit(
                            track="flush",
                            result=res,
                            parse_status=res.error_reason or "error",
                            input_sessions=len(buffered_sessions),
                            active_groups=len(active_names),
                            actions_summary={"error": res.error_reason},
                        )
                        llm_failed = True
                    else:
                        validated, verr = llm.validate_flush_response(
                            res.parsed,
                            sid_map,
                            gid_map,
                            blocked_parent_prefixes=split_parent_names,
                        )
                        if verr or validated is None:
                            self._record_failure(working, verr or "schema_rejected", now=now)
                            self._audit(
                                track="flush",
                                result=res,
                                parse_status=verr or "schema_rejected",
                                input_sessions=len(buffered_sessions),
                                active_groups=len(active_names),
                                actions_summary={"error": verr},
                            )
                            llm_failed = True
                        else:
                            self._clear_failure(working)
                            for item in validated["reactivate"]:
                                gid = item["group_id"]
                                grp = groups.get(gid)
                                if not isinstance(grp, dict) or grp.get("status") != "dormant":
                                    continue
                                grp["status"] = "active"
                                actions["flush_reactivated"] += 1
                                for skey in item["session_keys"]:
                                    sess = active_by_key[skey]
                                    assignments[skey] = {
                                        "group_id": gid,
                                        "input_fp": sess["input_fp"],
                                        "title_state": sess["title_state"],
                                        "source": "llm",
                                        "pinned": False,
                                        "assigned_at": now,
                                    }
                                    grp["last_active_at"] = max(
                                        float(grp.get("last_active_at") or 0.0), sess["effective_active_at"]
                                    )
                                    unassigned_since.pop(skey, None)
                                    unassigned_fp.pop(skey, None)
                                    unassigned_flushed_fp.pop(skey, None)
                            existing_root_by_norm = {
                                str(g.get("name") or "").strip().lower(): egid
                                for egid, g in state_machine.active_root_groups(working).items()
                                if str(g.get("name") or "").strip()
                            }
                            for item in validated["create"]:
                                norm_name = item["name"].strip().lower()
                                existing_gid = existing_root_by_norm.get(norm_name)
                                if existing_gid is not None and existing_gid in groups:
                                    gid = existing_gid
                                    grp = groups[gid]
                                else:
                                    gid = state_machine.new_group_id("grp")
                                    grp = state_machine.make_group_record(name=item["name"], desc=item["desc"], now=now)
                                    groups[gid] = grp
                                    existing_root_by_norm[norm_name] = gid
                                    actions["flush_created"] += 1
                                for skey in item["session_keys"]:
                                    sess = active_by_key[skey]
                                    assignments[skey] = {
                                        "group_id": gid,
                                        "input_fp": sess["input_fp"],
                                        "title_state": sess["title_state"],
                                        "source": "llm",
                                        "pinned": False,
                                        "assigned_at": now,
                                    }
                                    grp["last_active_at"] = max(
                                        float(grp.get("last_active_at") or 0.0), sess["effective_active_at"]
                                    )
                                    unassigned_since.pop(skey, None)
                                    unassigned_fp.pop(skey, None)
                                    unassigned_flushed_fp.pop(skey, None)
                            for sess in buffered_sessions:
                                skey = sess["key"]
                                if skey in unassigned_since:
                                    unassigned_fp[skey] = sess["input_fp"]
                                    unassigned_flushed_fp[skey] = sess["input_fp"]
                            self._audit(
                                track="flush",
                                result=res,
                                parse_status="ok",
                                input_sessions=len(buffered_sessions),
                                active_groups=len(state_machine.active_assignable_groups(working)),
                                actions_summary={
                                    "reactivated": actions["flush_reactivated"],
                                    "created": actions["flush_created"],
                                },
                            )

            # UC5: Dynamic Domain Area Localized Split evaluation.
            counts, members_by_group = self._active_counts(working, active_sessions)
            state_machine.update_split_streaks(working, counts, now=now)
            if not llm_failed:
                for gid, count in list(counts.items()):
                    if not state_machine.should_split_group(working, gid, count, now=now):
                        continue
                    grp = groups[gid]
                    group_sessions = members_by_group.get(gid, [])
                    prompt, sid_map = llm.build_split_prompt(
                        str(grp.get("name") or ""), str(grp.get("desc") or ""), group_sessions, now=now
                    )
                    res = transport.complete(prompt, track="split")
                    if not res.ok:
                        self._record_failure(working, res.error_reason or "unreachable", now=now)
                        self._audit(
                            track="split",
                            result=res,
                            parse_status=res.error_reason or "error",
                            input_sessions=len(group_sessions),
                            active_groups=len(state_machine.active_assignable_groups(working)),
                            actions_summary={"error": res.error_reason},
                        )
                        llm_failed = True
                        break
                    validated, verr = llm.validate_split_response(res.parsed, sid_map)
                    if verr or validated is None:
                        self._record_failure(working, verr or "schema_rejected", now=now)
                        self._audit(
                            track="split",
                            result=res,
                            parse_status=verr or "schema_rejected",
                            input_sessions=len(group_sessions),
                            active_groups=len(state_machine.active_assignable_groups(working)),
                            actions_summary={"error": verr},
                        )
                        llm_failed = True
                        break
                    self._clear_failure(working)
                    if validated["action"] == "keep_unified":
                        state_machine.apply_keep_unified(working, gid, count, now=now)
                        actions["keep_unified"].append(gid)
                        self._audit(
                            track="split",
                            result=res,
                            parse_status="ok",
                            input_sessions=len(group_sessions),
                            active_groups=len(state_machine.active_assignable_groups(working)),
                            actions_summary={"action": "keep_unified", "group_id": gid},
                        )
                    else:
                        child_ids = state_machine.apply_split(working, gid, validated["sub_groups"], now=now)
                        actions["splits"].append({"parent_id": gid, "child_ids": child_ids})
                        self._audit(
                            track="split",
                            result=res,
                            parse_status="ok",
                            input_sessions=len(group_sessions),
                            active_groups=len(state_machine.active_assignable_groups(working)),
                            actions_summary={"action": "split", "parent_id": gid, "children": len(child_ids)},
                        )

            # UC6: Periodic & Fragmentation-Triggered Slow-Track Consolidation.
            counts_for_cons, members_by_group = self._active_counts(working, active_sessions)
            due_consolidation = (
                consolidate
                or (now - float(working.get("last_consolidation_at") or 0.0)) >= CONSOLIDATION_INTERVAL_SECONDS
                or _should_consolidate_for_fragmentation(working, counts_for_cons, now=now)
            )
            assignable_now = state_machine.active_assignable_groups(working)
            if not llm_failed and due_consolidation and len(assignable_now) >= 2:
                titles_by_group = {
                    gid: [s["title"] for s in slist] for gid, slist in members_by_group.items()
                }
                prompt, gid_map, sid_map = llm.build_consolidate_prompt(
                    assignable_now, titles_by_group, members_by_group=members_by_group
                )
                res = transport.complete(prompt, track="consolidate")
                if not res.ok:
                    self._record_failure(working, res.error_reason or "unreachable", now=now)
                    self._audit(
                        track="consolidate",
                        result=res,
                        parse_status=res.error_reason or "error",
                        input_sessions=len(active_sessions),
                        active_groups=len(assignable_now),
                        actions_summary={"error": res.error_reason},
                    )
                else:
                    pinned_gids = {
                        state_machine.resolve_redirect(str(asn.get("group_id") or ""), redirects)
                        for asn in assignments.values()
                        if isinstance(asn, dict) and asn.get("pinned") and asn.get("group_id")
                    }
                    validated, verr = llm.validate_consolidate_response(
                        res.parsed,
                        gid_map,
                        assignable_now,
                        pinned_group_ids=pinned_gids,
                        sid_map=sid_map,
                    )
                    if verr or validated is None:
                        self._record_failure(working, verr or "schema_rejected", now=now)
                        self._audit(
                            track="consolidate",
                            result=res,
                            parse_status=verr or "schema_rejected",
                            input_sessions=len(active_sessions),
                            active_groups=len(assignable_now),
                            actions_summary={"error": verr},
                        )
                    else:
                        self._clear_failure(working)
                        for merge in validated["merges"]:
                            target_id = merge["target_id"]
                            if target_id not in groups:
                                continue
                            for src_id in merge["source_ids"]:
                                if src_id not in groups or src_id == target_id:
                                    continue
                                working.setdefault("group_redirects", {})[src_id] = target_id
                                src_parent_id = groups[src_id].get("parent_domain_id")
                                groups[src_id]["status"] = "collapsed"
                                if src_parent_id and isinstance(groups.get(src_parent_id), dict):
                                    parent_children = groups[src_parent_id].get("split_children") or []
                                    groups[src_parent_id]["split_children"] = [
                                        cid for cid in parent_children if cid != src_id
                                    ]
                                for asn in assignments.values():
                                    if (
                                        isinstance(asn, dict)
                                        and asn.get("group_id") == src_id
                                        and not asn.get("pinned")
                                    ):
                                        asn["group_id"] = target_id
                                actions["merges"] += 1
                        extra_collapses = state_machine.collapse_single_child_parents(
                            working, active_by_key, now=now
                        )
                        if extra_collapses:
                            actions["collapses"].extend(extra_collapses)
                        for gid, new_desc in validated["desc_updates"].items():
                            if gid in groups and isinstance(groups[gid], dict):
                                groups[gid]["desc"] = new_desc
                        for gid, new_name in (validated.get("name_updates") or {}).items():
                            if (
                                gid in groups
                                and isinstance(groups[gid], dict)
                                and not groups[gid].get("locked_name")
                            ):
                                groups[gid]["name"] = new_name
                        for move in validated.get("reassignments") or []:
                            skey = move["session_key"]
                            sess = active_by_key.get(skey)
                            if sess is None:
                                continue
                            prev = assignments.get(skey) if isinstance(assignments.get(skey), dict) else {}
                            if prev.get("pinned"):
                                continue
                            target_id = move["target_id"]
                            if target_id is None:
                                if skey in assignments:
                                    assignments.pop(skey, None)
                                    unassigned_since[skey] = now
                                    unassigned_fp[skey] = sess["input_fp"]
                                    unassigned_flushed_fp[skey] = sess["input_fp"]
                                    actions["reassignments"] += 1
                            elif target_id in groups and groups[target_id].get("status") == "active":
                                current_gid = state_machine.resolve_redirect(str(prev.get("group_id") or ""), redirects)
                                if current_gid != target_id:
                                    assignments[skey] = {
                                        "group_id": target_id,
                                        "input_fp": sess["input_fp"],
                                        "title_state": sess["title_state"],
                                        "source": "llm",
                                        "pinned": False,
                                        "assigned_at": now,
                                        "reevaluated_on_stable": bool(prev.get("reevaluated_on_stable")),
                                    }
                                    groups[target_id]["last_active_at"] = max(
                                        float(groups[target_id].get("last_active_at") or 0.0),
                                        sess["effective_active_at"],
                                    )
                                    unassigned_since.pop(skey, None)
                                    unassigned_fp.pop(skey, None)
                                    unassigned_flushed_fp.pop(skey, None)
                                    actions["reassignments"] += 1
                        working["last_consolidation_at"] = now
                        self._audit(
                            track="consolidate",
                            result=res,
                            parse_status="ok",
                            input_sessions=len(active_sessions),
                            active_groups=len(state_machine.active_assignable_groups(working)),
                            actions_summary={
                                "merges": actions["merges"],
                                "desc_updates": len(validated["desc_updates"]),
                                "name_updates": len(validated.get("name_updates") or {}),
                                "reassignments": actions["reassignments"],
                            },
                        )

            # Post-bootstrap anti-singleton guard: after cross-chunk consolidation finishes,
            # dissolve any newly seeded root group still holding < 2 active sessions into fallback_recent.
            if bootstrap_created_gids:
                post_boot_counts, post_boot_members = self._active_counts(working, active_sessions)
                for gid in list(bootstrap_created_gids):
                    grp = groups.get(gid)
                    if (
                        not isinstance(grp, dict)
                        or grp.get("status") != "active"
                        or grp.get("locked_name")
                        or grp.get("parent_domain_id")
                    ):
                        continue
                    if post_boot_counts.get(gid, 0) >= 2:
                        continue
                    members = post_boot_members.get(gid, [])
                    if any(
                        isinstance(assignments.get(s["key"]), dict) and assignments[s["key"]].get("pinned")
                        for s in members
                    ):
                        continue
                    for sess in members:
                        skey = sess["key"]
                        assignments.pop(skey, None)
                        unassigned_since[skey] = now
                        unassigned_fp[skey] = sess["input_fp"]
                        unassigned_flushed_fp[skey] = sess["input_fp"]
                    groups.pop(gid, None)

        # Finalize active/dormant statuses, GC expired >14d dormant groups, and sync host stable order.
        final_counts, _ = self._active_counts(working, active_sessions)
        state_machine.sync_dormant_statuses(working, final_counts, now=now)
        did_bootstrap = actions["bootstrap_created"] > 0
        state_machine.sync_stable_order(
            working,
            active_sessions,
            rebase=(force or did_bootstrap),
            now=now,
            pinned_active=pinned_active,
            session_ttl=self.session_ttl,
        )
        working["active_session_keys"] = [s["key"] for s in active_sessions]
        if _sig_has_real_files(sig):
            working["source_signature"] = sig

        # Persist atomically under LOCK_EX only when semantic state changed, preserving concurrent user pins/renames.
        if _semantic_state_digest(working) != _semantic_state_digest(initial_state):
            saved = self.store.update_merged(lambda _cur: working, now=now, bump_revision=True)
        else:
            saved = initial_state
        snap = state_machine.project_snapshot(
            saved, active_sessions, pinned_active, now=now, session_ttl=self.session_ttl
        )
        return {
            "revision": saved["revision"],
            "actions": actions,
            "snapshot": snap,
        }
