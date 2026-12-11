//! Search and message-location RPC handlers (`search`, `search.fulltext`, `session.locate_message`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};

use crate::message_cache::global_message_cache;
use crate::protocol::{err_response, ok_response, ChannelId};
use crate::rpc::session_list::session_wire_payload;
use crate::rpc::{cached_hosted_tmux_sessions, load_cached_or_fresh_snapshot};
use crate::rpc_helpers::load_cached_titles;
use crate::worker::RpcContext;
use corral_core::control::{detect_installed_runtimes, installed_runtime_ids};

const MAX_CONCURRENT_FULLTEXT_SEARCHES: usize = 4;

static ACTIVE_FULLTEXT_SEARCHES: AtomicUsize = AtomicUsize::new(0);
static CHANNEL_SEARCH_CANCEL: OnceLock<Mutex<HashMap<ChannelId, Arc<AtomicBool>>>> =
    OnceLock::new();

struct SearchSlotGuard;

impl SearchSlotGuard {
    fn try_acquire() -> Option<Self> {
        let mut cur = ACTIVE_FULLTEXT_SEARCHES.load(Ordering::Acquire);
        loop {
            if cur >= MAX_CONCURRENT_FULLTEXT_SEARCHES {
                return None;
            }
            match ACTIVE_FULLTEXT_SEARCHES.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self),
                Err(next) => cur = next,
            }
        }
    }
}

impl Drop for SearchSlotGuard {
    fn drop(&mut self) {
        ACTIVE_FULLTEXT_SEARCHES.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Cancels any previous in-flight search on the same channel and returns a fresh cancel flag.
fn register_channel_search_cancel(ctx: Option<&RpcContext>) -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    let Some(ctx) = ctx else {
        return flag;
    };
    let map = CHANNEL_SEARCH_CANCEL.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = map.lock() {
        if let Some(prev) = guard.insert(ctx.channel_id, Arc::clone(&flag)) {
            prev.store(true, Ordering::Relaxed);
        }
        // Keep map bounded if channels disconnect without clearing.
        if guard.len() > 256 {
            guard.retain(|_, v| !v.load(Ordering::Relaxed));
        }
    }
    flag
}

pub fn handle_search_rpc(
    req_id: Value,
    method: &str,
    params: &Value,
    ctx: Option<&RpcContext>,
) -> Option<Value> {
    match method {
        "search" => {
            let q = params.get("q").and_then(Value::as_str).unwrap_or("");
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(30);
            let installed = detect_installed_runtimes();
            let runtimes = installed_runtime_ids(&installed)
                .map(str::to_string)
                .collect();
            let hits = corral_core::search::search_sessions(q, Some(runtimes), limit);
            let list_payload = crate::rpc::session_list::build_sessions_list_payload(
                &json!({ "q": q, "limit": limit }),
            );
            let sessions = list_payload
                .get("sessions")
                .cloned()
                .unwrap_or_else(|| json!([]));
            Some(ok_response(
                req_id,
                json!({ "hits": hits, "sessions": sessions }),
            ))
        }
        "search.fulltext" => Some(handle_search_fulltext(req_id, params, ctx)),
        "session.locate_message" | "session.locateMessage" => {
            Some(handle_locate_message(req_id, params))
        }
        _ => None,
    }
}

fn handle_search_fulltext(req_id: Value, params: &Value, ctx: Option<&RpcContext>) -> Value {
    let q = params.get("q").and_then(Value::as_str).unwrap_or("").trim();
    let offset = params
        .get("offset")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(0);
    let top = params
        .get("top")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, 200))
        .unwrap_or(40);
    let max_lines = params
        .get("max_lines")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, 20))
        .unwrap_or(5);
    let requested_runtimes: Option<Vec<String>> = params
        .get("runtime")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(|s| vec![s.trim().to_string()])
        .or_else(|| {
            params.get("runtimes").and_then(Value::as_array).map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
        });

    if q.is_empty() {
        return ok_response(
            req_id,
            json!({ "total": 0, "offset": 0, "has_more": false, "matches": [] }),
        );
    }

    let cancel = register_channel_search_cancel(ctx);
    let Some(_slot) = SearchSlotGuard::try_acquire() else {
        return err_response(req_id, "unavailable", "Search busy, retry shortly");
    };

    let installed = detect_installed_runtimes();
    let runtime_filter: Vec<String> = installed_runtime_ids(&installed)
        .filter(|rt| {
            requested_runtimes
                .as_ref()
                .is_none_or(|rts| rts.iter().any(|r| r == rt))
        })
        .map(str::to_string)
        .collect();
    let now = corral_core::attention::now_unix_f64();
    let mut sidebar_snap = load_cached_or_fresh_snapshot(200);
    let hosted = cached_hosted_tmux_sessions(false);
    corral_core::scanner::reconcile_live_hosted_overlay(&mut sidebar_snap, &hosted, now);
    let overlay_sessions: Vec<corral_core::snapshot::SnapshotSession> = sidebar_snap
        .sessions
        .values()
        .flatten()
        .filter(|s| runtime_filter.contains(&s.source))
        .cloned()
        .collect();

    let titles_map = load_cached_titles();
    let layout = corral_core::layout::LayoutStore::default_store().read_snapshot();
    let active_runs = corral_core::control::load_active_runs();
    let attention_map =
        corral_core::attention::load_attention_map(&corral_core::paths::attention_db_path());

    let svc = corral_core::search_index::global_search_service();
    let outcome = if svc.is_started() {
        match svc.query_fulltext_page(
            q,
            Some(&runtime_filter),
            offset,
            top,
            max_lines,
            &titles_map,
            &overlay_sessions,
        ) {
            Ok(outcome) => outcome,
            Err(_) => {
                return err_response(req_id, "unavailable", "Indexing search…");
            }
        }
    } else {
        // Direct library/test RPC path (no background daemon loop started):
        // check SQLite cache first, falling back to cancellable candidate search over the
        // current sidebar snapshot so unit tests stay fast even on a cold temp cache dir.
        let cache_db = corral_core::search_index::SearchCacheDb::default_store();
        let expected_sigs: HashMap<String, String> = overlay_sessions
            .iter()
            .map(|s| {
                (
                    s.key(),
                    corral_core::search_index::signature_for_snapshot_session(s),
                )
            })
            .collect();
        let cached_entries = cache_db.get_matching_entries(&expected_sigs);
        if !cached_entries.is_empty() && !overlay_sessions.is_empty() {
            let (entries, _) = corral_core::search_index::refresh_entries_incremental(
                &overlay_sessions,
                &cached_entries,
                &cache_db,
                Some(&cancel),
            );
            let snap = corral_core::search_index::SearchSnapshot {
                catalog: overlay_sessions.clone(),
                entries,
                updated_at: now,
            };
            snap.search_page(
                &overlay_sessions,
                q,
                Some(&runtime_filter),
                offset,
                top,
                max_lines,
                &titles_map,
            )
        } else {
            let mut by_key: HashMap<String, corral_core::snapshot::SnapshotSession> =
                HashMap::with_capacity(overlay_sessions.len());
            let candidates: Vec<corral_core::search::FulltextCandidate> = overlay_sessions
                .into_iter()
                .map(|s| {
                    let key = s.key();
                    let title = titles_map
                        .get(&key)
                        .filter(|t| !t.trim().is_empty())
                        .cloned()
                        .or_else(|| s.native_title.clone().filter(|t| !t.trim().is_empty()))
                        .unwrap_or_else(|| s.fallback_title.clone());
                    let cand = corral_core::search::FulltextCandidate {
                        key: key.clone(),
                        runtime: s.source.clone(),
                        id: s.id.clone(),
                        path: s.path.clone(),
                        title,
                        cwd: s.cwd_display.clone(),
                        mtime: s.effective_mtime(),
                        live: s.live,
                        first_user_msg: s.first_user_msg.clone(),
                        last_user_msg: s.last_user_msg.clone(),
                        last_agent_msg: s.last_agent_msg.clone(),
                    };
                    by_key.insert(key, s);
                    cand
                })
                .collect();
            let hits = corral_core::search::search_fulltext_candidates(
                &candidates,
                q,
                usize::MAX,
                max_lines,
                &cancel,
            );
            let total = hits.len();
            let mut pairs = Vec::with_capacity(hits.len().saturating_sub(offset).min(top));
            for h in hits.into_iter().skip(offset).take(top) {
                if let Some(sess) = by_key.remove(&h.key) {
                    pairs.push((sess, h));
                }
            }
            corral_core::search_index::FulltextSearchOutcome {
                total,
                matches: pairs,
            }
        }
    };

    if cancel.load(Ordering::Relaxed) {
        return err_response(req_id, "unavailable", "Search superseded");
    }

    let matches: Vec<Value> = outcome
        .matches
        .into_iter()
        .map(|(sess, h)| {
            let summary = session_wire_payload(
                &sess,
                &layout.pinned_sessions,
                &active_runs,
                &attention_map,
                &titles_map,
                now,
            );
            json!({
                "key": h.key,
                "title": h.title,
                "total_hits": h.total_hits,
                "session": summary,
                "lines": h.lines,
            })
        })
        .collect();

    let has_more = offset.saturating_add(matches.len()) < outcome.total;
    ok_response(
        req_id,
        json!({
            "total": outcome.total,
            "offset": offset,
            "has_more": has_more,
            "matches": matches,
        }),
    )
}

fn handle_locate_message(req_id: Value, params: &Value) -> Value {
    let Some(key) = params.get("key").and_then(Value::as_str) else {
        return err_response(req_id, "usage_error", "missing required param: key");
    };
    let needle = params
        .get("text")
        .or_else(|| params.get("snippet"))
        .or_else(|| params.get("q"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .trim_matches('…')
        .trim()
        .to_lowercase();
    let hint_index = params.get("msg_index").and_then(Value::as_u64);
    let hint_ts = params.get("ts").and_then(Value::as_f64);

    let cache = global_message_cache();
    let seq = if let Ok(info) = cache.resolve_session_info(key) {
        if let Ok((msgs, _)) = cache.get_or_load(&info, false) {
            // 1. Exact needle substring match (preferring closest to hint_ts / hint_index)
            let by_text = if !needle.is_empty() {
                msgs.iter()
                    .filter(|m| {
                        m.get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|t| t.to_lowercase().contains(&needle))
                    })
                    .min_by_key(|m| {
                        let seq = m.get("seq").and_then(Value::as_u64).unwrap_or(0);
                        if let Some(hi) = hint_index {
                            seq.abs_diff(hi)
                        } else if let (Some(ht), Some(mt)) =
                            (hint_ts, m.get("ts").and_then(Value::as_f64))
                        {
                            (mt - ht).abs() as u64
                        } else {
                            seq
                        }
                    })
                    .and_then(|m| m.get("seq").and_then(Value::as_u64))
            } else {
                None
            };

            // 2. Fallback to msg_index when snippet was truncated across formatting boundaries
            by_text.or_else(|| {
                let hi = hint_index?;
                msgs.iter()
                    .find(|m| m.get("seq").and_then(Value::as_u64) == Some(hi))
                    .and_then(|m| m.get("seq").and_then(Value::as_u64))
            })
        } else {
            None
        }
    } else {
        None
    };

    ok_response(req_id, json!({ "seq": seq }))
}
