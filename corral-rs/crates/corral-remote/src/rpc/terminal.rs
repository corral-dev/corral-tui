//! Terminal streaming (`terminal.*`) and project shell (`shell.*`) RPC handlers.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use serde_json::{json, Value};

use crate::protocol::{err_response, ok_response, ChannelId};
use crate::rpc::find_hosted_pane_for_key;
use crate::terminal::{
    close_project_shell, list_project_shells, open_project_shell_with_options, peek_snapshot,
    resize_tmux_window, send_raw_terminal_bytes, theme_report, tmux_bin,
};
use crate::worker::RpcContext;

struct ActivePromptNav {
    token: String,
    cancel: Arc<AtomicBool>,
}

static PROMPT_NAV_TOKENS: OnceLock<Mutex<HashMap<(ChannelId, String), ActivePromptNav>>> =
    OnceLock::new();

fn nav_store() -> &'static Mutex<HashMap<(ChannelId, String), ActivePromptNav>> {
    PROMPT_NAV_TOKENS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn record_prompt_nav(ch: ChannelId, key: &str, nav: &str) -> Arc<AtomicBool> {
    let cancel = Arc::new(AtomicBool::new(false));
    if let Ok(mut guard) = nav_store().lock() {
        if guard.len() > 256 {
            for entry in guard.values() {
                entry.cancel.store(true, Ordering::Relaxed);
            }
            guard.clear();
        }
        if let Some(prev) = guard.insert(
            (ch, key.to_string()),
            ActivePromptNav {
                token: nav.to_string(),
                cancel: cancel.clone(),
            },
        ) {
            prev.cancel.store(true, Ordering::Relaxed);
        }
    }
    cancel
}

fn take_prompt_nav_if_current(ch: ChannelId, key: &str, nav: &str) -> Option<Arc<AtomicBool>> {
    let guard = nav_store().lock().ok()?;
    let active = guard.get(&(ch, key.to_string()))?;
    if active.token == nav {
        Some(active.cancel.clone())
    } else {
        None
    }
}

fn finish_prompt_nav(ch: ChannelId, key: &str, nav: &str) {
    if let Ok(mut guard) = nav_store().lock() {
        if guard
            .get(&(ch, key.to_string()))
            .is_some_and(|a| a.token == nav)
        {
            guard.remove(&(ch, key.to_string()));
        }
    }
}

fn cancel_prompt_nav(ch: ChannelId, key: &str) {
    if let Ok(mut g) = nav_store().lock() {
        if let Some(prev) = g.remove(&(ch, key.to_string())) {
            prev.cancel.store(true, Ordering::Relaxed);
        }
    }
}

/// Cancels any in-flight native prompt navigation for `(ch, key)` (called by
/// non-passive `terminal.input`, `terminal.latest`, and `terminal.detach`).
pub(crate) fn cancel_prompt_nav_for_channel(ch: ChannelId, key: &str) {
    cancel_prompt_nav(ch, key);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PromptTargetMatch {
    pub query: String,
    pub occurrence: usize,
    pub total: usize,
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn count_substring(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    let step_char_bytes = needle.chars().next().map_or(1, char::len_utf8);
    let mut count = 0;
    let mut start = 0;
    while start <= haystack.len() {
        let Some(pos) = haystack[start..].find(needle) else {
            break;
        };
        count += 1;
        start += pos + step_char_bytes;
    }
    count
}

fn message_text(message: &Value) -> &str {
    message.get("text").and_then(Value::as_str).unwrap_or("")
}

/// Normalizing whitespace cannot create a new occurrence of a non-space
/// query fragment. Most assistant output can be searched or skipped as-is.
fn prompt_query_counts<'a>(
    texts: &'a [(&str, OnceCell<String>)],
    query: &'a str,
) -> impl Iterator<Item = usize> + 'a {
    let required_fragment = query
        .split_once(' ')
        .and_then(|_| query.split(' ').max_by_key(|part| part.len()));
    texts
        .iter()
        .map(move |(raw, normalized)| match required_fragment {
            None => count_substring(raw, query),
            Some(fragment) if raw.contains(fragment) => {
                count_substring(normalized.get_or_init(|| normalize_ws(raw)), query)
            }
            Some(_) => 0,
        })
}

pub(crate) fn resolve_prompt_occurrence(
    messages: &[Value],
    target_seq: u64,
) -> Option<PromptTargetMatch> {
    let target_idx = messages.iter().position(|m| {
        m.get("seq").and_then(Value::as_u64) == Some(target_seq)
            && m.get("role").and_then(Value::as_str) == Some("user")
    })?;
    let raw_text = message_text(&messages[target_idx]);
    let compact = normalize_ws(raw_text);
    if compact.is_empty() {
        return None;
    }
    let texts: Vec<_> = messages
        .iter()
        .map(|m| (message_text(m), OnceCell::new()))
        .collect();

    for line in raw_text.lines() {
        let norm_line = normalize_ws(line);
        if norm_line.is_empty() {
            continue;
        }
        let chars: Vec<char> = norm_line.chars().collect();
        let mut start = 0;
        while start < chars.len().min(512) {
            let query: String = chars[start..]
                .iter()
                .take(24)
                .collect::<String>()
                .trim()
                .to_string();
            if (query.chars().count() >= 8 || (start == 0 && !query.is_empty()))
                && prompt_query_counts(&texts, &query).try_fold(0, |total, count| {
                    (total + count <= 1).then_some(total + count)
                }) == Some(1)
            {
                return Some(PromptTargetMatch {
                    query,
                    occurrence: 0,
                    total: 1,
                });
            }
            start += 8;
        }
    }

    let query: String = compact
        .chars()
        .take(24)
        .collect::<String>()
        .trim()
        .to_string();
    if query.is_empty() {
        return None;
    }
    let mut occurrence = 0usize;
    let mut total = 0usize;
    for (idx, count) in prompt_query_counts(&texts, &query).enumerate() {
        if idx == target_idx {
            occurrence = total;
        }
        total += count;
    }
    if total == 0 {
        return None;
    }
    Some(PromptTargetMatch {
        query,
        occurrence,
        total,
    })
}

#[cfg(test)]
pub(crate) fn compute_prompt_offset_from_lines(
    history_size: usize,
    cols: usize,
    joined_lines: &[&str],
    query: &str,
    occurrence: usize,
    total: usize,
) -> Option<usize> {
    if cols == 0 || query.is_empty() || total == 0 || occurrence >= total {
        return None;
    }
    let mut physical_row = 0usize;
    let mut hits = 0;
    let mut target_row = None;
    let step_char_bytes = query.chars().next().map_or(1, char::len_utf8);
    for logical in joined_lines {
        let mut search_from = 0usize;
        while let Some(byte_idx) = logical[search_from..].find(query) {
            let start = search_from + byte_idx;
            if hits == occurrence {
                // Include the first matched character: it may itself start a new row.
                target_row = Some(
                    physical_row + wrapped_rows(&logical[..start + step_char_bytes], cols) - 1,
                );
            }
            hits += 1;
            if hits > total {
                return None;
            }
            search_from = start + step_char_bytes;
        }
        // After locating the target, only the exact match count matters.
        if target_row.is_none() {
            physical_row += wrapped_rows(logical, cols);
        }
    }
    if hits != total {
        return None;
    }
    target_row.map(|row| history_size.saturating_sub(row))
}

#[cfg(test)]
fn wrapped_rows(text: &str, cols: usize) -> usize {
    if !text.as_bytes().contains(&b'\t') {
        return 1 + text.chars().count().saturating_sub(1) / cols;
    }
    let mut rows = 1;
    let mut width = 0;
    for ch in text.chars() {
        let cells = if ch == '\t' { 4 } else { 1 };
        if width + cells > cols && width > 0 {
            rows += 1;
            width = 0;
        }
        width += cells;
    }
    rows
}

fn compute_tmux_prompt_offset(
    pane: &str,
    query: &str,
    occurrence: usize,
    total: usize,
) -> Option<usize> {
    let socket = corral_core::paths::socket_for_session_name(pane);
    let fmt = "#{history_size}:#{pane_width}:#{alternate_on}";
    let meta = std::process::Command::new(tmux_bin())
        .args(["-L", &socket, "display-message", "-p", "-t", pane, fmt])
        .output()
        .ok()?;
    if !meta.status.success() {
        return None;
    }
    let meta_s = String::from_utf8_lossy(&meta.stdout);
    let parts: Vec<&str> = meta_s.trim().split(':').collect();
    if parts.len() != 3 || parts[2] == "1" {
        return None;
    }
    let history: usize = parts[0].parse().ok()?;
    let cols: usize = parts[1].parse().ok()?;
    let raw_out = std::process::Command::new(tmux_bin())
        .args(["-L", &socket, "capture-pane", "-p", "-S", "-", "-t", pane])
        .output()
        .ok()?;
    if !raw_out.status.success() {
        return None;
    }
    let joined_out = std::process::Command::new(tmux_bin())
        .args([
            "-L",
            &socket,
            "capture-pane",
            "-p",
            "-J",
            "-S",
            "-",
            "-t",
            pane,
        ])
        .output()
        .ok()?;
    let raw_str = String::from_utf8_lossy(&raw_out.stdout);
    let joined_str = if joined_out.status.success() {
        String::from_utf8_lossy(&joined_out.stdout)
    } else {
        raw_str.clone()
    };
    let raw_lines: Vec<&str> = raw_str.lines().collect();
    let joined_lines: Vec<&str> = joined_str.lines().collect();
    let wrapped = corral_tmux::prompt_nav::reconcile_wrapped_lines(&raw_lines, &joined_lines, cols);
    let line_idx = corral_tmux::prompt_nav::select_prompt_line_with_occurrence(
        &wrapped, query, occurrence, total,
    )?;
    Some(history.saturating_sub(line_idx))
}

pub fn handles_terminal_method(method: &str) -> bool {
    matches!(
        method,
        "terminal.theme"
            | "terminal.peek"
            | "terminal.attach"
            | "terminal.resize"
            | "terminal.resync"
            | "terminal.latest"
            | "terminal.prompt"
            | "terminal.fill"
            | "terminal.input"
            | "terminal.detach"
            | "shell.list"
            | "shell.open"
            | "shell.close"
    )
}

pub fn handle_terminal_rpc(
    req_id: Value,
    method: &str,
    params: &Value,
    ctx: Option<&RpcContext>,
) -> Value {
    match method {
        "terminal.theme" => {
            if let (Some(c), Some(key)) = (ctx, params.get("key").and_then(Value::as_str)) {
                let bg = params
                    .get("background")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let fg = params
                    .get("foreground")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(report) = theme_report(bg, fg) {
                    if !c.readonly {
                        c.hub.note_terminal_theme(&c.channel_id, report.clone());
                    }
                    c.hub.terminals().set_theme(&c.channel_id, key, report);
                }
            }
            ok_response(req_id, json!({ "ok": true }))
        }
        "terminal.peek" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let Some(pane) = find_hosted_pane_for_key(key) else {
                return err_response(req_id, "not_found", "session is not hosted in tmux");
            };
            match peek_snapshot(&pane, None) {
                Some((cols, rows, data)) => ok_response(
                    req_id,
                    json!({
                        "cols": cols,
                        "rows": rows,
                        "pane": pane,
                        "data": BASE64_STD.encode(&data),
                    }),
                ),
                None => err_response(req_id, "unavailable", "failed capturing tmux pane"),
            }
        }
        "terminal.attach" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let cols = params
                .get("cols")
                .and_then(Value::as_u64)
                .unwrap_or(120)
                .clamp(40, 400);
            let rows = params
                .get("rows")
                .and_then(Value::as_u64)
                .unwrap_or(36)
                .clamp(10, 200);
            let active = params
                .get("active")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let allow_vote = !ctx.is_some_and(|c| c.readonly);
            let explicit_theme = if allow_vote {
                params
                    .get("background")
                    .and_then(Value::as_str)
                    .and_then(|bg| {
                        let fg = params
                            .get("foreground")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        theme_report(bg, fg)
                    })
            } else {
                None
            };
            let theme = if allow_vote {
                crate::rpc::remember_client_theme(ctx, params)
            } else {
                None
            };
            let mut pane = match find_hosted_pane_for_key(key) {
                Some(p) => p,
                None if allow_vote && !key.starts_with("shell:") => {
                    let canonical = crate::rpc::resolve_canonical_session_key(key);
                    let released_meta = match crate::acp_chat::global_acp_chat_manager()
                        .release_if_idle_for_terminal_with_meta(&canonical)
                    {
                        Ok(meta) => meta,
                        Err(msg) => return err_response(req_id, "busy", &msg),
                    };
                    match crate::rpc::session_actions::auto_resume_hosted_session(
                        key,
                        ctx,
                        theme.as_deref(),
                    ) {
                        Ok(p) => p,
                        Err(msg) => {
                            if let Some(meta) = released_meta {
                                match crate::rpc::session_actions::spawn_tmux_for_empty_acp_handover(
                                    &meta,
                                    ctx,
                                    theme.as_deref(),
                                ) {
                                    Ok(pane_name) => pane_name,
                                    Err(e) => return err_response(req_id, "unavailable", &e),
                                }
                            } else {
                                return err_response(req_id, "unavailable", &msg);
                            }
                        }
                    }
                }
                None => return err_response(req_id, "not_found", "session is not hosted in tmux"),
            };
            let attach_theme = explicit_theme.or(theme.clone());
            let (actual_cols, actual_rows, seq, data) = if let Some(c) = ctx {
                if let Some(push_tx) = c.hub.push_sender_for(&c.channel_id) {
                    match c.hub.terminals().attach(
                        c.channel_id,
                        key.to_string(),
                        pane.clone(),
                        cols,
                        rows,
                        active,
                        allow_vote,
                        attach_theme.clone(),
                        push_tx.clone(),
                    ) {
                        Ok(res) => res,
                        Err(msg) => {
                            // If the pane vanished between cache lookup and attach, refresh
                            // the live tmux list so we either auto-resume once or return
                            // `not_found` instead of trapping clients in an infinite
                            // `unavailable` retry loop at "Connecting".
                            let fresh = crate::rpc::cached_hosted_tmux_sessions(true);
                            let pane_alive = fresh.iter().any(|h| h.tmux_name == pane);
                            if !pane_alive {
                                if allow_vote && !key.starts_with("shell:") {
                                    let canonical = crate::rpc::resolve_canonical_session_key(key);
                                    if let Err(msg) = crate::acp_chat::global_acp_chat_manager()
                                        .release_if_idle_for_terminal(&canonical)
                                    {
                                        return err_response(req_id, "busy", &msg);
                                    }
                                    match crate::rpc::session_actions::auto_resume_hosted_session(
                                        key,
                                        ctx,
                                        theme.as_deref(),
                                    ) {
                                        Ok(new_pane) => {
                                            pane = new_pane;
                                            match c.hub.terminals().attach(
                                                c.channel_id,
                                                key.to_string(),
                                                pane.clone(),
                                                cols,
                                                rows,
                                                active,
                                                allow_vote,
                                                attach_theme,
                                                push_tx,
                                            ) {
                                                Ok(res) => res,
                                                Err(msg2) => {
                                                    return err_response(
                                                        req_id,
                                                        "unavailable",
                                                        &msg2,
                                                    )
                                                }
                                            }
                                        }
                                        Err(_) => {
                                            return err_response(
                                                req_id,
                                                "not_found",
                                                "session is not hosted in tmux",
                                            );
                                        }
                                    }
                                } else {
                                    return err_response(
                                        req_id,
                                        "not_found",
                                        "session is not hosted in tmux",
                                    );
                                }
                            } else {
                                let socket = corral_core::paths::socket_for_session_name(&pane);
                                let (c_ver, s_ver) =
                                    corral_tmux::probe_tmux_client_and_server_version(&socket);
                                if let (Some(cv), Some(sv)) = (c_ver, s_ver) {
                                    if cv != sv {
                                        return err_response(
                                            req_id,
                                            "unavailable",
                                            &format!(
                                                "{msg} [tmux version mismatch: client {}.{} != server {}.{}]",
                                                cv.0, cv.1, sv.0, sv.1
                                            ),
                                        );
                                    }
                                }
                                return err_response(req_id, "unavailable", &msg);
                            }
                        }
                    }
                } else {
                    if active && allow_vote {
                        resize_tmux_window(&pane, cols, rows);
                    }
                    let Some((c2, r2, d)) = peek_snapshot(&pane, None) else {
                        let fresh = crate::rpc::cached_hosted_tmux_sessions(true);
                        if !fresh.iter().any(|h| h.tmux_name == pane) {
                            return err_response(
                                req_id,
                                "not_found",
                                "session is not hosted in tmux",
                            );
                        }
                        return err_response(req_id, "unavailable", "failed capturing tmux pane");
                    };
                    (c2, r2, 1, d)
                }
            } else {
                if active && allow_vote {
                    resize_tmux_window(&pane, cols, rows);
                }
                let Some((c2, r2, d)) = peek_snapshot(&pane, None) else {
                    let fresh = crate::rpc::cached_hosted_tmux_sessions(true);
                    if !fresh.iter().any(|h| h.tmux_name == pane) {
                        return err_response(req_id, "not_found", "session is not hosted in tmux");
                    }
                    return err_response(req_id, "unavailable", "failed capturing tmux pane");
                };
                (c2, r2, 1, d)
            };
            ok_response(
                req_id,
                json!({
                    "cols": actual_cols,
                    "rows": actual_rows,
                    "pane": pane,
                    "seq": seq,
                    "data": BASE64_STD.encode(&data),
                }),
            )
        }
        "terminal.resize" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let cols = params
                .get("cols")
                .and_then(Value::as_u64)
                .unwrap_or(120)
                .clamp(40, 400);
            let rows = params
                .get("rows")
                .and_then(Value::as_u64)
                .unwrap_or(36)
                .clamp(10, 200);
            let active = params
                .get("active")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let Some(pane) = find_hosted_pane_for_key(key) else {
                return err_response(req_id, "not_found", "session is not hosted in tmux");
            };
            let allow_vote = !ctx.is_some_and(|c| c.readonly);
            if let Some(c) = ctx {
                c.hub
                    .terminals()
                    .resize(&c.channel_id, key, &pane, cols, rows, active, allow_vote);
            } else if active && allow_vote {
                resize_tmux_window(&pane, cols, rows);
            }
            ok_response(req_id, json!({ "cols": cols, "rows": rows, "pane": pane }))
        }
        "terminal.resync" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let history = params
                .get("history")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let Some(pane) = find_hosted_pane_for_key(key) else {
                return err_response(req_id, "not_found", "session is not hosted in tmux");
            };
            if let Some(c) = ctx {
                if let Some(push_tx) = c.hub.push_sender_for(&c.channel_id) {
                    c.hub
                        .terminals()
                        .resync(&c.channel_id, key, &pane, history, &push_tx);
                }
            }
            ok_response(req_id, json!({ "ok": true, "pane": pane }))
        }
        "terminal.latest" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            if let Some(c) = ctx {
                cancel_prompt_nav(c.channel_id, key);
            }
            let Some(pane) = find_hosted_pane_for_key(key) else {
                return err_response(req_id, "not_found", "session is not hosted in tmux");
            };
            let runtime = key.split_once(':').map(|(rt, _)| rt).unwrap_or("");
            if let Some(c) = ctx {
                if let Some(push_tx) = c.hub.push_sender_for(&c.channel_id) {
                    c.hub.terminals().return_to_latest(
                        &c.channel_id,
                        key,
                        &pane,
                        runtime,
                        &push_tx,
                    );
                }
            }
            ok_response(req_id, json!({ "ok": true, "pane": pane }))
        }
        "terminal.prompt" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let Some(pane) = find_hosted_pane_for_key(key) else {
                return err_response(req_id, "not_found", "session is not hosted in tmux");
            };
            if let Some(seq) = params.get("seq").and_then(Value::as_u64) {
                let native = params
                    .get("native")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if native && ctx.is_some_and(|c| c.readonly) {
                    return err_response(
                        req_id,
                        "unauthorized",
                        "readonly device cannot run native prompt navigation",
                    );
                }
                let nav = params.get("navigation").and_then(Value::as_str);
                let cancel = if let (Some(c), Some(n)) = (ctx, nav) {
                    if native {
                        let Some(flag) = take_prompt_nav_if_current(c.channel_id, key, n) else {
                            return err_response(req_id, "stale", "prompt navigation superseded");
                        };
                        flag
                    } else {
                        record_prompt_nav(c.channel_id, key, n)
                    }
                } else {
                    Arc::new(AtomicBool::new(false))
                };
                let canonical = crate::rpc::resolve_canonical_session_key(key);
                let cache = crate::message_cache::global_message_cache();
                let Ok(info) = cache.resolve_session_info(&canonical) else {
                    return err_response(req_id, "not_found", "session not found");
                };
                let msgs = cache
                    .get_or_load(&info, false)
                    .map(|(m, _)| m)
                    .unwrap_or_default();
                let cur_gen = crate::rpc::resolve_session_generation(&canonical, &msgs);
                let req_gen = params
                    .get("generation")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if req_gen > 0 && req_gen != cur_gen {
                    return err_response(req_id, "stale", "session history generation changed");
                }
                let Some(resolved) = resolve_prompt_occurrence(&msgs, seq) else {
                    return err_response(req_id, "not_found", "prompt not found in session");
                };
                if native {
                    let runtime = canonical.split_once(':').map(|(rt, _)| rt).unwrap_or("");
                    let human_prompts: Vec<(u64, String)> = msgs
                        .iter()
                        .filter_map(|m| {
                            let m_seq = m.get("seq").and_then(Value::as_u64)?;
                            let role = m.get("role").and_then(Value::as_str).unwrap_or("");
                            let text = m.get("text").and_then(Value::as_str).unwrap_or("");
                            corral_core::prompts::is_human_user_prompt(role, text)
                                .then(|| (m_seq, text.trim().to_string()))
                        })
                        .collect();
                    let prompt_texts: Vec<String> =
                        human_prompts.iter().map(|(_, t)| t.clone()).collect();
                    let prompt_ordinal = human_prompts.iter().position(|(s, _)| *s == seq);
                    let (target_text, occ, total) = if let Some(ord) = prompt_ordinal {
                        let target_raw = prompt_texts[ord].clone();
                        let target_norm = normalize_ws(&target_raw);
                        let occ = prompt_texts[..ord]
                            .iter()
                            .filter(|t| normalize_ws(t) == target_norm)
                            .count();
                        let total = prompt_texts
                            .iter()
                            .filter(|t| normalize_ws(t) == target_norm)
                            .count()
                            .max(1);
                        (target_raw, occ, total)
                    } else {
                        (resolved.query.clone(), resolved.occurrence, resolved.total)
                    };
                    let pane_height =
                        corral_tmux::prompt_nav::query_pane_height(&pane).unwrap_or(36);
                    let hold = ctx.map(|c| c.hub.terminals().begin_navigation_hold(&pane));
                    let nav_req = corral_tmux::prompt_nav::PromptJumpRequest {
                        tmux_name: &pane,
                        runtime,
                        prompt_text: &target_text,
                        pane_height,
                        occurrence: occ,
                        total,
                        prompt_ordinal,
                        prompt_count: (!prompt_texts.is_empty()).then_some(prompt_texts.len()),
                        prompt_texts: (!prompt_texts.is_empty()).then_some(&prompt_texts),
                        allow_escape: true,
                    };
                    let nav_started = std::time::Instant::now();
                    let jump_res = corral_tmux::prompt_nav::jump_to_prompt(&nav_req, &cancel);
                    let nav_ms = nav_started.elapsed().as_millis();
                    let res_label = match &jump_res {
                        corral_tmux::prompt_nav::PromptJumpResult::Found { .. } => "found",
                        corral_tmux::prompt_nav::PromptJumpResult::NotInTerminal => "absent",
                        corral_tmux::prompt_nav::PromptJumpResult::Failed(r)
                            if r == "cancelled" || cancel.load(Ordering::Relaxed) =>
                        {
                            "cancelled"
                        }
                        corral_tmux::prompt_nav::PromptJumpResult::Failed(r) => r.as_str(),
                    };
                    eprintln!(
                        "[corral-prompt-nav] rt={runtime} ord={}/{} res={res_label} ({nav_ms}ms)",
                        prompt_ordinal.map_or_else(|| "?".into(), |o| o.to_string()),
                        prompt_texts.len(),
                    );
                    drop(hold);
                    if let (Some(c), Some(n)) = (ctx, nav) {
                        finish_prompt_nav(c.channel_id, key, n);
                    }
                    if let Some(c) = ctx {
                        if let Some(push_tx) = c.hub.push_sender_for(&c.channel_id) {
                            c.hub.terminals().resync_and_wait(
                                &c.channel_id,
                                key,
                                &pane,
                                Some(2000),
                                &push_tx,
                                Duration::from_millis(600),
                            );
                        }
                    }
                    return match jump_res {
                        corral_tmux::prompt_nav::PromptJumpResult::Found { .. } => {
                            ok_response(req_id, json!({ "query": resolved.query, "native": true }))
                        }
                        corral_tmux::prompt_nav::PromptJumpResult::NotInTerminal => {
                            err_response(req_id, "absent", "prompt is no longer in terminal")
                        }
                        corral_tmux::prompt_nav::PromptJumpResult::Failed(reason)
                            if reason == "cancelled" || cancel.load(Ordering::Relaxed) =>
                        {
                            err_response(req_id, "stale", "prompt navigation superseded")
                        }
                        corral_tmux::prompt_nav::PromptJumpResult::Failed(reason) => {
                            let msg = if reason.is_empty() {
                                "prompt could not be located".to_string()
                            } else {
                                reason
                            };
                            err_response(req_id, "unavailable", &msg)
                        }
                    };
                }
                let offset = compute_tmux_prompt_offset(
                    &pane,
                    &resolved.query,
                    resolved.occurrence,
                    resolved.total,
                );
                return ok_response(
                    req_id,
                    json!({
                        "query": resolved.query,
                        "occurrence": resolved.occurrence,
                        "total": resolved.total,
                        "offset": offset,
                        "native": false,
                    }),
                );
            }
            let needle = params
                .get("text")
                .or_else(|| params.get("prompt"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let socket = corral_core::paths::socket_for_session_name(&pane);
            let mut found = false;
            if !needle.is_empty() {
                if let Ok(out) = std::process::Command::new(tmux_bin())
                    .args([
                        "-L",
                        &socket,
                        "capture-pane",
                        "-p",
                        "-J",
                        "-S",
                        "-2000",
                        "-t",
                        &pane,
                    ])
                    .output()
                {
                    if out.status.success() {
                        let screen = String::from_utf8_lossy(&out.stdout);
                        let norm_needle = normalize_ws(needle).to_ascii_lowercase();
                        let norm_screen = normalize_ws(&screen).to_ascii_lowercase();
                        let probe: String = norm_needle.chars().take(64).collect();
                        found = !probe.is_empty() && norm_screen.contains(&probe);
                    }
                }
            }
            if let Some(c) = ctx {
                if let Some(push_tx) = c.hub.push_sender_for(&c.channel_id) {
                    c.hub
                        .terminals()
                        .resync(&c.channel_id, key, &pane, Some(500), &push_tx);
                }
            }
            ok_response(req_id, json!({ "ok": true, "found": found, "pane": pane }))
        }
        "terminal.fill" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let Some(text) = params.get("text").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: text");
            };
            let Some(pane) = find_hosted_pane_for_key(key) else {
                return err_response(req_id, "not_found", "session is not hosted in tmux");
            };
            let backend = corral_core::control::bound_asc_backend(&pane);
            match backend.paste_text(&pane, text) {
                Ok(()) => ok_response(req_id, json!({ "ok": true, "pane": pane })),
                Err(e) => err_response(req_id, &e.code, &e.message),
            }
        }
        "terminal.input" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let Some(b64) = params.get("data").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: data");
            };
            let Ok(bytes) = BASE64_STD.decode(b64) else {
                return err_response(req_id, "usage_error", "invalid base64 data");
            };
            let passive = params.get("passive").and_then(Value::as_bool) == Some(true);
            // Zero-fork hot path: write directly to the already-attached tmux -C channel.
            if let Some(c) = ctx {
                if !passive && !bytes.is_empty() {
                    cancel_prompt_nav(c.channel_id, key);
                }
                if let Some(res) = c
                    .hub
                    .terminals()
                    .send_input(&c.channel_id, key, &bytes, passive)
                {
                    return match res {
                        Ok(pane) => ok_response(req_id, json!({ "ok": true, "pane": pane })),
                        Err(e) => err_response(req_id, "unavailable", &e),
                    };
                }
            }
            let Some(pane) = find_hosted_pane_for_key(key) else {
                return err_response(req_id, "not_found", "session is not hosted in tmux");
            };
            match send_raw_terminal_bytes(&pane, &bytes) {
                Ok(()) => ok_response(req_id, json!({ "ok": true, "pane": pane })),
                Err(e) => err_response(req_id, "unavailable", &e),
            }
        }
        "terminal.detach" => {
            let detached =
                if let (Some(c), Some(key)) = (ctx, params.get("key").and_then(Value::as_str)) {
                    cancel_prompt_nav(c.channel_id, key);
                    c.hub.terminals().detach(&c.channel_id, key)
                } else {
                    false
                };
            ok_response(req_id, json!({ "ok": true, "detached": detached }))
        }
        "shell.list" => ok_response(req_id, json!({ "shells": list_project_shells() })),
        "shell.open" => {
            if list_project_shells().len() >= 16 {
                return err_response(
                    req_id,
                    "unavailable",
                    "maximum concurrent project shells reached (16)",
                );
            }
            let default_home = corral_core::paths::home_dir().display().to_string();
            let explicit_cwd = params
                .get("cwd")
                .or_else(|| params.get("project"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let cwd = explicit_cwd.unwrap_or(&default_home);
            if ctx.is_some() && explicit_cwd.is_some() {
                let state = crate::config::load_state_from(&crate::config::remote_dir());
                if !state.host_id.is_empty() {
                    let snap = crate::rpc::load_cached_or_fresh_snapshot(200);
                    let known: Vec<String> = snap
                        .sessions
                        .values()
                        .flatten()
                        .filter(|s| !s.cwd.trim().is_empty())
                        .map(|s| s.cwd.clone())
                        .collect();
                    if let Err(msg) = crate::rpc::session_actions::assert_cwd_allowed(
                        cwd,
                        &known,
                        &state.cwd_whitelist,
                    ) {
                        return err_response(req_id, "usage_error", &msg);
                    }
                }
            }
            let cols = params
                .get("cols")
                .and_then(Value::as_u64)
                .map(|v| v.clamp(20, 400) as u16)
                .unwrap_or(120);
            let rows = params
                .get("rows")
                .and_then(Value::as_u64)
                .map(|v| v.clamp(8, 200) as u16)
                .unwrap_or(36);
            let theme = crate::rpc::remember_client_theme(ctx, params);
            match open_project_shell_with_options(cwd, cols, rows, theme.as_deref()) {
                Ok(shell) => ok_response(req_id, json!({ "shell": shell })),
                Err(e) => err_response(req_id, "unavailable", &e),
            }
        }
        "shell.close" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            let closed = close_project_shell(key);
            ok_response(req_id, json!({ "ok": true, "closed": closed }))
        }
        other => err_response(req_id, "not_found", &format!("unknown method: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_unique_and_repeated_prompt_occurrences_and_offsets() {
        let msgs = vec![
            json!({"seq": 1, "role": "user", "text": "Fix bug"}),
            json!({"seq": 2, "role": "assistant", "text": "Sure"}),
            json!({"seq": 3, "role": "user", "text": "Fix bug"}),
            json!({"seq": 4, "role": "user", "text": "Unique follow up request here"}),
        ];
        let rep = resolve_prompt_occurrence(&msgs, 3).unwrap();
        assert_eq!(rep.query, "Fix bug");
        assert_eq!(rep.occurrence, 1);
        assert_eq!(rep.total, 2);

        let uniq = resolve_prompt_occurrence(&msgs, 4).unwrap();
        assert_eq!(uniq.occurrence, 0);
        assert_eq!(uniq.total, 1);

        let joined = vec!["> Fix bug", "Sure", "> Fix bug"];
        let offset = compute_prompt_offset_from_lines(10, 80, &joined, "Fix bug", 1, 2);
        assert_eq!(offset, Some(8));
    }

    #[test]
    fn resolves_cjk_and_multibyte_prompts_without_utf8_boundary_panic() {
        let msgs = vec![
            json!({"seq": 1, "role": "user", "text": "我尝试使用Corral的prompts跳转 一直卡在locating 给我根治"}),
            json!({"seq": 2, "role": "assistant", "text": "好的，马上帮你查"}),
            json!({"seq": 3, "role": "user", "text": "继续"}),
            json!({"seq": 4, "role": "assistant", "text": "继续处理中"}),
            json!({"seq": 5, "role": "user", "text": "继续"}),
            json!({"seq": 6, "role": "user", "text": "🚀 发布一下新版"}),
        ];

        let first = resolve_prompt_occurrence(&msgs, 1).unwrap();
        assert_eq!(first.occurrence, 0);
        assert_eq!(first.total, 1);

        let second_dup = resolve_prompt_occurrence(&msgs, 5).unwrap();
        assert_eq!(second_dup.query, "继续");
        assert_eq!(second_dup.occurrence, 2);
        assert_eq!(second_dup.total, 3);

        let emoji = resolve_prompt_occurrence(&msgs, 6).unwrap();
        assert_eq!(emoji.occurrence, 0);
        assert_eq!(emoji.total, 1);

        let joined = vec![
            "> 我尝试使用Corral的prompts跳转",
            "好的",
            "> 继续",
            "继续处理中",
            "> 继续",
        ];
        let offset = compute_prompt_offset_from_lines(20, 80, &joined, "继续", 2, 3);
        assert_eq!(offset, Some(16));
    }

    #[test]
    fn prompt_lookup_keeps_normalized_whitespace_and_overlapping_occurrences() {
        let messages = [
            json!({"seq": 1, "role": "assistant", "text": "Saw go\t\n\u{2003}now"}),
            json!({"seq": 2, "role": "user", "text": "go now"}),
            json!({"seq": 3, "role": "assistant", "text": "哈哈哈"}),
            json!({"seq": 4, "role": "user", "text": "哈哈"}),
        ];
        for (seq, occurrence, total) in [(2, 1, 2), (4, 2, 3)] {
            let target = resolve_prompt_occurrence(&messages, seq).unwrap();
            assert_eq!((target.occurrence, target.total), (occurrence, total));
        }
    }

    #[test]
    fn retained_offset_counts_wraps_and_checks_matches_after_the_target() {
        let lines = ["", "12345\t123456", "123456继续", "继续"];
        // The first two entries consume 1 + 3 rows. The matched character
        // beginning the next line's wrap lands at physical row 5.
        assert_eq!(
            compute_prompt_offset_from_lines(20, 6, &lines, "继续", 0, 2),
            Some(15)
        );
        assert_eq!(
            compute_prompt_offset_from_lines(20, 6, &lines, "继续", 1, 2),
            Some(14)
        );
        assert_eq!(
            compute_prompt_offset_from_lines(20, 6, &lines, "继续", 0, 1),
            None
        );
    }

    #[test]
    #[ignore = "release-mode component timings; not a click-to-frame test"]
    fn profile_prompt_lookup() {
        use std::hint::black_box;
        use std::time::Instant;

        let body = "Mixed assistant output, café and 工具 output.\n\t".repeat(100);
        let mut messages: Vec<_> = (1..=12_000)
            .map(|seq| json!({"seq": seq, "role": "assistant", "text": body}))
            .collect();
        for (seq, text) in [
            (101, "继续"),
            (6001, "Check the orange marker"),
            (11001, "继续"),
        ] {
            messages[seq - 1] = json!({"seq": seq, "role": "user", "text": text});
        }
        let filler = "filler with spaces 结尾 ".repeat(8);
        let mut lines = vec![filler.as_str(); 10_000];
        lines[100] = "> 继续";
        lines[9_000] = "> 继续";
        let cases: [(&str, &dyn Fn()); 3] = [
            ("lookup repeated", &|| {
                assert_eq!(
                    black_box(resolve_prompt_occurrence(&messages, 11001))
                        .unwrap()
                        .occurrence,
                    1
                )
            }),
            ("lookup unique", &|| {
                assert_eq!(
                    black_box(resolve_prompt_occurrence(&messages, 6001))
                        .unwrap()
                        .total,
                    1
                )
            }),
            ("retained offset", &|| {
                assert!(black_box(compute_prompt_offset_from_lines(
                    20_000, 80, &lines, "继续", 1, 2
                ))
                .is_some())
            }),
        ];
        for (label, run) in cases {
            let mut ms: Vec<_> = (0..21)
                .map(|_| {
                    let start = Instant::now();
                    run();
                    start.elapsed().as_secs_f64() * 1000.0
                })
                .collect();
            ms.sort_by(f64::total_cmp);
            eprintln!("{label}: median {:.3} ms, max {:.3} ms", ms[10], ms[20]);
        }
    }

    #[test]
    fn cancelling_prompt_nav_flips_cancel_flag_and_invalidates_token() {
        let ch: ChannelId = [7u8; 16];
        let key = "antigravity:test-cancel";
        let flag1 = record_prompt_nav(ch, key, "nav-1");
        assert!(!flag1.load(Ordering::Relaxed));
        assert!(take_prompt_nav_if_current(ch, key, "nav-1").is_some());

        let flag2 = record_prompt_nav(ch, key, "nav-2");
        assert!(flag1.load(Ordering::Relaxed));
        assert!(!flag2.load(Ordering::Relaxed));
        assert!(take_prompt_nav_if_current(ch, key, "nav-1").is_none());

        cancel_prompt_nav_for_channel(ch, key);
        assert!(flag2.load(Ordering::Relaxed));
        assert!(take_prompt_nav_if_current(ch, key, "nav-2").is_none());
    }
}
