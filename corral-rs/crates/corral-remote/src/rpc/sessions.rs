//! Session listing, watching, message pagination (LRU-cached), tool details,
//! prompts, composer completions (`session.skills`, `session.files`, `session.models`),
//! and read-marker RPC handlers.

use serde_json::{json, Value};

use crate::message_cache::global_message_cache;
use crate::protocol::{err_response, ok_response};
use crate::rpc::{
    find_hosted_pane_for_key, now_unix_f64, resolve_session_generation, runtime_display_name,
};
use crate::rpc_helpers::load_cached_titles;
use crate::worker::RpcContext;

pub use crate::rpc::session_list::build_sessions_list_payload;
use crate::rpc::session_list::session_wire_payload;

pub fn build_messages_page(key: &str, params: &Value) -> Result<Value, (&'static str, String)> {
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, 200))
        .unwrap_or(80);
    let before_seq = params
        .get("before_seq")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let after_seq = params
        .get("after_seq")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let client_generation = params.get("generation").and_then(Value::as_u64);
    let text_only = params
        .get("text_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if corral_core::coco_frontoffice::is_coco_main_key(key) {
        if !corral_core::coco_frontoffice::coco_enabled() {
            return Err((
                "feature_disabled",
                "Coco is disabled in Settings.".to_string(),
            ));
        }
        return build_coco_main_messages_page(limit, before_seq, after_seq, client_generation);
    }

    let canonical = crate::rpc::resolve_canonical_session_key(key);
    let cache = global_message_cache();
    let info = cache.resolve_session_info(&canonical)?;
    let (all_msgs_arc, _revision) = cache
        .get_or_load(&info, false)
        .map_err(|e| ("unavailable", e))?;
    let all_msgs: &[Value] = all_msgs_arc.as_slice();
    let total = all_msgs.len();
    let full_newest_seq = all_msgs
        .last()
        .and_then(|m| m.get("seq"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let generation = resolve_session_generation(&canonical, all_msgs);

    let filtered_text_msgs = if text_only {
        Some(project_text_only_messages(all_msgs))
    } else {
        None
    };
    let source_msgs: &[Value] = filtered_text_msgs.as_deref().unwrap_or(all_msgs);

    // Strict replay contract (matching legacy sessions.py::_try_replay):
    // Only replay when client_generation matches AND after_seq is contiguous within
    // the current sequence space; otherwise fall back to `tail`.
    let can_replay = if text_only {
        false
    } else {
        match (after_seq, client_generation) {
            (Some(after), Some(cgen))
                if cgen == generation && (after as u64) <= full_newest_seq =>
            {
                let newer_count = all_msgs
                    .iter()
                    .filter(|m| m.get("seq").and_then(Value::as_u64).unwrap_or(0) > after as u64)
                    .count();
                let first_ok = all_msgs
                    .iter()
                    .find(|m| m.get("seq").and_then(Value::as_u64).unwrap_or(0) > after as u64)
                    .and_then(|m| m.get("seq").and_then(Value::as_u64))
                    .map(|s| s == (after as u64) + 1)
                    .unwrap_or(true);
                first_ok && newer_count <= limit
            }
            _ => false,
        }
    };

    let (page, has_more, resume_mode, oldest_seq, newest_seq) = if can_replay {
        let after = after_seq.unwrap() as u64;
        let newer: Vec<Value> = all_msgs
            .iter()
            .filter(|m| m.get("seq").and_then(Value::as_u64).unwrap_or(0) > after)
            .cloned()
            .collect();
        let oldest = newer
            .first()
            .and_then(|m| m.get("seq"))
            .and_then(Value::as_u64)
            .unwrap_or(after);
        let newest = newer
            .last()
            .and_then(|m| m.get("seq"))
            .and_then(Value::as_u64)
            .unwrap_or(after);
        (newer, false, "replay", oldest, newest)
    } else if let Some(before) = before_seq {
        let filtered: Vec<Value> = source_msgs
            .iter()
            .filter(|m| m.get("seq").and_then(Value::as_u64).unwrap_or(0) < before as u64)
            .cloned()
            .collect();
        let has_more = filtered.len() > limit;
        let page = if filtered.len() > limit {
            filtered[filtered.len() - limit..].to_vec()
        } else {
            filtered
        };
        let oldest = page
            .first()
            .and_then(|m| m.get("seq"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let newest = page
            .last()
            .and_then(|m| m.get("seq"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        (page, has_more, "tail", oldest, newest)
    } else {
        let has_more = source_msgs.len() > limit;
        let page = if source_msgs.len() > limit {
            source_msgs[source_msgs.len() - limit..].to_vec()
        } else {
            source_msgs.to_vec()
        };
        let oldest = page
            .first()
            .and_then(|m| m.get("seq"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let newest = page
            .last()
            .and_then(|m| m.get("seq"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        (page, has_more, "tail", oldest, newest)
    };

    let pane = find_hosted_pane_for_key(&canonical);
    let att_db = corral_core::paths::attention_db_path();
    let views_map = corral_core::attention::load_views_map(&att_db);
    let mut snap_sess = corral_core::snapshot::SidebarSnapshot::read_cached_from(
        &corral_core::paths::sidebar_snapshot_path(),
    )
    .ok()
    .and_then(|snap| {
        snap.sessions
            .get(&info.source)
            .and_then(|list| list.iter().find(|s| s.id == info.id).cloned())
    })
    .unwrap_or_else(|| {
        let mut live_infos = vec![info.clone()];
        seshkit_core::liveness::apply(&mut live_infos, &corral_core::paths::home_dir());
        let live_info = live_infos.into_iter().next().unwrap_or(info);
        let viewed = views_map.get(&live_info.key()).copied();
        corral_core::snapshot::SnapshotSession::from_seshkit(live_info, pane.clone(), viewed)
    });
    reconcile_session_messages_liveness(&mut snap_sess, pane);
    if snap_sess.viewed_at.is_none() {
        snap_sess.viewed_at = views_map.get(&snap_sess.key()).copied();
    }
    let acp_mgr = crate::acp_chat::global_acp_chat_manager();
    let acp_active = acp_mgr.has_active_turn(&canonical);
    let live = snap_sess.live || snap_sess.keepalive_name.is_some() || acp_active;
    let attention_map = corral_core::attention::load_attention_map(&att_db);
    let active_runs = corral_core::control::load_active_runs();
    let now = corral_core::attention::now_unix_f64();
    let skey = snap_sess.key();
    let short_key = format!("{}:{}", snap_sess.source, snap_sess.short_id);
    let resolved = corral_core::attention::resolve_session_attention(
        &snap_sess,
        corral_core::attention::lookup_attention_row(&attention_map, &snap_sess),
        active_runs
            .get(&skey)
            .or_else(|| active_runs.get(&short_key)),
        now,
    );
    let effective_attention = if acp_active {
        "working"
    } else {
        resolved.attention
    };
    let effective_marker = if acp_active {
        "working"
    } else {
        resolved.marker
    };

    let (cur_model, cur_effort, model_catalog) = crate::model_switch::resolve_session_model_state(
        &snap_sess.source,
        &snap_sess.id,
        &snap_sess.path,
        false,
    );
    Ok(json!({
        "version": 1,
        "kind": "snapshot",
        "resume": resume_mode,
        "generation": generation,
        "oldest_seq": oldest_seq,
        "newest_seq": newest_seq,
        "has_more": has_more,
        "total": total,
        "live": live,
        "attention": effective_attention,
        "marker": effective_marker,
        "model": cur_model,
        "reasoning_level": cur_effort,
        "model_catalog": model_catalog,
        "messages": page,
    }))
}

fn build_coco_main_messages_page(
    limit: usize,
    before_seq: Option<usize>,
    after_seq: Option<usize>,
    client_generation: Option<u64>,
) -> Result<Value, (&'static str, String)> {
    let coco_dir = corral_core::paths::coco_workspace_dir();
    let tid = corral_core::coco_timeline::DEFAULT_THREAD_ID;
    let is_working =
        corral_core::coco_frontoffice::CocoTurnRegistry::global().is_working_in_dir(&coco_dir, tid);
    let (items, _latest_seq, gen_i64) =
        corral_core::coco_frontoffice::project_coco_conversation(&coco_dir, tid, 500)
            .map_err(|e| ("unavailable", e.to_string()))?;
    let generation = gen_i64.max(1) as u64;
    let total = items.len();
    let all_msgs: Vec<Value> = items
        .into_iter()
        .map(|ev| {
            json!({
                "seq": ev.seq.max(0) as u64,
                "id": ev.event_id,
                "role": ev.role,
                "text": ev.text,
                "ts": ev.ts_secs,
                "kind": ev.kind,
                "source_job_id": ev.source_job_id,
            })
        })
        .collect();
    let full_newest_seq = all_msgs
        .last()
        .and_then(|m| m.get("seq"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let (page, has_more, resume_mode, oldest_seq, newest_seq) =
        if let (Some(after), Some(cgen)) = (after_seq, client_generation) {
            if cgen == generation && (after as u64) <= full_newest_seq {
                let newer: Vec<Value> = all_msgs
                    .iter()
                    .filter(|m| m.get("seq").and_then(Value::as_u64).unwrap_or(0) > after as u64)
                    .cloned()
                    .collect();
                if newer.len() <= limit {
                    let oldest = newer
                        .first()
                        .and_then(|m| m.get("seq"))
                        .and_then(Value::as_u64)
                        .unwrap_or(after as u64);
                    let newest = newer
                        .last()
                        .and_then(|m| m.get("seq"))
                        .and_then(Value::as_u64)
                        .unwrap_or(after as u64);
                    (newer, false, "replay", oldest, newest)
                } else {
                    let slice = all_msgs[all_msgs.len() - limit..].to_vec();
                    let oldest = slice
                        .first()
                        .and_then(|m| m.get("seq"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let newest = slice
                        .last()
                        .and_then(|m| m.get("seq"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    (slice, all_msgs.len() > limit, "tail", oldest, newest)
                }
            } else {
                let start = all_msgs.len().saturating_sub(limit);
                let slice = all_msgs[start..].to_vec();
                let oldest = slice
                    .first()
                    .and_then(|m| m.get("seq"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let newest = slice
                    .last()
                    .and_then(|m| m.get("seq"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                (slice, start > 0, "tail", oldest, newest)
            }
        } else if let Some(before) = before_seq {
            let filtered: Vec<Value> = all_msgs
                .iter()
                .filter(|m| m.get("seq").and_then(Value::as_u64).unwrap_or(0) < before as u64)
                .cloned()
                .collect();
            let has_more = filtered.len() > limit;
            let start = filtered.len().saturating_sub(limit);
            let slice = filtered[start..].to_vec();
            let oldest = slice
                .first()
                .and_then(|m| m.get("seq"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let newest = slice
                .last()
                .and_then(|m| m.get("seq"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (slice, has_more, "page", oldest, newest)
        } else {
            let start = all_msgs.len().saturating_sub(limit);
            let slice = all_msgs[start..].to_vec();
            let oldest = slice
                .first()
                .and_then(|m| m.get("seq"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let newest = slice
                .last()
                .and_then(|m| m.get("seq"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (slice, start > 0, "tail", oldest, newest)
        };
    let cleared_streams = crate::live_stream::global_live_stream_broker()
        .reconcile_official(corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY, &page);
    for sid in cleared_streams {
        crate::push::broadcast_global_stream_event(
            corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY,
            json!({ "op": "clear", "stream_id": sid }),
        );
    }
    let snap = corral_core::coco_frontoffice::coco_summary_snapshot(&coco_dir, is_working);
    let attention = if is_working {
        "working"
    } else if snap.unread {
        "unread"
    } else {
        "none"
    };
    let marker = if is_working {
        "working"
    } else if snap.unread {
        "unread"
    } else {
        ""
    };
    Ok(json!({
        "version": 1,
        "kind": "snapshot",
        "resume": resume_mode,
        "generation": generation,
        "oldest_seq": oldest_seq,
        "newest_seq": newest_seq,
        "has_more": has_more,
        "total": total,
        "live": true,
        "working": is_working,
        "attention": attention,
        "marker": marker,
        "model": "",
        "reasoning_level": "",
        "model_catalog": [],
        "messages": page,
    }))
}

fn reconcile_session_messages_liveness(
    snap_sess: &mut corral_core::snapshot::SnapshotSession,
    pane: Option<String>,
) {
    if let Some(p) = pane {
        snap_sess.keepalive_name = Some(p);
        snap_sess.live = true;
    } else if snap_sess.keepalive_name.is_some() {
        // Hosted tmux pane died since the snapshot was written: clear stale live/pid/keepalive
        // so clients never misread an exited hosted pane as running in another terminal.
        snap_sess.keepalive_name = None;
        snap_sess.live = false;
        snap_sess.pid = None;
    }
}

pub fn handles_sessions_method(method: &str) -> bool {
    matches!(
        method,
        "sessions.list"
            | "sessions.live"
            | "sessions.watch"
            | "sessions.unwatch"
            | "session.unwatch"
            | "session.get"
            | "session.messages"
            | "session.watch"
            | "session.toolDetail"
            | "session.markRead"
            | "session.userPrompts"
            | "session.prompts"
            | "session.skills"
            | "session.files"
            | "session.models"
            | "session.setModel"
    )
}

fn build_empty_live_watch_snapshot(
    canonical: &str,
    effective_live: bool,
    effective_attention: &str,
    effective_marker: &str,
) -> Value {
    let (rt, sid) = canonical.split_once(':').unwrap_or(("agent", canonical));
    let (cur_model, cur_effort, model_catalog) =
        crate::model_switch::resolve_session_model_state(rt, sid, "", false);
    json!({
        "version": 1,
        "kind": "snapshot",
        "resume": "tail",
        "generation": 1,
        "oldest_seq": 0,
        "newest_seq": 0,
        "has_more": false,
        "total": 0,
        "live": effective_live,
        "attention": effective_attention,
        "marker": effective_marker,
        "model": cur_model,
        "reasoning_level": cur_effort,
        "model_catalog": model_catalog,
        "messages": [],
    })
}

pub fn handle_sessions_rpc_with_delivery(
    req_id: Value,
    method: &str,
    params: &Value,
    ctx: Option<&RpcContext>,
    wants_deflate: bool,
) -> Option<Value> {
    if method == "session.watch" {
        if let Some(c) = ctx {
            if c.hub.is_chat_streaming(&c.channel_id) {
                let Some(key) = params.get("key").and_then(Value::as_str) else {
                    return Some(err_response(
                        req_id,
                        "usage_error",
                        "missing required param: key",
                    ));
                };
                let ctrl_ch = c.hub.control_channel_for(&c.channel_id);
                let channel = format!("session:{key}");
                let canonical = crate::rpc::resolve_canonical_session_key(key);
                let deflate_on_ctrl = ctrl_ch == c.channel_id && wants_deflate;
                return c.hub.with_channel_baseline(ctrl_ch, &channel, |baseline| {
                    let attach_active_streams = |page: &mut Value| {
                        let streams = crate::live_stream::global_live_stream_broker()
                            .active_streams(&canonical);
                        if !streams.is_empty() {
                            if let Some(obj) = page.as_object_mut() {
                                obj.insert("active_streams".to_string(), json!(streams));
                            }
                        }
                    };
                    match build_messages_page(key, params) {
                        Ok(mut page) => {
                            attach_active_streams(&mut page);
                            let newest =
                                page.get("newest_seq").and_then(Value::as_u64).unwrap_or(0);
                            let gen = page.get("generation").and_then(Value::as_u64).unwrap_or(0);
                            let live = page.get("live").and_then(Value::as_bool).unwrap_or(false);
                            let attention = page
                                .get("attention")
                                .and_then(Value::as_str)
                                .unwrap_or("none")
                                .to_string();
                            let marker = page
                                .get("marker")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let tail_hash = crate::push::hash_last_message(&page);
                            c.hub.watch_session(
                                &ctrl_ch,
                                key.to_string(),
                                newest,
                                gen,
                                tail_hash,
                                live,
                                attention,
                                marker,
                            );
                            let resp = ok_response(req_id, page.clone());
                            if baseline.deliver_response_and_flush(
                                resp.clone(),
                                &page,
                                deflate_on_ctrl,
                            ) {
                                None
                            } else {
                                Some(resp)
                            }
                        }
                        Err((code, msg)) => {
                            let warm_acp = crate::acp_chat::global_acp_chat_manager()
                                .warm_session_meta(&canonical);
                            let is_hosted_tmux = find_hosted_pane_for_key(key).is_some()
                                || find_hosted_pane_for_key(&canonical).is_some();
                            if code == "not_found" && (is_hosted_tmux || warm_acp.is_some()) {
                                let acp_active = warm_acp.as_ref().is_some_and(|m| m.active);
                                let effective_live = is_hosted_tmux || acp_active;
                                let effective_attention =
                                    if acp_active { "working" } else { "none" };
                                let effective_marker = if acp_active { "working" } else { "" };
                                c.hub.watch_session(
                                    &ctrl_ch,
                                    key.to_string(),
                                    0,
                                    0,
                                    0,
                                    effective_live,
                                    effective_attention.to_string(),
                                    effective_marker.to_string(),
                                );
                                let mut page = build_empty_live_watch_snapshot(
                                    &canonical,
                                    effective_live,
                                    effective_attention,
                                    effective_marker,
                                );
                                attach_active_streams(&mut page);
                                let resp = ok_response(req_id, page.clone());
                                if baseline.deliver_response_and_flush(
                                    resp.clone(),
                                    &page,
                                    deflate_on_ctrl,
                                ) {
                                    return None;
                                }
                                return Some(resp);
                            }
                            Some(err_response(req_id, code, &msg))
                        }
                    }
                });
            }
        }
    }
    Some(handle_sessions_rpc(req_id, method, params, ctx))
}

pub fn handle_sessions_rpc(
    req_id: Value,
    method: &str,
    params: &Value,
    ctx: Option<&RpcContext>,
) -> Value {
    match method {
        "sessions.list" => ok_response(req_id, build_sessions_list_payload(params)),
        "sessions.live" => {
            let mut p = params.clone();
            if let Some(obj) = p.as_object_mut() {
                obj.insert("live_only".to_string(), json!(true));
            }
            ok_response(req_id, build_sessions_list_payload(&p))
        }
        "sessions.watch" => {
            let payload = build_sessions_list_payload(params);
            if let Some(c) = ctx {
                let ver = payload
                    .get("version")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                c.hub.watch_sessions(&c.channel_id, ver);
            }
            ok_response(req_id, payload)
        }
        "sessions.unwatch" => {
            if let Some(c) = ctx {
                c.hub.unwatch_sessions(&c.channel_id);
            }
            ok_response(req_id, json!({ "ok": true }))
        }
        "session.unwatch" => {
            if let (Some(c), Some(key)) = (ctx, params.get("key").and_then(Value::as_str)) {
                c.hub.unwatch_session(&c.channel_id, key);
            }
            ok_response(req_id, json!({ "ok": true }))
        }
        "session.get" => {
            let Some(raw_key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            if corral_core::coco_frontoffice::is_coco_main_key(raw_key) {
                if !corral_core::coco_frontoffice::coco_enabled() {
                    return err_response(
                        req_id,
                        "feature_disabled",
                        "Coco is disabled in Settings.",
                    );
                }
                if !corral_core::coco_frontoffice::frontoffice_available() {
                    return err_response(
                        req_id,
                        "not_found",
                        "coco front-office is not configured",
                    );
                }
                return ok_response(req_id, crate::rpc::session_list::coco_main_wire_payload());
            }
            let key = crate::rpc::resolve_canonical_session_key(raw_key);
            let resolved = corral_core::search_index::global_search_service()
                .find_session_info(&key)
                .ok_or(())
                .or_else(|_| {
                    let opts = seshkit_core::parsers::ScanOptions {
                        limit: 500,
                        include_missing_cwd: true,
                        home: corral_core::paths::home_dir(),
                    };
                    seshkit_core::commands::resolve_ref(&key, &opts).or_else(|e| {
                        if corral_core::corral_id::looks_like_corral_id(&key) {
                            let runtime_hint = key
                                .split_once(':')
                                .map(|(rt, _)| rt.trim().to_ascii_lowercase());
                            for parser in seshkit_core::parsers::registered_parsers() {
                                if runtime_hint
                                    .as_deref()
                                    .is_some_and(|h| !h.is_empty() && h != parser.id())
                                {
                                    continue;
                                }
                                if let Ok(items) = parser.scan_projected(&opts, false) {
                                    if let Some(hit) = items.into_iter().find(|s| {
                                        corral_core::corral_id::matches_corral_id(
                                            &s.source, &s.id, &key,
                                        )
                                    }) {
                                        return Ok(hit);
                                    }
                                }
                            }
                        }
                        Err(e.message)
                    })
                });
            match resolved {
                Ok(raw_info) => {
                    let mut live_infos = vec![raw_info];
                    seshkit_core::liveness::apply(&mut live_infos, &corral_core::paths::home_dir());
                    let info = live_infos.into_iter().next().unwrap();
                    let layout = corral_core::layout::LayoutStore::default_store().read_snapshot();
                    let active_runs = corral_core::control::load_active_runs();
                    let att_db = corral_core::paths::attention_db_path();
                    let attention_map = corral_core::attention::load_attention_map(&att_db);
                    let views_map = corral_core::attention::load_views_map(&att_db);
                    let titles_map = load_cached_titles();
                    let now = corral_core::attention::now_unix_f64();
                    let pane = find_hosted_pane_for_key(&key);
                    let viewed_at = views_map.get(&info.key()).copied();
                    let snap_sess = corral_core::snapshot::SnapshotSession::from_seshkit(
                        info.clone(),
                        pane,
                        viewed_at,
                    );
                    let mut payload = session_wire_payload(
                        &snap_sess,
                        &layout.pinned_sessions,
                        &active_runs,
                        &attention_map,
                        &titles_map,
                        now,
                    );
                    payload["runtime_name"] = json!(runtime_display_name(&info.source));
                    payload["resumable"] = json!(corral_core::control::build_resume_argv(
                        &info.source,
                        &info.id,
                        &info.path,
                        &info.cwd
                    )
                    .is_some());
                    payload["history_path"] = json!(info.path);
                    let (cur_model, cur_effort, catalog) =
                        crate::model_switch::resolve_session_model_state(
                            &info.source,
                            &info.id,
                            &info.path,
                            false,
                        );
                    if let Some(ref m) = cur_model {
                        payload["model"] = json!(m);
                    }
                    if let Some(ref e) = cur_effort {
                        payload["reasoning_level"] = json!(e);
                    }
                    if catalog["can_switch_model"].as_bool() == Some(true)
                        || catalog["can_switch_effort"].as_bool() == Some(true)
                    {
                        payload["model_catalog"] = catalog;
                    }
                    ok_response(req_id, payload)
                }
                Err(e) => {
                    if let Some(pane) = find_hosted_pane_for_key(&key) {
                        let (rt, sid) = key.split_once(':').unwrap_or(("agent", key.as_str()));
                        let short: String = sid.chars().take(8).collect();
                        let hosted = crate::rpc::cached_hosted_tmux_sessions(false);
                        let matched_host = hosted.iter().find(|h| h.tmux_name == pane);
                        let cwd = matched_host
                            .map(|h| h.cwd.clone())
                            .filter(|c| !c.is_empty())
                            .unwrap_or_else(|| {
                                corral_core::paths::home_dir().display().to_string()
                            });
                        let cwd_display = crate::rpc::cwd_display_for(&cwd);
                        let now = now_unix_f64();
                        let mtime = matched_host
                            .map(|h| {
                                if h.created_ts > 0.0 {
                                    h.created_ts
                                } else if h.activity_ts > 0.0 {
                                    h.activity_ts
                                } else {
                                    now
                                }
                            })
                            .unwrap_or(now);
                        let needs_attention =
                            now - mtime <= corral_core::attention::ATTENTION_RECENT_SECONDS;
                        let (cur_model, cur_effort, catalog) =
                            crate::model_switch::resolve_session_model_state(rt, sid, "", false);
                        let mut payload = json!({
                            "key": key,
                            "runtime": rt,
                            "runtime_name": runtime_display_name(rt),
                            "id": sid,
                            "short_id": short,
                            "corral_id": "",
                            "title": format!("{} · 新会话", runtime_display_name(rt)),
                            "cwd": cwd,
                            "cwd_display": cwd_display,
                            "mtime": mtime,
                            "time": "just now",
                            "size_kb": 0.0,
                            "status": "⏳待回复",
                            "status_tag": "⏳待回复",
                            "live": true,
                            "hosted": true,
                            "keepalive_name": pane,
                            "attention": "none",
                            "marker": "",
                            "needs_attention": needs_attention,
                            "last_user": "",
                            "last_agent": "",
                            "rich": true,
                            "pinned": false,
                            "resumable": false,
                            "history_path": "",
                        });
                        if let Some(ref m) = cur_model {
                            payload["model"] = json!(m);
                        }
                        if let Some(ref e) = cur_effort {
                            payload["reasoning_level"] = json!(e);
                        }
                        if catalog["can_switch_model"].as_bool() == Some(true)
                            || catalog["can_switch_effort"].as_bool() == Some(true)
                        {
                            payload["model_catalog"] = catalog;
                        }
                        return ok_response(req_id, payload);
                    }
                    let canonical = crate::rpc::resolve_canonical_session_key(&key);
                    if let Some(meta) =
                        crate::acp_chat::global_acp_chat_manager().warm_session_meta(&canonical)
                    {
                        let short: String = meta.native_id.chars().take(8).collect();
                        let cwd_display = crate::rpc::cwd_display_for(&meta.cwd);
                        let (cur_model, cur_effort, catalog) =
                            crate::model_switch::resolve_session_model_state(
                                &meta.runtime,
                                &meta.native_id,
                                "",
                                false,
                            );
                        let mut payload = json!({
                            "key": meta.canonical_key,
                            "runtime": meta.runtime,
                            "runtime_name": runtime_display_name(&meta.runtime),
                            "id": meta.native_id,
                            "short_id": short,
                            "corral_id": format!("{}:{}", meta.runtime, short),
                            "title": format!("{} · 新会话", runtime_display_name(&meta.runtime)),
                            "cwd": meta.cwd,
                            "cwd_display": cwd_display,
                            "mtime": meta.created_at,
                            "time": "just now",
                            "size_kb": 0.0,
                            "status": if meta.active { "🔄思考中" } else { "⏳待回复" },
                            "status_tag": if meta.active { "🔄思考中" } else { "⏳待回复" },
                            "live": meta.active,
                            "hosted": meta.active,
                            "backend": "acp",
                            "attention": if meta.active { "working" } else { "none" },
                            "marker": if meta.active { "working" } else { "" },
                            "needs_attention": meta.active,
                            "last_user": "",
                            "last_agent": "",
                            "completion_id": "",
                            "rich": true,
                            "pinned": false,
                            "resumable": true,
                            "history_path": "",
                        });
                        if let Some(ref m) = cur_model {
                            payload["model"] = json!(m);
                        }
                        if let Some(ref e) = cur_effort {
                            payload["reasoning_level"] = json!(e);
                        }
                        if catalog["can_switch_model"].as_bool() == Some(true)
                            || catalog["can_switch_effort"].as_bool() == Some(true)
                        {
                            payload["model_catalog"] = catalog;
                        }
                        return ok_response(req_id, payload);
                    }
                    err_response(req_id, "not_found", &e)
                }
            }
        }
        "session.messages" | "session.watch" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            match build_messages_page(key, params) {
                Ok(page) => {
                    if method == "session.watch" {
                        if let Some(c) = ctx {
                            let newest =
                                page.get("newest_seq").and_then(Value::as_u64).unwrap_or(0);
                            let gen = page.get("generation").and_then(Value::as_u64).unwrap_or(0);
                            let live = page.get("live").and_then(Value::as_bool).unwrap_or(false);
                            let attention = page
                                .get("attention")
                                .and_then(Value::as_str)
                                .unwrap_or("none")
                                .to_string();
                            let marker = page
                                .get("marker")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let tail_hash = crate::push::hash_last_message(&page);
                            c.hub.watch_session(
                                &c.channel_id,
                                key.to_string(),
                                newest,
                                gen,
                                tail_hash,
                                live,
                                attention,
                                marker,
                            );
                        }
                    }
                    ok_response(req_id, page)
                }
                Err((code, msg)) => {
                    let canonical = crate::rpc::resolve_canonical_session_key(key);
                    let warm_acp =
                        crate::acp_chat::global_acp_chat_manager().warm_session_meta(&canonical);
                    let is_hosted_tmux = find_hosted_pane_for_key(key).is_some()
                        || find_hosted_pane_for_key(&canonical).is_some();
                    if code == "not_found" && (is_hosted_tmux || warm_acp.is_some()) {
                        let acp_active = warm_acp.as_ref().is_some_and(|m| m.active);
                        let effective_live = is_hosted_tmux || acp_active;
                        let effective_attention = if acp_active { "working" } else { "none" };
                        let effective_marker = if acp_active { "working" } else { "" };
                        if method == "session.watch" {
                            if let Some(c) = ctx {
                                c.hub.watch_session(
                                    &c.channel_id,
                                    key.to_string(),
                                    0,
                                    0,
                                    0,
                                    effective_live,
                                    effective_attention.to_string(),
                                    effective_marker.to_string(),
                                );
                            }
                        }
                        return ok_response(
                            req_id,
                            build_empty_live_watch_snapshot(
                                &canonical,
                                effective_live,
                                effective_attention,
                                effective_marker,
                            ),
                        );
                    }
                    err_response(req_id, code, &msg)
                }
            }
        }
        "session.toolDetail" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let target_seq = params.get("seq").and_then(Value::as_u64).unwrap_or(0);
            let tool_id = params
                .get("tool_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| (n as usize).clamp(1, 100))
                .unwrap_or(50);
            let cache = global_message_cache();
            let Ok(info) = cache.resolve_session_info(key) else {
                return err_response(req_id, "not_found", "session not found");
            };
            let Ok((msgs, _)) = cache.get_or_load(&info, true) else {
                return err_response(req_id, "unavailable", "failed loading transcript");
            };
            let mut tools: Vec<Value> = msgs
                .iter()
                .find(|m| m.get("seq").and_then(Value::as_u64) == Some(target_seq))
                .and_then(|m| m.get("tools").and_then(Value::as_array).cloned())
                .unwrap_or_default();
            if let Some(tid) = tool_id {
                tools.retain(|t| t.get("id").and_then(Value::as_str) == Some(tid));
            }
            let total = tools.len();
            let mut slice: Vec<Value> = tools.into_iter().skip(offset).take(limit).collect();
            for tool in &mut slice {
                if let Some(obj) = tool.as_object_mut() {
                    obj.remove("questions_meta");
                }
            }
            let has_more = offset + slice.len() < total;
            ok_response(
                req_id,
                json!({
                    "seq": target_seq,
                    "tools": slice,
                    "offset": offset,
                    "has_more": has_more,
                    "total": total,
                }),
            )
        }
        "session.markRead" => {
            let Some(raw_key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            if corral_core::coco_frontoffice::is_coco_main_key(raw_key) {
                if !corral_core::coco_frontoffice::coco_enabled() {
                    return err_response(
                        req_id,
                        "feature_disabled",
                        "Coco is disabled in Settings.",
                    );
                }
                let coco_dir = corral_core::paths::coco_workspace_dir();
                let tid = corral_core::coco_timeline::DEFAULT_THREAD_ID;
                if let Ok(mut tl) =
                    corral_core::coco_timeline::CocoTimelineStore::open_in_dir(&coco_dir)
                {
                    if let Ok(Some(thread)) = tl.get_thread(tid) {
                        let _ = tl.mark_thread_read(tid, thread.latest_seq);
                    }
                }
                let is_working = corral_core::coco_frontoffice::CocoTurnRegistry::global()
                    .is_working_in_dir(&coco_dir, tid);
                let attention = if is_working { "working" } else { "none" };
                return ok_response(
                    req_id,
                    json!({
                        "ok": true,
                        "key": corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY,
                        "attention": attention,
                        "marker": if is_working { "working" } else { "" },
                    }),
                );
            }
            let key = crate::rpc::resolve_canonical_session_key(raw_key);
            let Some((rt, sid)) = key.split_once(':') else {
                return err_response(req_id, "usage_error", "key must be <runtime>:<id>");
            };
            let now = corral_core::attention::now_unix_f64();
            let att_db = corral_core::paths::attention_db_path();
            match corral_core::attention::mark_session_read(&att_db, rt, sid, now) {
                Ok(()) => {
                    // Also clear any provisional hosted identity row that `lookup_attention_row`
                    // might fall back to before daemon `migrate_session` catches up.
                    if raw_key != key {
                        if let Some((raw_rt, raw_sid)) = raw_key.split_once(':') {
                            if !raw_rt.is_empty() && !raw_sid.is_empty() {
                                let _ = corral_core::attention::mark_session_read(
                                    &att_db, raw_rt, raw_sid, now,
                                );
                            }
                        }
                    }
                    let snap_session = corral_core::snapshot::SidebarSnapshot::read_from(
                        &corral_core::paths::sidebar_snapshot_path(),
                    )
                    .ok()
                    .and_then(|snap| {
                        snap.sessions
                            .get(rt)
                            .and_then(|list| list.iter().find(|s| s.id == sid).cloned())
                    });
                    if let Some(ref s) = snap_session {
                        if let Some(ref kname) = s.keepalive_name {
                            if let Some((k_rt, k_ident)) =
                                corral_core::scanner::parse_hosted_session_name(kname)
                            {
                                if k_rt == rt && k_ident != sid {
                                    let _ = corral_core::attention::mark_session_read(
                                        &att_db, &k_rt, &k_ident, now,
                                    );
                                }
                            }
                        }
                    }
                    corral_core::attention::notify_daemon_wake();
                    // Resolve the actual post-read attention (preserving `working`/`waiting`
                    // if the session is still actively running or waiting for input).
                    let attention_map = corral_core::attention::load_attention_map(&att_db);
                    let active_runs = corral_core::control::load_active_runs();
                    let post_attention = snap_session
                        .map(|mut s| {
                            s.viewed_at = Some(now);
                            let short_key = format!("{}:{}", s.source, s.short_id);
                            corral_core::attention::resolve_session_attention(
                                &s,
                                corral_core::attention::lookup_attention_row(&attention_map, &s),
                                active_runs
                                    .get(&key)
                                    .or_else(|| active_runs.get(&short_key)),
                                now,
                            )
                            .attention
                        })
                        .unwrap_or_else(|| {
                            match attention_map.get(&key).map(|r| r.phase.as_str()) {
                                Some("working") => "working",
                                Some("waiting") => "waiting",
                                _ => "none",
                            }
                        });
                    if let Some(c) = ctx {
                        let payload = build_sessions_list_payload(&json!({}));
                        if let Some(ver) = payload
                            .get("version")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                        {
                            c.hub.broadcast_sessions_if_changed(&ver, payload);
                        }
                    }
                    ok_response(
                        req_id,
                        json!({ "marked": true, "attention": post_attention }),
                    )
                }
                Err(e) => err_response(req_id, "unavailable", &e.to_string()),
            }
        }
        "session.userPrompts" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let canonical = crate::rpc::resolve_canonical_session_key(key);
            let cache = global_message_cache();
            let Ok(info) = cache.resolve_session_info(&canonical) else {
                return ok_response(
                    req_id,
                    json!({ "prompts": [], "total": 0, "generation": 1 }),
                );
            };
            let msgs = cache
                .get_or_load(&info, false)
                .map(|(m, _)| m)
                .unwrap_or_default();
            let generation = resolve_session_generation(&canonical, &msgs);
            let (prompts, total) = build_user_prompts_rows(&msgs);
            ok_response(
                req_id,
                json!({ "prompts": prompts, "total": total, "generation": generation }),
            )
        }
        "session.prompts" => {
            let Some(raw_key) = params.get("key").and_then(Value::as_str) else {
                return ok_response(req_id, json!({ "prompts": [] }));
            };
            let canonical = crate::rpc::resolve_canonical_session_key(raw_key);
            let cache = global_message_cache();
            let mut prompts = Vec::new();
            if let Ok(info) = cache.resolve_session_info(&canonical) {
                if let Ok((msgs, _)) = cache.get_or_load(&info, true) {
                    let pane = find_hosted_pane_for_key(&canonical)
                        .or_else(|| find_hosted_pane_for_key(raw_key));
                    let q_session = crate::questions::QuestionSession {
                        key: info.key(),
                        runtime: info.source.clone(),
                        id: info.id.clone(),
                        cwd: info.cwd.clone(),
                        path: info.path.clone(),
                        live: info.live || pane.is_some(),
                        pane,
                    };
                    prompts = crate::questions::pending_prompts(&q_session, &msgs);
                }
            }
            ok_response(req_id, json!({ "prompts": prompts }))
        }
        "session.skills" => {
            let q = params.get("q").and_then(Value::as_str).unwrap_or("");
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(100);
            let runtime = params
                .get("runtime")
                .and_then(Value::as_str)
                .or_else(|| {
                    params
                        .get("key")
                        .and_then(Value::as_str)
                        .and_then(|k| k.split_once(':').map(|(r, _)| r))
                })
                .unwrap_or("");
            let cwd = params
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    let key = params.get("key").and_then(Value::as_str)?;
                    let canonical = crate::rpc::resolve_canonical_session_key(key);
                    if let Some(meta) =
                        crate::acp_chat::global_acp_chat_manager().warm_session_meta(&canonical)
                    {
                        if !meta.cwd.trim().is_empty() {
                            return Some(meta.cwd);
                        }
                    }
                    if let Ok(info) = global_message_cache().resolve_session_info(key) {
                        if !info.cwd.trim().is_empty() {
                            return Some(info.cwd);
                        }
                    }
                    let opts = seshkit_core::parsers::ScanOptions {
                        limit: 200,
                        include_missing_cwd: true,
                        home: corral_core::paths::home_dir(),
                    };
                    seshkit_core::commands::resolve_ref(key, &opts)
                        .ok()
                        .map(|i| i.cwd)
                })
                .unwrap_or_else(|| corral_core::paths::home_dir().display().to_string());
            ok_response(
                req_id,
                json!({
                    "skills": crate::composer_completions::list_session_skills(runtime, &cwd, q, limit)
                }),
            )
        }
        "session.files" => {
            let q = params.get("q").and_then(Value::as_str).unwrap_or("");
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(100);
            let cwd = params
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    let key = params.get("key").and_then(Value::as_str)?;
                    let canonical = crate::rpc::resolve_canonical_session_key(key);
                    if let Some(meta) =
                        crate::acp_chat::global_acp_chat_manager().warm_session_meta(&canonical)
                    {
                        if !meta.cwd.trim().is_empty() {
                            return Some(meta.cwd);
                        }
                    }
                    if let Ok(info) = global_message_cache().resolve_session_info(key) {
                        if !info.cwd.trim().is_empty() {
                            return Some(info.cwd);
                        }
                    }
                    let opts = seshkit_core::parsers::ScanOptions {
                        limit: 200,
                        include_missing_cwd: true,
                        home: corral_core::paths::home_dir(),
                    };
                    seshkit_core::commands::resolve_ref(key, &opts)
                        .ok()
                        .map(|i| i.cwd)
                })
                .unwrap_or_default();
            ok_response(
                req_id,
                json!({ "files": crate::composer_completions::list_workspace_files(&cwd, q, limit) }),
            )
        }
        "session.models" => {
            let key = params.get("key").and_then(Value::as_str).unwrap_or("");
            let rt = key
                .split_once(':')
                .map(|(r, _)| r)
                .or_else(|| params.get("runtime").and_then(Value::as_str))
                .unwrap_or("");
            let (cur_model, cur_effort) = if !key.is_empty() {
                if let Ok(info) = global_message_cache().resolve_session_info(key) {
                    crate::model_switch::resolve_session_model(&info.source, &info.id, &info.path)
                } else if let Some((k_rt, k_sid)) = key.split_once(':') {
                    crate::model_switch::resolve_session_model(k_rt, k_sid, "")
                } else if !rt.is_empty() {
                    crate::model_switch::resolve_runtime_default_model(rt)
                } else {
                    (None, None)
                }
            } else if !rt.is_empty() {
                crate::model_switch::resolve_runtime_default_model(rt)
            } else {
                (None, None)
            };
            ok_response(
                req_id,
                crate::model_switch::discover_runtime_models(
                    rt,
                    cur_model.as_deref(),
                    cur_effort.as_deref(),
                    true,
                ),
            )
        }
        "session.setModel" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let model = params.get("model").and_then(Value::as_str);
            let effort = params
                .get("effort")
                .or_else(|| params.get("reasoning_level"))
                .and_then(Value::as_str);
            let theme = crate::rpc::remember_client_theme(ctx, params);
            match apply_session_model_switch(key, model, effort, theme.as_deref()) {
                Ok(payload) => ok_response(req_id, payload),
                Err((code, msg)) => err_response(req_id, code, &msg),
            }
        }
        other => err_response(req_id, "not_found", &format!("unknown method: {other}")),
    }
}

struct SwitchTarget {
    session: crate::model_switch::SwitchSession,
    cwd: String,
    is_persisted: bool,
}

/// Resolved attention (`working` / `waiting` / `none` / …) for a session key,
/// or `None` when the session cannot be resolved.
pub(crate) fn resolve_input_target(key: &str) -> Option<(String, String)> {
    resolve_switch_target(key)
        .ok()
        .flatten()
        .map(|target| (target.session.attention, target.session.id))
}

fn resolve_switch_target(key: &str) -> Result<Option<SwitchTarget>, (&'static str, String)> {
    if let Ok(info) = global_message_cache().resolve_session_info(key) {
        let pane = find_hosted_pane_for_key(key);
        let att_db = corral_core::paths::attention_db_path();
        let attention_map = corral_core::attention::load_attention_map(&att_db);
        let active_runs = corral_core::control::load_active_runs();
        let mut snap_sess =
            corral_core::snapshot::SnapshotSession::from_seshkit(info.clone(), pane.clone(), None);
        if pane.is_some() {
            snap_sess.live = true;
        }
        let skey = snap_sess.key();
        let short_key = format!("{}:{}", snap_sess.source, snap_sess.short_id);
        let resolved_att = corral_core::attention::resolve_session_attention(
            &snap_sess,
            corral_core::attention::lookup_attention_row(&attention_map, &snap_sess),
            active_runs
                .get(&skey)
                .or_else(|| active_runs.get(&short_key)),
            corral_core::attention::now_unix_f64(),
        );
        let input_busy = pane
            .as_deref()
            .is_some_and(crate::rpc::session_actions::is_pane_input_busy)
            || crate::acp_chat::global_acp_chat_manager().has_active_turn(&skey);
        let effective_attention = if input_busy {
            "working".to_string()
        } else {
            resolved_att.attention.to_string()
        };
        let cwd = if std::path::Path::new(&info.cwd).is_dir() {
            info.cwd.clone()
        } else {
            corral_core::paths::home_dir().display().to_string()
        };
        Ok(Some(SwitchTarget {
            session: crate::model_switch::SwitchSession {
                key: skey,
                runtime: info.source,
                id: info.id,
                path: info.path,
                pane,
                attention: effective_attention,
            },
            cwd,
            is_persisted: true,
        }))
    } else if let Some(pane) = find_hosted_pane_for_key(key) {
        let Some((rt, sid)) = key.split_once(':') else {
            return Err(("usage_error", "key must be <runtime>:<id>".into()));
        };
        let hosted = crate::rpc::cached_hosted_tmux_sessions(false);
        let cwd = hosted
            .iter()
            .find(|h| h.tmux_name == pane)
            .map(|h| h.cwd.clone())
            .filter(|c| !c.is_empty() && std::path::Path::new(c).is_dir())
            .unwrap_or_else(|| corral_core::paths::home_dir().display().to_string());
        let att_db = corral_core::paths::attention_db_path();
        let attention_map = corral_core::attention::load_attention_map(&att_db);
        let active_runs = corral_core::control::load_active_runs();
        let short_id: String = sid.chars().take(8).collect();
        let short_key = format!("{rt}:{short_id}");
        let db_working = attention_map
            .get(key)
            .or_else(|| attention_map.get(&short_key))
            .is_some_and(|row| row.phase == "working");
        let is_busy = db_working
            || crate::rpc::session_actions::is_pane_input_busy(&pane)
            || crate::acp_chat::global_acp_chat_manager().has_active_turn(key)
            || active_runs.contains_key(key)
            || active_runs.contains_key(&short_key);
        Ok(Some(SwitchTarget {
            session: crate::model_switch::SwitchSession {
                key: key.to_string(),
                runtime: rt.to_string(),
                id: sid.to_string(),
                path: String::new(),
                pane: Some(pane),
                attention: if is_busy { "working" } else { "none" }.to_string(),
            },
            cwd,
            is_persisted: false,
        }))
    } else if let Some(meta) = crate::acp_chat::global_acp_chat_manager()
        .warm_session_meta(&crate::rpc::resolve_canonical_session_key(key))
    {
        Ok(Some(SwitchTarget {
            session: crate::model_switch::SwitchSession {
                key: meta.canonical_key,
                runtime: meta.runtime,
                id: meta.native_id,
                path: String::new(),
                pane: None,
                attention: if meta.active { "working" } else { "none" }.to_string(),
            },
            cwd: meta.cwd,
            is_persisted: false,
        }))
    } else {
        Ok(None)
    }
}

fn make_switch_restart_fn<'a>(
    target: &'a SwitchTarget,
    theme: Option<&'a [u8]>,
) -> impl Fn(&[String]) -> Result<(), String> + 'a {
    let switch_sess = &target.session;
    let cwd = target.cwd.as_str();
    let is_persisted = target.is_persisted;
    move |extra_argv: &[String]| -> Result<(), String> {
        let base_argv = if is_persisted {
            corral_core::control::prepare_resume_argv(
                &switch_sess.runtime,
                &switch_sess.id,
                &switch_sess.path,
                cwd,
            )
            .map_err(|error| error.message)?
        } else {
            let abs_cwd = std::path::Path::new(cwd).is_absolute().then_some(cwd);
            seshctl_core::runtime::build_create_plan(
                &switch_sess.runtime,
                abs_cwd,
                &seshctl_core::runtime::CreatePlanOptions {
                    auto_approve: true,
                    ..Default::default()
                },
            )
            .ok()
            .map(|p| p.argv)
            .or_else(|| corral_core::control::build_create_argv(&switch_sess.runtime, cwd))
            .ok_or_else(|| {
                format!(
                    "unsupported or unavailable runtime: {}",
                    switch_sess.runtime
                )
            })?
        };
        if let Some(p) = switch_sess.pane.as_deref() {
            let socket = corral_core::paths::socket_for_session_name(p);
            let _ = corral_core::scanner::kill_tmux_session_and_reap_fast(&socket, p);
        }
        let argv = crate::model_switch::apply_switch_argv_to_plan(
            &switch_sess.runtime,
            base_argv,
            extra_argv,
        );
        let ident: String = switch_sess.id.chars().take(8).collect();
        crate::rpc::session_actions::spawn_hosted_tmux_fast(
            &switch_sess.runtime,
            &ident,
            cwd,
            &argv,
            theme,
        )
        .map(|_| ())
    }
}

pub(crate) fn apply_session_model_switch(
    key: &str,
    model: Option<&str>,
    effort: Option<&str>,
    theme: Option<&[u8]>,
) -> Result<Value, (&'static str, String)> {
    let canonical_for_lock = crate::rpc::resolve_canonical_session_key(key);
    let key_lock = crate::rpc::session_actions::per_key_resume_lock(&canonical_for_lock);
    let _switch_guard = key_lock.lock().unwrap_or_else(|e| e.into_inner());
    let Some(target) = resolve_switch_target(key)? else {
        return Err(("not_found", "session not found".into()));
    };
    // Unhosted ACP-eligible sessions (Antigravity default-on): switch model/effort
    // live over ACP (~10 ms) when warm, or record the override for the next ACP turn
    // without spawning a tmux PTY just to apply a model choice.
    if target.session.pane.is_none()
        && crate::acp_chat::is_eligible_for_chat_acp(&target.session.runtime)
    {
        let catalog = crate::model_switch::get_catalog(&target.session.runtime, false);
        let (effective_model, effective_effort) = crate::model_switch::normalize_selection(
            &target.session.runtime,
            model,
            effort,
            &catalog,
        );
        if effective_model.is_none() && effective_effort.is_none() {
            return Err(("usage_error", "missing model or effort".into()));
        }
        let acp_mgr = crate::acp_chat::global_acp_chat_manager();
        let applied_live = acp_mgr
            .apply_model_override(
                &target.session.key,
                effective_model.as_deref(),
                effective_effort.as_deref(),
            )
            .unwrap_or(false);
        crate::model_switch::clear_pending_switch(&target.session.runtime, &target.session.id);
        crate::model_switch::record_switch_override(
            &target.session.runtime,
            &target.session.id,
            effective_model.as_deref(),
            effective_effort.as_deref(),
        );
        return Ok(json!({
            "ok": true,
            "model": effective_model,
            "reasoning_level": effective_effort,
            "applied": if applied_live { "immediate" } else { "next_turn" },
            "backend": "acp",
        }));
    }
    let restart_fn = make_switch_restart_fn(&target, theme);
    crate::model_switch::set_session_model(&target.session, model, effort, &restart_fn)
}

/// Converges a deferred model/effort switch once the session is no longer `working`.
/// Safe to call from both background watchers (`push.rs`) and just-in-time before
/// `input.text`/`input.image`/`input.file`; acquires and drops `per_key_resume_lock`.
pub(crate) fn flush_pending_model_switch_if_idle(key: &str, theme: Option<&[u8]>) -> bool {
    let canonical = crate::rpc::resolve_canonical_session_key(key);
    let Some((rt, sid)) = canonical.split_once(':') else {
        return false;
    };
    if !crate::model_switch::has_any_pending_switches() {
        return false;
    }
    let pane_hint = crate::rpc::find_hosted_pane_for_key(&canonical);
    let Some((matched_id, _, _)) =
        crate::model_switch::find_pending_switch_id(rt, sid, pane_hint.as_deref())
    else {
        return false;
    };
    let key_lock = crate::rpc::session_actions::per_key_resume_lock(&canonical);
    let _switch_guard = key_lock.lock().unwrap_or_else(|e| e.into_inner());
    let Some((pending_model, pending_effort)) =
        crate::model_switch::load_pending_switch(rt, &matched_id)
    else {
        return false;
    };
    let Ok(Some(target)) = resolve_switch_target(&canonical) else {
        crate::model_switch::clear_pending_switch(rt, &matched_id);
        return false;
    };
    if target.session.attention == "working" {
        return false;
    }
    if target.session.pane.is_none()
        && crate::acp_chat::is_eligible_for_chat_acp(&target.session.runtime)
    {
        let _ = crate::acp_chat::global_acp_chat_manager().apply_model_override(
            &target.session.key,
            pending_model.as_deref(),
            pending_effort.as_deref(),
        );
        crate::model_switch::clear_pending_switch(rt, &matched_id);
        if matched_id != target.session.id {
            crate::model_switch::clear_pending_switch(rt, &target.session.id);
        }
        crate::model_switch::record_switch_override(
            &target.session.runtime,
            &target.session.id,
            pending_model.as_deref(),
            pending_effort.as_deref(),
        );
        return true;
    }
    let restart_fn = make_switch_restart_fn(&target, theme);
    match crate::model_switch::set_session_model(
        &target.session,
        pending_model.as_deref(),
        pending_effort.as_deref(),
        &restart_fn,
    ) {
        Ok(_) => {
            if matched_id != target.session.id {
                crate::model_switch::clear_pending_switch(rt, &matched_id);
            }
            true
        }
        Err(("usage_error" | "not_found", _)) => {
            crate::model_switch::clear_pending_switch(rt, &matched_id);
            false
        }
        Err(_) => false,
    }
}

/// Flushes any deferred model switches whose sessions have returned to idle.
/// O(1) no-op when no pending switches exist.
pub(crate) fn flush_all_idle_pending_model_switches() {
    let keys = crate::model_switch::pending_switch_keys();
    if keys.is_empty() {
        return;
    }
    let theme = crate::push::global_last_terminal_theme();
    for key in keys {
        flush_pending_model_switch_if_idle(&key, theme.as_deref());
    }
}

const USER_PROMPT_TEXT_LIMIT: usize = 500;
const USER_PROMPT_SHORT_TEXT_LIMIT: usize = 160;
const USER_PROMPTS_BYTES: usize = 1024 * 1024;

fn clip_prompt_text(raw: &str, limit: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= limit {
        return trimmed.to_string();
    }
    let prefix: String = trimmed.chars().take(limit).collect();
    let mut out = prefix.trim_end().to_string();
    out.push('…');
    out
}

/// Projects full-session rich messages into the wire payload for
/// `session.userPrompts`, matching Apple's `SessionUserPromptsResponse`
/// (`RichMessage` requires `"role": "user"`) and the shared TUI/host
/// injected-prompt filter.
pub(crate) fn build_user_prompts_rows(msgs: &[Value]) -> (Vec<Value>, usize) {
    let mut rows: Vec<Value> = Vec::new();
    for m in msgs {
        let Some(seq) = m.get("seq").and_then(Value::as_i64).filter(|&s| s > 0) else {
            continue;
        };
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        let text = m.get("text").and_then(Value::as_str).unwrap_or("");
        if !corral_core::prompts::is_human_user_prompt(role, text) {
            continue;
        }
        let clipped = clip_prompt_text(text, USER_PROMPT_TEXT_LIMIT);
        let mut obj = serde_json::Map::with_capacity(4);
        obj.insert("seq".to_string(), json!(seq));
        obj.insert("role".to_string(), json!("user"));
        obj.insert("text".to_string(), json!(clipped));
        if let Some(ts) = m.get("ts").filter(|v| !v.is_null()) {
            obj.insert("ts".to_string(), ts.clone());
        }
        rows.push(Value::Object(obj));
    }
    let total = rows.len();
    let over_budget = serde_json::to_vec(&json!({ "prompts": &rows }))
        .map(|b| b.len() > USER_PROMPTS_BYTES)
        .unwrap_or(false);
    if over_budget {
        for row in &mut rows {
            if let Some(obj) = row.as_object_mut() {
                if let Some(text) = obj.get("text").and_then(Value::as_str) {
                    if text.chars().count() > USER_PROMPT_SHORT_TEXT_LIMIT {
                        let shrunk = clip_prompt_text(text, USER_PROMPT_SHORT_TEXT_LIMIT);
                        obj.insert("text".to_string(), json!(shrunk));
                    }
                }
            }
        }
    }
    (rows, total)
}

/// Filters rich messages down to text-bearing human user prompts and assistant
/// prose replies, stripping `tools` payloads so hover/digest previews are not
/// diluted by tool-only assistant steps.
pub(crate) fn project_text_only_messages(msgs: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for m in msgs {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        let text = m.get("text").and_then(Value::as_str).unwrap_or("");
        let keep = if role.eq_ignore_ascii_case("user") {
            corral_core::prompts::is_human_user_prompt(role, text)
        } else if role.eq_ignore_ascii_case("assistant") {
            !text.trim().is_empty()
        } else {
            false
        };
        if !keep {
            continue;
        }
        if let Some(obj) = m.as_object() {
            let mut stripped = obj.clone();
            stripped.remove("tools");
            out.push(Value::Object(stripped));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_prompts_rows_include_role_filter_injected_and_preserve_order() {
        let msgs = vec![
            json!({ "seq": 1, "role": "user", "text": "/goal fix session status", "ts": 100.5 }),
            json!({ "seq": 2, "role": "assistant", "text": "working on it", "ts": 101.0 }),
            json!({ "seq": 3, "role": "user", "text": "<system-reminder>internal</system-reminder>", "ts": 102.0 }),
            json!({ "seq": 4, "role": "user", "text": "   ", "ts": 103.0 }),
            json!({ "seq": 5, "role": "user", "text": "Implement the plan.", "ts": 104.0 }),
            json!({ "seq": 6, "role": "user", "text": "Task: relay\n\nYou are picking up a session from Codex.", "ts": Value::Null }),
            json!({ "seq": 0, "role": "user", "text": "invalid zero seq", "ts": 105.0 }),
        ];

        let (rows, total) = build_user_prompts_rows(&msgs);
        assert_eq!(total, 2);
        assert_eq!(rows.len(), 2);

        assert_eq!(rows[0]["seq"], 1);
        assert_eq!(rows[0]["role"], "user");
        assert_eq!(rows[0]["text"], "/goal fix session status");
        assert_eq!(rows[0]["ts"], 100.5);

        assert_eq!(rows[1]["seq"], 6);
        assert_eq!(rows[1]["role"], "user");
        assert_eq!(
            rows[1]["text"],
            "Task: relay\n\nYou are picking up a session from Codex."
        );
        assert!(rows[1].get("ts").is_none(), "null ts should be omitted");
    }

    #[test]
    fn user_prompts_rows_truncate_long_text_and_respect_wire_budget() {
        let long_text = "a".repeat(800);
        let (rows, total) = build_user_prompts_rows(&[json!({
            "seq": 1,
            "role": "user",
            "text": long_text,
            "ts": 1.0,
        })]);
        assert_eq!(total, 1);
        let t = rows[0]["text"].as_str().unwrap();
        assert_eq!(t.chars().count(), USER_PROMPT_TEXT_LIMIT + 1);
        assert!(t.ends_with('…'));

        // Exceed 1 MiB across many 500-char prompts and verify shrink to 160 chars + ellipsis.
        let many: Vec<Value> = (1..=2600)
            .map(|i| {
                json!({
                    "seq": i,
                    "role": "user",
                    "text": format!("p{i} {}", "x".repeat(490)),
                    "ts": i as f64,
                })
            })
            .collect();
        let (shrunk, shrunk_total) = build_user_prompts_rows(&many);
        assert_eq!(shrunk_total, 2600);
        assert_eq!(shrunk.len(), 2600);
        for row in &shrunk {
            assert_eq!(row["role"], "user");
            assert!(
                row["text"].as_str().unwrap().chars().count() <= USER_PROMPT_SHORT_TEXT_LIMIT + 1
            );
        }
    }

    #[test]
    fn text_only_projection_skips_tool_only_and_injected_messages_and_strips_tools() {
        let mut msgs = vec![
            json!({ "seq": 1, "role": "user", "text": "Fix arrow alignment", "ts": 1.0 }),
            json!({ "seq": 2, "role": "assistant", "text": "", "tools": [{"id": "t1", "name": "bash"}], "ts": 2.0 }),
            json!({ "seq": 3, "role": "assistant", "text": "Fixed alignment.", "tools": [{"id": "t2", "name": "edit"}], "ts": 3.0 }),
            json!({ "seq": 4, "role": "user", "text": "<system-reminder>injected</system-reminder>", "ts": 4.0 }),
            json!({ "seq": 5, "role": "user", "text": "Divider shrinks on hover", "ts": 5.0 }),
        ];
        // Simulate 25 tool-only assistant turns after the latest user prompt
        for i in 6..=30 {
            msgs.push(json!({
                "seq": i,
                "role": "assistant",
                "text": "   ",
                "tools": [{"id": format!("t{i}"), "name": "bash"}],
                "ts": i as f64,
            }));
        }
        msgs.push(json!({
            "seq": 31,
            "role": "assistant",
            "text": "Divider now stays full width.",
            "ts": 31.0,
        }));

        let filtered = project_text_only_messages(&msgs);
        let seqs: Vec<i64> = filtered
            .iter()
            .filter_map(|m| m.get("seq").and_then(Value::as_i64))
            .collect();
        assert_eq!(seqs, vec![1, 3, 5, 31]);
        for row in &filtered {
            assert!(
                row.get("tools").is_none(),
                "tools must be omitted in text_only mode"
            );
        }
    }

    #[test]
    fn reconcile_session_messages_liveness_clears_stale_hosted_live_and_pid() {
        let mut s = corral_core::snapshot::SnapshotSession {
            source: "pi".into(),
            id: "sess-1".into(),
            short_id: "sess-1".into(),
            keepalive_name: Some("corral-pi-deadbeef".into()),
            path: "/tmp/s.jsonl".into(),
            cwd: "/tmp".into(),
            cwd_display: "/tmp".into(),
            mtime: 100.0,
            display_time: "1m".into(),
            time_source: "event".into(),
            event_time: Some(100.0),
            file_mtime: 100.0,
            size_bytes: 10,
            size_kb: 0.1,
            native_title: None,
            fallback_title: "t".into(),
            status_tag: String::new(),
            live: true,
            pid: Some(42424),
            pid_started_at: Some(100),
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            last_msg_role: None,
            loop_count: None,
            viewed_at: None,
            completion_id: String::new(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
        };
        reconcile_session_messages_liveness(&mut s, None);
        assert_eq!(s.keepalive_name, None);
        assert!(!s.live);
        assert_eq!(s.pid, None);

        reconcile_session_messages_liveness(&mut s, Some("corral-pi-newpane1".into()));
        assert_eq!(s.keepalive_name.as_deref(), Some("corral-pi-newpane1"));
        assert!(s.live);
    }
}
