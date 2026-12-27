//! Read-only Corral session query commands (`peers`, `list`, `search`, `show`,
//! `share`, `export`, `context`, `describe`, `diagnose`) backed by `corral-core`
//! and embedded `seshkit-core`.

use std::collections::{BTreeMap, HashSet};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use corral_core::attention::{
    load_attention_map, load_views_map, lookup_attention_row, resolve_session_attention,
    AttentionRow,
};
use corral_core::control::{
    build_resume_argv, detect_installed_runtimes, installed_runtime_ids, load_active_runs,
    DelegatedRunInfo,
};
use corral_core::corral_id::{derive_corral_id, equivalent_session_refs, normalize_corral_id};
use corral_core::deep_link::{
    build_session_link, local_host_id, local_host_prefix, osc8_hyperlink, parse_session_link,
    session_link, session_link_from_ref, SessionLinkOptions,
};
use corral_core::handoff::prepare_handoff;
use corral_core::paths::{
    attention_db_path, cache_dir, control_root, hidden_sessions_db_path, home_dir,
    keepalive_tmux_conf_path, sidebar_snapshot_path, socket_for_session_name, titles_path,
    KEEPALIVE_SOCKET,
};
use corral_core::plugins::{is_hidden_session, load_plugin_index, session_hide_prefixes};
use corral_core::scanner::{
    find_hosted_pane_via_claims_or_snapshot, list_hosted_tmux_sessions, scan_sidebar_snapshot,
    ScanConfig, ACTIVE_RUNTIMES,
};
use corral_core::snapshot::{load_titles, SidebarSnapshot, SnapshotSession};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};
use seshkit_core::commands::{read_history, run_export, ExportQuery};
use seshkit_core::models::SessionInfo;
use seshkit_core::parsers::ScanOptions;
use seshkit_core::transcript::load_events;

use crate::describe_catalog::builtin_command_specs;
use crate::envelope::{
    check_fields, matches_project, now_unix, ok_envelope, parse_bound, parse_fields_arg,
    print_json, project_fields, resolve_format, resolve_out_path, truncate_chars, tsv_cell,
    CliError, OutFmt, DEFAULT_LIST_FIELDS, SEARCH_EXTRA_FIELDS, SESSION_FIELD_NAMES,
    SHOW_EXTRA_FIELDS,
};

const COMPACT_SHOW_MSG_MAX_CHARS: usize = 1500;
const COMPACT_SHARE_EVENT_MAX_CHARS: usize = 500;

fn preferred_session_ref(source: &str, id: &str, key: &str) -> String {
    let cid = derive_corral_id(source, id);
    if cid.is_empty() {
        key.to_string()
    } else {
        cid
    }
}

const SHARE_SCHEMA_ID: &str = "seshkit.transcript/v1";
const SHARE_EVENT_TYPES: &[&str] = &[
    "user_message",
    "assistant_message",
    "thinking",
    "tool_call",
    "tool_result",
];

fn session_control_mode(s: &SnapshotSession) -> &'static str {
    if s.keepalive_name.is_some() {
        "hosted"
    } else if s.live {
        "external"
    } else {
        "resume"
    }
}

fn format_shell_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if arg.is_empty()
                || arg
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | '$'))
            {
                let escaped = arg.replace('\\', "\\\\").replace('"', "\\\"");
                format!("\"{escaped}\"")
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalize_status_enum(status_tag: &str) -> &'static str {
    let t = status_tag.trim();
    if t.is_empty() {
        return "unknown";
    }
    if t.eq_ignore_ascii_case("done") || t.contains("完成") {
        return "done";
    }
    if t.eq_ignore_ascii_case("pending")
        || t.contains("待回复")
        || t.contains("进行")
        || t.contains("执行")
    {
        return "pending";
    }
    if t.eq_ignore_ascii_case("aborted")
        || t.contains("中断")
        || t.contains("失败")
        || t.contains("错误")
    {
        return "aborted";
    }
    "unknown"
}

fn parse_agent_header(text: &str) -> Option<String> {
    for line in text.lines() {
        let s = line.trim();
        if s.is_empty() {
            continue;
        }
        if let Some(rest) = s.strip_prefix("[from ") {
            if let Some(sender) = rest.strip_suffix(" · peer, not user]") {
                let sender = sender.trim();
                if !sender.is_empty() && sender != "unknown" {
                    return Some(sender.to_string());
                }
                return None;
            }
        }
        if let Some(rest) = s.strip_prefix("[Agent message via Corral from ") {
            if let Some(sender) = rest.strip_suffix(']') {
                let sender = sender.trim();
                if !sender.is_empty() {
                    return Some(sender.to_string());
                }
            }
        }
        return None;
    }
    None
}

fn infer_origin_from_text(
    first_user: &str,
    active_run: Option<&DelegatedRunInfo>,
) -> (
    &'static str,
    Option<String>,
    &'static str,
    Vec<&'static str>,
) {
    if let Some(sender) = parse_agent_header(first_user) {
        return ("agent", Some(sender), "high", vec!["corral.agent_header"]);
    }
    if seshctl_core::correlation::has_marker(first_user, "Corral") || active_run.is_some() {
        return (
            "agent",
            active_run.map(|r| r.actor.clone()),
            "medium",
            vec!["corral.run_marker"],
        );
    }
    let trimmed = first_user.trim();
    if trimmed.starts_with("[from unknown · peer, not user]")
        || trimmed.starts_with("[Unattributed sender via Corral]")
    {
        return ("agent", None, "medium", vec!["corral.unattributed_peer"]);
    }
    if !trimmed.is_empty() {
        return ("human", None, "low", vec!["first_user_msg"]);
    }
    ("unknown", None, "low", vec!["origin-unavailable"])
}

fn classify_message_origin(role: &str, text: &str) -> &'static str {
    if role == "assistant" {
        return "assistant";
    }
    if role == "system" {
        return "system";
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "unknown";
    }
    if parse_agent_header(trimmed).is_some()
        || seshctl_core::correlation::has_marker(trimmed, "Corral")
        || trimmed.starts_with("[from unknown · peer, not user]")
        || trimmed.starts_with("[Corral]")
    {
        return "agent";
    }
    "human"
}

pub(crate) fn resolve_session_ref(
    raw_ref: &str,
    opts: &ScanOptions,
) -> Result<SessionInfo, CliError> {
    let trimmed_input = raw_ref.trim();
    let unwrapped = parse_session_link(trimmed_input).map(|p| p.session_ref);
    let trimmed = unwrapped.as_deref().unwrap_or(trimmed_input).trim();
    let norm_cid = normalize_corral_id(trimmed);
    let primary = seshkit_core::commands::resolve_ref(trimmed, opts);
    if let Ok(ref info) = primary {
        if ACTIVE_RUNTIMES.contains(&info.source.as_str()) {
            return Ok(info.clone());
        }
    }

    let mut matches: Vec<SessionInfo> = Vec::new();
    let runtime_hint = trimmed
        .split_once(':')
        .map(|(rt, _)| rt.trim().to_ascii_lowercase());
    let scan_limits: &[usize] = if opts.limit < 5000 {
        &[opts.limit, 5000]
    } else {
        &[opts.limit]
    };
    for &scan_limit in scan_limits {
        let mut scan_opts = opts.clone();
        scan_opts.limit = scan_limit;
        for parser in seshkit_core::parsers::registered_parsers() {
            let rt_id = parser.id();
            if !ACTIVE_RUNTIMES.contains(&rt_id) {
                continue;
            }
            if runtime_hint
                .as_deref()
                .is_some_and(|h| !h.is_empty() && h != rt_id)
            {
                continue;
            }
            if let Ok(items) = parser.scan_projected(&scan_opts, false) {
                for info in items {
                    let cid = derive_corral_id(&info.source, &info.id);
                    let suffix = cid.split(':').nth(1).unwrap_or("");
                    let hit = cid.eq_ignore_ascii_case(trimmed)
                        || (!norm_cid.is_empty() && cid.eq_ignore_ascii_case(&norm_cid))
                        || (!suffix.is_empty() && suffix.eq_ignore_ascii_case(trimmed))
                        || equivalent_session_refs(trimmed, &info.key());
                    if hit {
                        matches.push(info);
                    }
                }
            }
        }
        if !matches.is_empty() {
            break;
        }
    }
    if matches.len() == 1 {
        return Ok(matches.into_iter().next().unwrap());
    }
    if matches.len() > 1 {
        return Err(CliError::usage(format!(
            "ambiguous session reference '{trimmed}' matched {} sessions",
            matches.len()
        )));
    }

    match primary {
        Ok(info) => Err(CliError::usage(format!(
            "runtime '{}' is dormant and not supported",
            info.source
        ))),
        Err(e) => Err(e.into()),
    }
}

fn scan_snapshot_with_hidden(
    cfg: &ScanConfig,
    include_hidden: bool,
    hidden_keys: &HashSet<String>,
) -> SidebarSnapshot {
    let mut snap = scan_sidebar_snapshot(cfg);
    if !include_hidden || hidden_keys.is_empty() {
        return snap;
    }
    let existing: HashSet<String> = snap.sessions.values().flatten().map(|s| s.key()).collect();
    let opts = ScanOptions {
        limit: cfg.limit_per_runtime,
        include_missing_cwd: cfg.include_missing_cwd,
        home: cfg.home.clone(),
    };
    let mut hidden_infos = Vec::new();
    for parser in seshkit_core::parsers::registered_parsers() {
        let rt_id = parser.id();
        if !ACTIVE_RUNTIMES.contains(&rt_id) {
            continue;
        }
        if let Some(ref allow) = cfg.runtimes_filter {
            if !allow.iter().any(|r| r == rt_id) {
                continue;
            }
        }
        if let Ok(items) = parser.scan_projected(&opts, false) {
            for info in items {
                let key = info.key();
                let cid = derive_corral_id(&info.source, &info.id);
                if existing.contains(&key) {
                    continue;
                }
                if hidden_keys.contains(&key)
                    || hidden_keys.contains(&info.id)
                    || (!cid.is_empty() && hidden_keys.contains(&cid))
                {
                    hidden_infos.push(info);
                }
            }
        }
    }
    if !hidden_infos.is_empty() {
        seshkit_core::liveness::apply(&mut hidden_infos, &cfg.home);
        let titles = load_titles(&cfg.titles_path);
        for info in hidden_infos {
            let key = info.key();
            let row = SnapshotSession::from_seshkit(info, None, None)
                .with_generated_title(titles.get(&key).map(String::as_str));
            snap.sessions
                .entry(row.source.clone())
                .or_default()
                .push(row);
        }
    }
    snap
}

fn load_hidden_db_keys() -> HashSet<String> {
    let mut keys = HashSet::new();
    let db = hidden_sessions_db_path();
    if !db.is_file() {
        return keys;
    }
    let Ok(conn) = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return keys;
    };
    let Ok(mut stmt) =
        conn.prepare("SELECT session_key, keepalive_name, raw_id FROM hidden_sessions")
    else {
        return keys;
    };
    if let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    }) {
        for (sk, ka, rid) in rows.flatten() {
            if !sk.is_empty() {
                keys.insert(sk);
            }
            if let Some(k) = ka.filter(|s| !s.is_empty()) {
                keys.insert(k);
            }
            if let Some(id) = rid.filter(|s| !s.is_empty()) {
                keys.insert(id);
            }
        }
    }
    keys
}

fn is_session_hidden(
    s: &SnapshotSession,
    hide_prefixes: &[String],
    hidden_keys: &HashSet<String>,
) -> bool {
    if !hidden_keys.is_empty() {
        let key = s.key();
        let cid = derive_corral_id(&s.source, &s.id);
        if hidden_keys.contains(&key)
            || hidden_keys.contains(&s.id)
            || (!cid.is_empty() && hidden_keys.contains(&cid))
            || s.keepalive_name
                .as_deref()
                .is_some_and(|k| hidden_keys.contains(k))
        {
            return true;
        }
    }
    if hide_prefixes.is_empty() {
        return false;
    }
    is_hidden_session(&s.display_title(), hide_prefixes)
        || is_hidden_session(&s.first_user_msg, hide_prefixes)
}

fn session_to_json(
    s: &SnapshotSession,
    att_row: Option<&AttentionRow>,
    run: Option<&DelegatedRunInfo>,
    now: f64,
) -> Value {
    let key = s.key();
    let cid = derive_corral_id(&s.source, &s.id);
    let link = session_link(&s.source, &s.id);
    let preferred_ref = if cid.is_empty() {
        key.clone()
    } else {
        cid.clone()
    };
    let resolved = resolve_session_attention(s, att_row, run, now);
    let active_run = run.filter(|r| r.is_actively_executing());
    let resume_command =
        build_resume_argv(&s.source, &s.id, &s.path, &s.cwd).map(|argv| format_shell_argv(&argv));
    let (initiated_by, _sender, _confidence, origin_evidence) =
        infer_origin_from_text(&s.first_user_msg, active_run);
    json!({
        "ref": preferred_ref,
        "key": key,
        "corral_id": cid,
        "link": link,
        "id": s.id,
        "short_id": s.short_id,
        "runtime": s.source,
        "title": s.display_title(),
        "status": normalize_status_enum(&s.status_tag),
        "status_tag": s.status_tag,
        "completion_id": s.completion_id,
        "terminal_error_kind": s.terminal_error_kind,
        "terminal_error_retryable": s.terminal_error_retryable,
        "attention": resolved.attention,
        "marker": resolved.marker,
        "needs_attention": resolved.needs_attention,
        "live": s.live,
        "keepalive": s.keepalive_name.is_some(),
        "keepalive_name": s.keepalive_name,
        "control": session_control_mode(s),
        "mtime": s.effective_mtime(),
        "file_mtime": s.file_mtime,
        "time": s.display_time,
        "display_time": s.display_time,
        "cwd": s.cwd,
        "cwd_display": s.cwd_display,
        "history_path": s.path,
        "size_kb": (s.size_kb * 10.0).round() / 10.0,
        "pid": s.pid,
        "loop_count": s.loop_count,
        "viewed_at": s.viewed_at,
        "resumable": resume_command.is_some(),
        "resume_command": resume_command,
        "first_user_msg": truncate_chars(&s.first_user_msg, 300),
        "last_user": truncate_chars(&s.last_user_msg, 120),
        "last_agent": truncate_chars(&s.last_agent_msg, 120),
        "last_msg_role": s.last_msg_role,
        "initiated_by": initiated_by,
        "origin": {
            "initiated_by": initiated_by,
            "evidence": origin_evidence,
        },
        "delegated_run": active_run,
    })
}

fn to_session_info(s: &SnapshotSession) -> SessionInfo {
    SessionInfo {
        source: s.source.clone(),
        id: s.id.clone(),
        short_id: s.short_id.clone(),
        path: s.path.clone(),
        cwd: s.cwd.clone(),
        cwd_display: s.cwd_display.clone(),
        mtime: s.mtime,
        display_time: s.display_time.clone(),
        time_source: s.time_source.clone(),
        event_time: s.event_time,
        file_mtime: s.file_mtime,
        size_bytes: s.size_bytes,
        size_kb: s.size_kb,
        native_title: s.native_title.clone(),
        fallback_title: s.fallback_title.clone(),
        status_tag: s.status_tag.clone(),
        completion_id: s.completion_id.clone(),
        terminal_error_kind: s.terminal_error_kind.clone(),
        terminal_error_retryable: s.terminal_error_retryable,
        superseded_by: s.superseded_by.clone(),
        live: s.live,
        pid: s.pid,
        pid_started_at: s.pid_started_at,
        first_user_msg: s.first_user_msg.clone(),
        last_user_msg: s.last_user_msg.clone(),
        last_agent_msg: s.last_agent_msg.clone(),
        last_msg_role: s.last_msg_role.clone(),
        loop_count: s.loop_count,
    }
}

fn recent_edited_files_for_session(s: &SnapshotSession) -> Vec<String> {
    let info = to_session_info(s);
    let Ok(events) = load_events(&info) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for ev in events.iter().rev().take(60) {
        if ev.event_type == "tool_call" {
            let name = ev.name.as_deref().unwrap_or("").to_lowercase();
            if name.contains("edit")
                || name.contains("write")
                || name.contains("patch")
                || name.contains("replace")
                || name.contains("create")
            {
                if let Some(ref input) = ev.input {
                    for key in ["file_path", "path", "target_file", "filename"] {
                        if let Some(p) = input.get(key).and_then(|v| v.as_str()) {
                            let short = p.rsplit('/').next().unwrap_or(p).to_string();
                            if !short.is_empty() && !files.contains(&short) {
                                files.push(short);
                                if files.len() >= 8 {
                                    return files;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    files
}

pub(crate) fn peer_state(
    s: &SnapshotSession,
    att_row: Option<&AttentionRow>,
    run: Option<&DelegatedRunInfo>,
    now: f64,
) -> &'static str {
    let resolved = resolve_session_attention(s, att_row, run, now);
    match resolved.attention {
        "working" => "working",
        "waiting" => "waiting",
        _ => "idle",
    }
}

fn detect_self_ref() -> Option<String> {
    let rt = corral_core::paths::corral_env("RUNTIME").or_else(|| {
        for (r, var) in [
            ("claude", "CLAUDE_CODE_SESSION_ID"),
            ("codex", "CODEX_THREAD_ID"),
            ("opencode", "OPENCODE_SESSION_ID"),
            ("pi", "PI_SESSION_ID"),
            ("antigravity", "ANTIGRAVITY_CONVERSATION_ID"),
        ] {
            if std::env::var(var).is_ok_and(|v| !v.trim().is_empty()) {
                return Some(r.to_string());
            }
        }
        None
    })?;
    let sid = corral_core::paths::corral_env("SESSION_ID").or_else(|| {
        let var = match rt.as_str() {
            "claude" => "CLAUDE_CODE_SESSION_ID",
            "codex" => "CODEX_THREAD_ID",
            "opencode" => "OPENCODE_SESSION_ID",
            "pi" => "PI_SESSION_ID",
            "antigravity" => "ANTIGRAVITY_CONVERSATION_ID",
            _ => return None,
        };
        std::env::var(var).ok().filter(|v| !v.trim().is_empty())
    })?;
    let cid = derive_corral_id(&rt, &sid);
    if cid.is_empty() {
        Some(format!("{rt}:{sid}"))
    } else {
        Some(cid)
    }
}

fn same_project_dir(session_cwd: &str, here: &Path) -> bool {
    if session_cwd.trim().is_empty() {
        return false;
    }
    let sc = Path::new(session_cwd)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(session_cwd));
    let hc = here.canonicalize().unwrap_or_else(|_| here.to_path_buf());
    sc == hc || sc.starts_with(&hc) || hc.starts_with(&sc)
}

fn installed_runtime_filter(requested: Option<&str>) -> Vec<String> {
    let installed = detect_installed_runtimes();
    installed_runtime_ids(&installed)
        .filter(|rt| requested.is_none_or(|list| list.split(',').any(|word| word.trim() == *rt)))
        .map(str::to_string)
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_peers(
    project: Option<String>,
    active: bool,
    runtime: Option<String>,
    files_all: bool,
    recent_hours: Option<f64>,
    limit: usize,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["tsv", "text"])?;
    let runtimes_filter = Some(installed_runtime_filter(runtime.as_deref()));
    let cfg = ScanConfig {
        limit_per_runtime: limit.max(200),
        runtimes_filter,
        ..Default::default()
    };
    let hidden_keys = load_hidden_db_keys();
    let snap = scan_sidebar_snapshot(&cfg);
    let active_runs = load_active_runs();
    let attention_map = load_attention_map(&attention_db_path());
    let hide_prefixes = session_hide_prefixes();
    let now = now_unix();
    let cutoff = recent_hours.map(|h| now - h.max(0.0) * 3600.0);
    let self_ref = detect_self_ref();
    let here = std::env::current_dir().unwrap_or_else(|_| home_dir());

    let mut rows: Vec<&SnapshotSession> = snap
        .sessions
        .values()
        .flatten()
        .filter(|s| !is_session_hidden(s, &hide_prefixes, &hidden_keys))
        .filter(|s| {
            let key = s.key();
            let cid = derive_corral_id(&s.source, &s.id);
            if let Some(ref me) = self_ref {
                if me == &key || (!cid.is_empty() && me == &cid) {
                    return false;
                }
            }
            let short_key = format!("{}:{}", s.source, s.short_id);
            let run = active_runs
                .get(&key)
                .or_else(|| active_runs.get(&short_key));
            let has_active_run = run.is_some_and(|r| r.is_actively_executing());
            if active {
                // `--active` means genuinely working or waiting (not merely idle hosted panes).
                let att_row = lookup_attention_row(&attention_map, s);
                let state = peer_state(s, att_row, run, now);
                state != "idle" || has_active_run
            } else if let Some(cut) = cutoff {
                s.live || s.keepalive_name.is_some() || has_active_run || s.effective_mtime() >= cut
            } else {
                s.live
                    || s.keepalive_name.is_some()
                    || has_active_run
                    || (now - s.effective_mtime()) <= 86400.0
            }
        })
        .filter(|s| {
            project
                .as_deref()
                .is_none_or(|p| matches_project(&s.cwd, p))
        })
        .collect();

    rows.sort_by(|a, b| {
        let a_same = same_project_dir(&a.cwd, &here);
        let b_same = same_project_dir(&b.cwd, &here);
        b_same
            .cmp(&a_same)
            .then_with(|| b.live.cmp(&a.live))
            .then_with(|| b.effective_mtime().total_cmp(&a.effective_mtime()))
    });
    rows.truncate(limit);

    let mut peers = Vec::with_capacity(rows.len());
    for s in rows {
        let key = s.key();
        let preferred_ref = preferred_session_ref(&s.source, &s.id, &key);
        let short_key = format!("{}:{}", s.source, s.short_id);
        let run = active_runs
            .get(&key)
            .or_else(|| active_runs.get(&short_key));
        let att_row = lookup_attention_row(&attention_map, s);
        let state = peer_state(s, att_row, run, now);
        let control = session_control_mode(s);
        let reachable = control != "external";
        let files = if files_all || state != "idle" || s.live || s.keepalive_name.is_some() {
            recent_edited_files_for_session(s)
        } else {
            Vec::new()
        };
        let link = session_link(&s.source, &s.id);
        peers.push(json!({
            "ref": preferred_ref,
            "link": link,
            "state": state,
            "reachable": reachable,
            "control": control,
            "same_project": same_project_dir(&s.cwd, &here),
            "project": s.cwd_display,
            "title": s.display_title(),
            "updated": s.display_time,
            "files": files,
            "delegated_run": run.filter(|r| r.is_actively_executing()),
        }));
    }

    let next_commands = vec![
        "corral show <ref> -n 12 --compact".to_string(),
        "corral send <ref> --prompt-file <file> --on-busy queue".to_string(),
    ];

    match fmt {
        OutFmt::Json => {
            let env = ok_envelope(
                json!({
                    "self": self_ref,
                    "peers": peers,
                    "count": peers.len(),
                    "active_only": active,
                    "project": project,
                    "next_commands": next_commands,
                }),
                None,
            );
            print_json(&env, compact);
        }
        OutFmt::Tsv => {
            println!("ref\tstate\tsame_project\tproject\ttitle\tfiles\tlink");
            for p in &peers {
                let files = p["files"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str())
                            .take(5)
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .unwrap_or_default();
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    tsv_cell(p["ref"].as_str().unwrap_or("")),
                    tsv_cell(p["state"].as_str().unwrap_or("")),
                    p["same_project"].as_bool().unwrap_or(false),
                    tsv_cell(p["project"].as_str().unwrap_or("")),
                    truncate_chars(p["title"].as_str().unwrap_or(""), 72),
                    truncate_chars(&files, 100),
                    tsv_cell(p["link"].as_str().unwrap_or("")),
                );
            }
            println!("# returned={} potentially_limited=false", peers.len());
        }
        OutFmt::Text | OutFmt::Jsonl => {
            if peers.is_empty() {
                println!("No active peers found.");
            } else {
                let is_tty = std::io::stdout().is_terminal();
                for p in &peers {
                    let reach = if p["reachable"].as_bool().unwrap_or(false) {
                        "reachable"
                    } else {
                        "external"
                    };
                    let files = p["files"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str())
                                .take(5)
                                .collect::<Vec<_>>()
                                .join(",")
                        })
                        .unwrap_or_default();
                    let suffix = if files.is_empty() {
                        String::new()
                    } else {
                        format!("  files={files}")
                    };
                    let raw_ref = p["ref"].as_str().unwrap_or("");
                    let padded_ref = format!("{raw_ref:<36}");
                    let rendered_ref =
                        osc8_hyperlink(&padded_ref, p["link"].as_str().unwrap_or(""), is_tty);
                    println!(
                        "{}  {:<7}  {:<9}  {:<24}  {}{}",
                        rendered_ref,
                        p["state"].as_str().unwrap_or(""),
                        reach,
                        truncate_chars(p["project"].as_str().unwrap_or(""), 24),
                        truncate_chars(p["title"].as_str().unwrap_or(""), 60),
                        suffix,
                    );
                }
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_list(
    runtime: Option<String>,
    project: Option<String>,
    cwd_filter: Option<String>,
    status_filter: Option<String>,
    since: Option<String>,
    until: Option<String>,
    top: Option<usize>,
    limit: usize,
    live_only: bool,
    keepalive_only: bool,
    include_hidden: bool,
    _fresh: bool,
    out: Option<PathBuf>,
    format: Option<String>,
    as_json: bool,
    compact: bool,
    fields: Option<String>,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["tsv", "text"])?;
    let field_list = parse_fields_arg(fields.as_deref());
    check_fields(field_list.as_deref(), SESSION_FIELD_NAMES)?;
    if let Some(ref st) = status_filter {
        if !matches!(st.as_str(), "done" | "pending" | "aborted" | "unknown") {
            return Err(CliError::usage(format!(
                "invalid --status {st:?} (choose from: done, pending, aborted, unknown)"
            )));
        }
    }

    let since_ts = parse_bound(since.as_deref(), false)?;
    let until_ts = parse_bound(until.as_deref(), true)?;
    if let (Some(lo), Some(hi)) = (since_ts, until_ts) {
        if lo > hi {
            return Err(CliError::usage("--since is later than --until"));
        }
    }
    let runtimes_filter = Some(installed_runtime_filter(runtime.as_deref()));
    let scan_depth = limit.max(top.unwrap_or(20));
    let cfg = ScanConfig {
        limit_per_runtime: scan_depth,
        runtimes_filter,
        ..Default::default()
    };
    let hidden_keys = load_hidden_db_keys();
    let snap = scan_snapshot_with_hidden(&cfg, include_hidden, &hidden_keys);
    let active_runs = load_active_runs();
    let attention_map = load_attention_map(&attention_db_path());
    let hide_prefixes = session_hide_prefixes();
    let now = now_unix();

    let mut truncated_runtimes = Vec::new();
    for (rt, list) in &snap.sessions {
        if list.len() >= scan_depth {
            truncated_runtimes.push(rt.clone());
        }
    }

    let scanned = snap.total_sessions();
    let mut hidden_count = 0usize;
    let mut rows: Vec<&SnapshotSession> = Vec::new();
    for s in snap.sessions.values().flatten() {
        if !include_hidden && is_session_hidden(s, &hide_prefixes, &hidden_keys) {
            hidden_count += 1;
            continue;
        }
        if live_only && !(s.live || s.keepalive_name.is_some()) {
            continue;
        }
        if keepalive_only && s.keepalive_name.is_none() {
            continue;
        }
        if since_ts.is_some_and(|lo| s.effective_mtime() < lo) {
            continue;
        }
        if until_ts.is_some_and(|hi| s.effective_mtime() > hi) {
            continue;
        }
        if let Some(ref st) = status_filter {
            if normalize_status_enum(&s.status_tag) != st.as_str() {
                continue;
            }
        }
        if let Some(ref cw) = cwd_filter {
            if !s.cwd.to_lowercase().contains(&cw.to_lowercase()) {
                continue;
            }
        }
        if project
            .as_deref()
            .is_some_and(|p| !matches_project(&s.cwd, p))
        {
            continue;
        }
        rows.push(s);
    }

    rows.sort_by(|a, b| {
        b.effective_mtime()
            .total_cmp(&a.effective_mtime())
            .then_with(|| a.id.cmp(&b.id))
    });
    let matched = rows.len();
    let max_out = top.unwrap_or(limit);
    let potentially_limited = !truncated_runtimes.is_empty() || matched > max_out;
    rows.truncate(max_out);

    let default_list_fields: Vec<String> = DEFAULT_LIST_FIELDS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let items: Vec<Value> = rows
        .iter()
        .map(|s| {
            let key = s.key();
            let short_key = format!("{}:{}", s.source, s.short_id);
            let run = active_runs
                .get(&key)
                .or_else(|| active_runs.get(&short_key));
            let obj = session_to_json(s, lookup_attention_row(&attention_map, s), run, now);
            if field_list.is_some() || compact {
                project_fields(obj, field_list.as_deref(), compact)
            } else {
                project_fields(obj, Some(&default_list_fields), false)
            }
        })
        .collect();

    let data = json!({
        "sessions": items,
        "count": items.len(),
        "scan_limit": limit,
        "top": top,
        "scanned": scanned,
        "matched": matched,
        "returned": items.len(),
        "hidden_sessions": hidden_count,
        "potentially_limited": potentially_limited,
        "truncated_runtimes": truncated_runtimes,
    });

    if let Some(ref out_raw) = out {
        let out_path = resolve_out_path(out_raw)?;
        let env = ok_envelope(data.clone(), None);
        let bytes = if compact {
            serde_json::to_vec(&env).map_err(|e| CliError::usage(e.to_string()))?
        } else {
            serde_json::to_vec_pretty(&env).map_err(|e| CliError::usage(e.to_string()))?
        };
        std::fs::write(&out_path, &bytes)
            .map_err(|e| CliError::usage(format!("failed writing {}: {e}", out_path.display())))?;
        let summary = json!({
            "count": items.len(),
            "scanned": scanned,
            "matched": matched,
            "returned": items.len(),
            "potentially_limited": potentially_limited,
            "truncated_runtimes": truncated_runtimes,
            "hidden_sessions": hidden_count,
            "output_path": out_path,
            "output_bytes": bytes.len(),
            "sessions_omitted": true,
        });
        print_json(&ok_envelope(summary, None), compact);
        return Ok(());
    }

    match fmt {
        OutFmt::Json => {
            print_json(&ok_envelope(data, None), compact);
        }
        OutFmt::Tsv => {
            println!("ref\tlive\tupdated\tproject\ttitle\tlink");
            for s in &rows {
                let r = preferred_session_ref(&s.source, &s.id, &s.key());
                let link = session_link(&s.source, &s.id);
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    tsv_cell(&r),
                    s.live,
                    tsv_cell(&s.display_time),
                    tsv_cell(&s.cwd_display),
                    truncate_chars(&s.display_title(), 90),
                    tsv_cell(&link),
                );
            }
            println!(
                "# returned={} potentially_limited={}",
                rows.len(),
                potentially_limited
            );
        }
        OutFmt::Text | OutFmt::Jsonl => {
            let is_tty = std::io::stdout().is_terminal();
            for s in &rows {
                let key = s.key();
                let link = session_link(&s.source, &s.id);
                let live_mark = if s.keepalive_name.is_some() {
                    "●"
                } else if s.live {
                    "○"
                } else {
                    " "
                };
                let a2a = active_runs
                    .get(&key)
                    .map(|r| format!(" [{}]", r.badge_label()))
                    .unwrap_or_default();
                let ident = format!("{:<11} {:<8}", s.source, s.short_id);
                let rendered_ident = osc8_hyperlink(&ident, &link, is_tty);
                println!(
                    "{live_mark} {} {:<24} {}{a2a}",
                    rendered_ident,
                    truncate_chars(&s.cwd_display, 24),
                    truncate_chars(&s.display_title(), 80),
                );
            }
        }
    }
    Ok(())
}

fn find_snippet_in_text(text: &str, kws: &[String]) -> Option<String> {
    let lower = text.to_lowercase();
    for kw in kws {
        if let Some(idx) = lower.find(kw) {
            let start = idx.saturating_sub(40);
            let end = (idx + kw.len() + 80).min(text.len());
            let s_char = text
                .char_indices()
                .map(|(i, _)| i)
                .find(|&i| i >= start)
                .unwrap_or(0);
            let e_char = text
                .char_indices()
                .map(|(i, _)| i)
                .rev()
                .find(|&i| i <= end)
                .unwrap_or(text.len());
            if s_char < e_char {
                return Some(truncate_chars(&text[s_char..e_char], 140));
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_search(
    keywords: Vec<String>,
    any: bool,
    deep: bool,
    scope: Option<String>,
    runtime: Option<String>,
    project: Option<String>,
    since: Option<String>,
    until: Option<String>,
    top: Option<usize>,
    limit: usize,
    live_only: bool,
    keepalive_only: bool,
    include_hidden: bool,
    _fresh: bool,
    out: Option<PathBuf>,
    format: Option<String>,
    as_json: bool,
    compact: bool,
    fields: Option<String>,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["tsv", "text"])?;
    let field_list = parse_fields_arg(fields.as_deref());
    let mut valid_search_fields: Vec<&str> = SESSION_FIELD_NAMES.to_vec();
    valid_search_fields.extend_from_slice(SEARCH_EXTRA_FIELDS);
    check_fields(field_list.as_deref(), &valid_search_fields)?;

    let scope_mode = scope.as_deref().unwrap_or("conversation");
    if !matches!(scope_mode, "conversation" | "messages" | "activity" | "all") {
        return Err(CliError::usage(format!(
            "invalid --scope {scope_mode:?} (choose from: conversation, activity)"
        )));
    }
    if matches!(scope_mode, "activity" | "all") && !deep {
        return Err(CliError::usage("--scope activity requires --deep"));
    }

    let kws: Vec<String> = keywords
        .iter()
        .map(|k| k.trim().to_lowercase())
        .filter(|k| !k.is_empty())
        .collect();
    if kws.is_empty() {
        return Err(CliError::usage("at least one search keyword is required"));
    }

    let since_ts = parse_bound(since.as_deref(), false)?;
    let until_ts = parse_bound(until.as_deref(), true)?;
    if let (Some(lo), Some(hi)) = (since_ts, until_ts) {
        if lo > hi {
            return Err(CliError::usage("--since is later than --until"));
        }
    }
    let runtimes_filter = Some(installed_runtime_filter(runtime.as_deref()));
    let scan_depth = limit.max(top.unwrap_or(20));
    let cfg = ScanConfig {
        limit_per_runtime: scan_depth,
        runtimes_filter,
        ..Default::default()
    };
    let hidden_keys = load_hidden_db_keys();
    let snap = scan_snapshot_with_hidden(&cfg, include_hidden, &hidden_keys);
    let active_runs = load_active_runs();
    let attention_map = load_attention_map(&attention_db_path());
    let hide_prefixes = session_hide_prefixes();
    let now = now_unix();

    let mut truncated_runtimes = Vec::new();
    for (rt, list) in &snap.sessions {
        if list.len() >= scan_depth {
            truncated_runtimes.push(rt.clone());
        }
    }
    let scanned = snap.total_sessions();

    let mut hidden_count = 0usize;
    let mut candidates: Vec<&SnapshotSession> = Vec::new();
    for s in snap.sessions.values().flatten() {
        if !include_hidden && is_session_hidden(s, &hide_prefixes, &hidden_keys) {
            hidden_count += 1;
            continue;
        }
        if live_only && !(s.live || s.keepalive_name.is_some()) {
            continue;
        }
        if keepalive_only && s.keepalive_name.is_none() {
            continue;
        }
        if since_ts.is_some_and(|lo| s.effective_mtime() < lo) {
            continue;
        }
        if until_ts.is_some_and(|hi| s.effective_mtime() > hi) {
            continue;
        }
        if project
            .as_deref()
            .is_some_and(|p| !matches_project(&s.cwd, p))
        {
            continue;
        }
        candidates.push(s);
    }

    struct SearchHit<'a> {
        session: &'a SnapshotSession,
        score: i32,
        matched_fields: Vec<String>,
        matched_via: &'static str,
        snippet: Option<String>,
    }

    let mut history_read_failures: Vec<Value> = Vec::new();
    let mut failed_runtimes: BTreeMap<String, String> = BTreeMap::new();
    let mut hits: Vec<SearchHit<'_>> = Vec::new();

    for s in candidates {
        let cid = derive_corral_id(&s.source, &s.id);
        let haystack_parts: Vec<(&'static str, String, i32)> = vec![
            ("title", s.display_title().to_lowercase(), 120),
            ("cwd", s.cwd.to_lowercase(), 70),
            ("id", s.id.to_lowercase(), 60),
            ("corral_id", cid.to_lowercase(), 60),
            ("first_user", s.first_user_msg.to_lowercase(), 45),
            ("last_user", s.last_user_msg.to_lowercase(), 40),
            ("last_agent", s.last_agent_msg.to_lowercase(), 35),
        ];

        let check_parts = |parts: &[(&'static str, String, i32)]| -> Option<(i32, Vec<String>)> {
            let mut matched_fields = Vec::new();
            let mut total_score = 0i32;
            let mut kw_hits = 0usize;
            for kw in &kws {
                let mut kw_matched = false;
                for (name, text, weight) in parts {
                    if text.contains(kw) {
                        kw_matched = true;
                        total_score += *weight;
                        if !matched_fields.iter().any(|f| f == name) {
                            matched_fields.push((*name).to_string());
                        }
                    }
                }
                if kw_matched {
                    kw_hits += 1;
                }
            }
            let ok = if any {
                kw_hits > 0
            } else {
                kw_hits == kws.len()
            };
            ok.then_some((total_score, matched_fields))
        };

        if let Some((score, mfields)) = check_parts(&haystack_parts) {
            hits.push(SearchHit {
                session: s,
                score,
                matched_fields: mfields,
                matched_via: "quick",
                snippet: None,
            });
            continue;
        }

        if deep && !s.path.is_empty() {
            let info = to_session_info(s);
            if scope_mode == "activity" || scope_mode == "all" {
                match load_events(&info) {
                    Ok(events) => {
                        let mut buf = String::new();
                        for ev in &events {
                            if let Some(ref t) = ev.text {
                                buf.push_str(t);
                                buf.push('\n');
                            }
                            if let Some(ref tn) = ev.name {
                                buf.push_str(tn);
                                buf.push('\n');
                            }
                            if let Some(ref ti) = ev.input {
                                buf.push_str(&ti.to_string());
                                buf.push('\n');
                            }
                            if let Some(ref to) = ev.output {
                                match to.as_str() {
                                    Some(s) => buf.push_str(s),
                                    None => buf.push_str(&to.to_string()),
                                }
                                buf.push('\n');
                            }
                            if buf.len() > 256_000 {
                                break;
                            }
                        }
                        let mut deep_parts = haystack_parts;
                        deep_parts.push(("activity", buf.to_lowercase(), 25));
                        if let Some((score, mfields)) = check_parts(&deep_parts) {
                            let snippet = find_snippet_in_text(&buf, &kws);
                            hits.push(SearchHit {
                                session: s,
                                score,
                                matched_fields: mfields,
                                matched_via: "deep",
                                snippet,
                            });
                        }
                    }
                    Err(e) => {
                        history_read_failures.push(json!({
                            "session_ref": s.key(),
                            "scope": "activity",
                            "error": e.to_string(),
                        }));
                        failed_runtimes.entry(s.source.clone()).or_insert_with(|| {
                            "One or more native histories could not be read.".into()
                        });
                    }
                }
            } else {
                match read_history(&info.source, &info.id, &info.path, false) {
                    Ok(msgs) => {
                        let mut buf = String::new();
                        for m in &msgs {
                            buf.push_str(&m.text);
                            buf.push('\n');
                            if buf.len() > 256_000 {
                                break;
                            }
                        }
                        let mut deep_parts = haystack_parts;
                        deep_parts.push(("conversation", buf.to_lowercase(), 25));
                        if let Some((score, mfields)) = check_parts(&deep_parts) {
                            let snippet = msgs
                                .iter()
                                .find_map(|m| find_snippet_in_text(&m.text, &kws));
                            hits.push(SearchHit {
                                session: s,
                                score,
                                matched_fields: mfields,
                                matched_via: "deep",
                                snippet,
                            });
                        }
                    }
                    Err(e) => {
                        history_read_failures.push(json!({
                            "session_ref": s.key(),
                            "scope": "conversation",
                            "error": e.to_string(),
                        }));
                        failed_runtimes.entry(s.source.clone()).or_insert_with(|| {
                            "One or more native histories could not be read.".into()
                        });
                    }
                }
            }
        }
    }

    hits.sort_by(|a, b| {
        b.score.cmp(&a.score).then_with(|| {
            b.session
                .effective_mtime()
                .total_cmp(&a.session.effective_mtime())
        })
    });
    let matched = hits.len();
    let max_out = top.unwrap_or(limit);
    let potentially_limited =
        !truncated_runtimes.is_empty() || matched > max_out || !history_read_failures.is_empty();
    hits.truncate(max_out);

    let default_list_fields: Vec<String> = DEFAULT_LIST_FIELDS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let items: Vec<Value> = hits
        .iter()
        .map(|h| {
            let s = h.session;
            let key = s.key();
            let short_key = format!("{}:{}", s.source, s.short_id);
            let run = active_runs
                .get(&key)
                .or_else(|| active_runs.get(&short_key));
            let mut obj = session_to_json(s, lookup_attention_row(&attention_map, s), run, now);
            if let Some(m) = obj.as_object_mut() {
                m.insert("score".into(), json!(h.score));
                m.insert("matched_fields".into(), json!(h.matched_fields));
                m.insert("matched_via".into(), json!(h.matched_via));
                if let Some(ref snip) = h.snippet {
                    m.insert("snippet".into(), json!(snip));
                }
            }
            if field_list.is_some() || compact {
                project_fields(obj, field_list.as_deref(), compact)
            } else {
                project_fields(obj, Some(&default_list_fields), false)
            }
        })
        .collect();

    let mut next_commands: Vec<String> = Vec::new();
    if matched == 0 {
        let joined = keywords.join(" ");
        if !any && kws.len() > 1 {
            next_commands.push(format!("corral search {joined} --any --format tsv"));
        }
        if !deep {
            next_commands.push(format!(
                "corral search {joined} --deep --scope activity --format tsv"
            ));
        }
        if potentially_limited {
            next_commands.push(format!(
                "corral search {joined} --limit {} --format tsv",
                (limit * 2).max(200)
            ));
        }
    }

    let mut data_map = Map::new();
    data_map.insert("query".into(), json!(keywords));
    data_map.insert("match_mode".into(), json!(if any { "any" } else { "all" }));
    data_map.insert("deep".into(), json!(deep));
    data_map.insert("scope".into(), json!(scope_mode));
    data_map.insert("project".into(), json!(project));
    data_map.insert("sessions".into(), json!(items));
    data_map.insert("count".into(), json!(items.len()));
    data_map.insert("scan_limit".into(), json!(limit));
    data_map.insert("top".into(), json!(top));
    data_map.insert("scanned".into(), json!(scanned));
    data_map.insert("matched".into(), json!(matched));
    data_map.insert("returned".into(), json!(items.len()));
    data_map.insert("hidden_sessions".into(), json!(hidden_count));
    data_map.insert("potentially_limited".into(), json!(potentially_limited));
    data_map.insert("truncated_runtimes".into(), json!(truncated_runtimes));
    data_map.insert("history_read_failures".into(), json!(history_read_failures));
    data_map.insert("failed_runtimes".into(), json!(failed_runtimes));
    if !next_commands.is_empty() {
        data_map.insert("next_commands".into(), json!(next_commands));
    }
    let data = Value::Object(data_map);

    if let Some(ref out_raw) = out {
        let out_path = resolve_out_path(out_raw)?;
        let env = ok_envelope(data.clone(), None);
        let bytes = if compact {
            serde_json::to_vec(&env).map_err(|e| CliError::usage(e.to_string()))?
        } else {
            serde_json::to_vec_pretty(&env).map_err(|e| CliError::usage(e.to_string()))?
        };
        std::fs::write(&out_path, &bytes)
            .map_err(|e| CliError::usage(format!("failed writing {}: {e}", out_path.display())))?;
        let mut summary = data;
        if let Some(m) = summary.as_object_mut() {
            m.remove("sessions");
            m.remove("hits");
            m.insert("output_path".into(), json!(out_path));
            m.insert("output_bytes".into(), json!(bytes.len()));
            m.insert("sessions_omitted".into(), json!(true));
        }
        print_json(&ok_envelope(summary, None), compact);
        return Ok(());
    }

    match fmt {
        OutFmt::Json => {
            print_json(&ok_envelope(data, None), compact);
        }
        OutFmt::Tsv => {
            println!("ref\tupdated\tmatched_fields\tproject\ttitle\tlink");
            for h in &hits {
                let r = preferred_session_ref(&h.session.source, &h.session.id, &h.session.key());
                let link = session_link(&h.session.source, &h.session.id);
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    tsv_cell(&r),
                    tsv_cell(&h.session.display_time),
                    tsv_cell(&h.matched_fields.join(",")),
                    tsv_cell(&h.session.cwd_display),
                    truncate_chars(&h.session.display_title(), 90),
                    tsv_cell(&link),
                );
            }
            println!(
                "# returned={} potentially_limited={}",
                hits.len(),
                potentially_limited
            );
        }
        OutFmt::Text | OutFmt::Jsonl => {
            let is_tty = std::io::stdout().is_terminal();
            for h in &hits {
                let link = session_link(&h.session.source, &h.session.id);
                let ident = format!("{:<11} {:<8}", h.session.source, h.session.short_id);
                let rendered_ident = osc8_hyperlink(&ident, &link, is_tty);
                println!(
                    "{} [{}] {}",
                    rendered_ident,
                    h.matched_fields.join(","),
                    truncate_chars(&h.session.display_title(), 80)
                );
            }
            println!(
                "# returned={} potentially_limited={}",
                hits.len(),
                potentially_limited
            );
        }
    }
    Ok(())
}

fn format_msg_time(ts: Option<f64>) -> String {
    let Some(t) = ts.filter(|v| *v > 0.0) else {
        return String::new();
    };
    let secs = t as i64;
    if let Some(dt) = chrono::DateTime::from_timestamp(secs, 0) {
        let local: chrono::DateTime<chrono::Local> = dt.into();
        return local.format("%Y-%m-%d %H:%M:%S").to_string();
    }
    String::new()
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_show(
    session_ref: String,
    top: Option<usize>,
    full: bool,
    out: Option<PathBuf>,
    format: Option<String>,
    as_json: bool,
    compact: bool,
    fields: Option<String>,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["tsv", "text"])?;
    let field_list = parse_fields_arg(fields.as_deref());
    let mut valid_show_fields: Vec<&str> = SESSION_FIELD_NAMES.to_vec();
    valid_show_fields.extend_from_slice(SHOW_EXTRA_FIELDS);
    check_fields(field_list.as_deref(), &valid_show_fields)?;

    let opts = ScanOptions {
        limit: 500,
        include_missing_cwd: true,
        home: home_dir(),
    };
    let raw_info = resolve_session_ref(&session_ref, &opts)?;
    let mut live_infos = vec![raw_info];
    seshkit_core::liveness::apply(&mut live_infos, &home_dir());
    let info = live_infos.into_iter().next().unwrap();
    let titles = load_titles(&titles_path());
    let hosted = list_hosted_tmux_sessions();
    let active_runs = load_active_runs();
    let att_db = attention_db_path();
    let attention_map = load_attention_map(&att_db);
    let views_map = load_views_map(&att_db);
    let now = now_unix();
    let key = info.key();
    let short_key = format!("{}:{}", info.source, info.short_id);
    let cached_snap = SidebarSnapshot::read_from(&sidebar_snapshot_path()).ok();
    let keepalive = hosted
        .iter()
        .find(|h| {
            h.runtime == info.source
                && (h.ident == info.id || h.ident == info.short_id || info.id.starts_with(&h.ident))
        })
        .map(|h| h.tmux_name.clone())
        .or_else(|| {
            find_hosted_pane_via_claims_or_snapshot(
                &hosted,
                &info.source,
                &info.id,
                cached_snap.as_ref(),
            )
        });
    let snap_sess =
        SnapshotSession::from_seshkit(info.clone(), keepalive, views_map.get(&key).copied())
            .with_generated_title(titles.get(&key).map(String::as_str));

    let all_msgs = read_history(&info.source, &info.id, &info.path, false)?;
    let total_messages = all_msgs.len();
    let max_msgs = if full {
        total_messages
    } else {
        top.unwrap_or(20)
    };
    let start = total_messages.saturating_sub(max_msgs);
    let shown_msgs: Vec<Value> = all_msgs[start..]
        .iter()
        .map(|m| {
            let origin = classify_message_origin(m.role, &m.text);
            let text = if compact && !full && m.text.chars().count() > COMPACT_SHOW_MSG_MAX_CHARS {
                let cut: String = m.text.chars().take(COMPACT_SHOW_MSG_MAX_CHARS).collect();
                format!("{cut}… [truncated, use --full]")
            } else {
                m.text.clone()
            };
            let mut msg = json!({
                "role": m.role,
                "text": text,
                "time": format_msg_time(m.timestamp),
            });
            if !compact || origin != "human" {
                if let Some(map) = msg.as_object_mut() {
                    map.insert("origin".into(), json!(origin));
                }
            }
            msg
        })
        .collect();

    let run = active_runs
        .get(&key)
        .or_else(|| active_runs.get(&short_key));
    let mut base_obj = session_to_json(
        &snap_sess,
        lookup_attention_row(&attention_map, &snap_sess),
        run,
        now,
    );

    let first_raw = all_msgs
        .iter()
        .find(|m| m.role == "user")
        .map(|m| m.text.as_str())
        .unwrap_or(&snap_sess.first_user_msg);
    let (init_by, agent_id, confidence, evidence) =
        infer_origin_from_text(first_raw, run.filter(|r| r.is_actively_executing()));
    let session_origin = json!({
        "initiated_by": init_by,
        "agent_id": agent_id,
        "confidence": confidence,
        "evidence": evidence,
    });
    let control_obj = json!({
        "session_ref": key,
        "control": session_control_mode(&snap_sess),
        "version": format!("mtime:{:.3}", snap_sess.mtime),
        "keepalive_name": snap_sess.keepalive_name,
        "cwd": snap_sess.cwd,
    });

    if let Some(m) = base_obj.as_object_mut() {
        m.insert("messages".into(), json!(shown_msgs));
        m.insert("message_count_shown".into(), json!(shown_msgs.len()));
        m.insert("message_count_total".into(), json!(total_messages));
        m.insert("total_messages".into(), json!(total_messages));
        m.insert("returned_messages".into(), json!(shown_msgs.len()));
        m.insert("control".into(), control_obj);
        m.insert("session_origin".into(), session_origin);
    }

    if let Some(ref out_raw) = out {
        let out_path = resolve_out_path(out_raw)?;
        let env = ok_envelope(base_obj.clone(), None);
        let bytes = if compact {
            serde_json::to_vec(&env).map_err(|e| CliError::usage(e.to_string()))?
        } else {
            serde_json::to_vec_pretty(&env).map_err(|e| CliError::usage(e.to_string()))?
        };
        std::fs::write(&out_path, &bytes)
            .map_err(|e| CliError::usage(format!("failed writing {}: {e}", out_path.display())))?;
        let mut summary = project_fields(
            session_to_json(
                &snap_sess,
                lookup_attention_row(&attention_map, &snap_sess),
                run,
                now,
            ),
            field_list.as_deref(),
            compact,
        );
        if let Some(m) = summary.as_object_mut() {
            m.insert("output_path".into(), json!(out_path));
            m.insert("output_bytes".into(), json!(bytes.len()));
            m.insert("message_count_written".into(), json!(shown_msgs.len()));
            m.insert("message_count_total".into(), json!(total_messages));
            m.insert("messages_omitted".into(), json!(true));
        }
        print_json(&ok_envelope(summary, None), compact);
        return Ok(());
    }

    let projected = if field_list.is_some() {
        project_fields(base_obj, field_list.as_deref(), false)
    } else if compact {
        let compact_fields: Vec<String> = [
            "ref",
            "link",
            "title",
            "cwd_display",
            "status",
            "display_time",
            "message_count_shown",
            "message_count_total",
            "messages",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        project_fields(base_obj, Some(&compact_fields), false)
    } else {
        base_obj
    };

    match fmt {
        OutFmt::Json => {
            print_json(&ok_envelope(projected, None), compact);
        }
        OutFmt::Tsv => {
            println!("role\ttimestamp\ttext");
            for m in &all_msgs[start..] {
                println!(
                    "{}\t{}\t{}",
                    tsv_cell(m.role),
                    m.timestamp.map(|t| format!("{t:.0}")).unwrap_or_default(),
                    truncate_chars(&m.text, 240),
                );
            }
            println!(
                "# returned={} total={}",
                all_msgs.len() - start,
                total_messages
            );
        }
        OutFmt::Text | OutFmt::Jsonl => {
            let link = session_link(&snap_sess.source, &snap_sess.id);
            println!(
                "{} ({}) — {}",
                key,
                session_control_mode(&snap_sess),
                snap_sess.display_title()
            );
            if !link.is_empty() {
                println!("link: {link}");
            }
            for m in &all_msgs[start..] {
                println!("[{}] {}", m.role, truncate_chars(&m.text, 240));
            }
        }
    }
    Ok(())
}

fn truncate_json_value(val: &Value, max_chars: usize) -> Value {
    match val {
        Value::Null => Value::Null,
        Value::String(s) => {
            if s.chars().count() <= max_chars {
                Value::String(s.clone())
            } else {
                let mut out: String = s.chars().take(max_chars).collect();
                out.push('…');
                Value::String(out)
            }
        }
        other => {
            let serialized = serde_json::to_string(other).unwrap_or_default();
            if serialized.chars().count() <= max_chars {
                other.clone()
            } else {
                let mut out: String = serialized.chars().take(max_chars).collect();
                out.push('…');
                Value::String(out)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_share(
    session_ref: String,
    events_filter: Option<String>,
    grep: Option<String>,
    top: Option<usize>,
    max_chars: Option<usize>,
    out: Option<PathBuf>,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    if top == Some(0) {
        return Err(CliError::usage("--top/--tail must be a positive integer"));
    }
    if max_chars == Some(0) {
        return Err(CliError::usage("--max-chars must be a positive integer"));
    }
    let fmt = resolve_format(
        format.as_deref(),
        as_json,
        compact,
        &["jsonl", "tsv", "text"],
    )?;

    let opts = ScanOptions {
        limit: 500,
        include_missing_cwd: true,
        home: home_dir(),
    };
    let raw_info = resolve_session_ref(&session_ref, &opts)?;
    let mut live_infos = vec![raw_info];
    seshkit_core::liveness::apply(&mut live_infos, &home_dir());
    let info = live_infos.into_iter().next().unwrap();
    let titles = load_titles(&titles_path());
    let key = info.key();
    let snap_sess = SnapshotSession::from_seshkit(info.clone(), None, None)
        .with_generated_title(titles.get(&key).map(String::as_str));
    let title = snap_sess.display_title();

    let allowed_types: Option<Vec<String>> = if let Some(raw) = events_filter {
        let req: Vec<String> = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase)
            .collect();
        let unknown: Vec<&str> = req
            .iter()
            .map(String::as_str)
            .filter(|t| !SHARE_EVENT_TYPES.contains(t))
            .collect();
        if !unknown.is_empty() {
            return Err(CliError::usage(format!(
                "unknown event types: {} (valid: {})",
                unknown.join(", "),
                SHARE_EVENT_TYPES.join(", ")
            )));
        }
        Some(req)
    } else {
        None
    };

    let grep_lc = grep
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);

    let raw_events = load_events(&info)?;
    let total_events_raw = raw_events.len();
    let mut filtered: Vec<_> = raw_events
        .into_iter()
        .filter(|ev| {
            allowed_types
                .as_ref()
                .is_none_or(|types| types.iter().any(|t| t == ev.event_type))
        })
        .filter(|ev| {
            let Some(ref pat) = grep_lc else {
                return true;
            };
            ev.text
                .as_deref()
                .is_some_and(|t| t.to_lowercase().contains(pat))
                || ev
                    .name
                    .as_deref()
                    .is_some_and(|t| t.to_lowercase().contains(pat))
                || ev
                    .input
                    .as_ref()
                    .is_some_and(|v| v.to_string().to_lowercase().contains(pat))
                || ev
                    .output
                    .as_ref()
                    .is_some_and(|v| v.to_string().to_lowercase().contains(pat))
        })
        .collect();

    if let Some(n) = top {
        let start = filtered.len().saturating_sub(n);
        filtered = filtered.split_off(start);
    }

    let effective_max_chars = max_chars.or(if compact {
        Some(COMPACT_SHARE_EVENT_MAX_CHARS)
    } else {
        None
    });
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let event_json: Vec<Value> = filtered
        .iter()
        .enumerate()
        .map(|(idx, ev)| {
            *counts.entry(ev.event_type.to_string()).or_insert(0) += 1;
            let text_val = ev.text.as_deref().map(|t| {
                if let Some(mc) = effective_max_chars {
                    truncate_chars(t, mc)
                } else {
                    t.to_string()
                }
            });
            let input_val = ev.input.as_ref().map(|v| {
                if let Some(mc) = effective_max_chars {
                    truncate_json_value(v, mc)
                } else {
                    v.clone()
                }
            });
            let output_val = ev.output.as_ref().map(|v| {
                if let Some(mc) = effective_max_chars {
                    truncate_json_value(v, mc)
                } else {
                    v.clone()
                }
            });
            json!({
                "id": ev.id.clone().unwrap_or_else(|| format!("ev_{idx}")),
                "type": ev.event_type,
                "name": ev.name,
                "input": input_val,
                "call_id": ev.call_id,
                "status": ev.status,
                "output": output_val,
                "text": text_val,
                "timestamp": ev.ts,
            })
        })
        .collect();

    let preferred_ref = preferred_session_ref(&snap_sess.source, &snap_sess.id, &key);
    let payload = json!({
        "ref": preferred_ref,
        "title": snap_sess.display_title(),
        "project": snap_sess.cwd_display,
        "updated": snap_sess.display_time,
        "schema": SHARE_SCHEMA_ID,
        "events": event_json,
        "event_count": event_json.len(),
        "event_count_total": total_events_raw,
        "counts": counts,
    });

    if let Some(ref out_raw) = out {
        let out_path = resolve_out_path(out_raw)?;
        let file_fmt = if as_json || format.as_deref() == Some("json") {
            "json"
        } else {
            "jsonl"
        };
        if file_fmt == "json" {
            let env = ok_envelope(payload.clone(), None);
            let bytes = if compact {
                serde_json::to_vec(&env).map_err(|e| CliError::usage(e.to_string()))?
            } else {
                serde_json::to_vec_pretty(&env).map_err(|e| CliError::usage(e.to_string()))?
            };
            std::fs::write(&out_path, &bytes).map_err(|e| {
                CliError::usage(format!("failed writing {}: {e}", out_path.display()))
            })?;
        } else {
            let mut file = std::fs::File::create(&out_path).map_err(|e| {
                CliError::usage(format!("failed creating {}: {e}", out_path.display()))
            })?;
            let mut meta_obj = payload.as_object().cloned().unwrap_or_default();
            meta_obj.remove("events");
            meta_obj.insert("type".into(), json!("session_meta"));
            writeln!(
                file,
                "{}",
                serde_json::to_string(&Value::Object(meta_obj)).unwrap()
            )
            .map_err(|e| CliError::usage(e.to_string()))?;
            for ev in &event_json {
                writeln!(file, "{}", serde_json::to_string(ev).unwrap())
                    .map_err(|e| CliError::usage(e.to_string()))?;
            }
        }
        let out_bytes = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
        let summary = json!({
            "ref": preferred_ref,
            "title": snap_sess.display_title(),
            "project": snap_sess.cwd_display,
            "schema": SHARE_SCHEMA_ID,
            "output_path": out_path,
            "output_bytes": out_bytes,
            "format": file_fmt,
            "event_count": event_json.len(),
            "event_count_total": total_events_raw,
            "counts": counts,
            "events_omitted": true,
        });
        print_json(&ok_envelope(summary, None), compact);
        return Ok(());
    }

    match fmt {
        OutFmt::Json => {
            print_json(&ok_envelope(payload, None), compact);
        }
        OutFmt::Jsonl => {
            let mut meta_obj = payload.as_object().cloned().unwrap_or_default();
            meta_obj.remove("events");
            meta_obj.insert("type".into(), json!("session_meta"));
            println!(
                "{}",
                serde_json::to_string(&Value::Object(meta_obj)).unwrap()
            );
            for ev in &event_json {
                println!("{}", serde_json::to_string(ev).unwrap());
            }
        }
        OutFmt::Tsv => {
            println!("kind\tname\ttext");
            for ev in &filtered {
                let raw_summary = ev
                    .text
                    .as_deref()
                    .map(|t| t.to_string())
                    .or_else(|| ev.input.as_ref().map(|v| v.to_string()))
                    .unwrap_or_default();
                let summary = match max_chars {
                    Some(mc) => truncate_chars(&raw_summary, mc),
                    None => tsv_cell(&raw_summary),
                };
                println!(
                    "{}\t{}\t{}",
                    tsv_cell(ev.event_type),
                    tsv_cell(ev.name.as_deref().unwrap_or("")),
                    summary,
                );
            }
            println!("# returned={} total={}", filtered.len(), total_events_raw);
        }
        OutFmt::Text => {
            println!("{} — {}", key, title);
            for ev in &filtered {
                let tool = ev
                    .name
                    .as_deref()
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default();
                let text = ev.text.as_deref().unwrap_or("");
                let summary = match max_chars {
                    Some(mc) => truncate_chars(text, mc),
                    None => text.to_string(),
                };
                println!("[{}{tool}] {summary}", ev.event_type);
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_export(
    runtime: Option<String>,
    project: Option<String>,
    cwd: Option<String>,
    status: Option<String>,
    since: Option<String>,
    until: Option<String>,
    limit: usize,
    out: Option<PathBuf>,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["jsonl"])?;
    if let Some(ref st) = status {
        if !matches!(st.as_str(), "done" | "pending" | "aborted" | "unknown") {
            return Err(CliError::usage(format!(
                "invalid --status {st:?} (choose from: done, pending, aborted, unknown)"
            )));
        }
    }
    let since_ts = parse_bound(since.as_deref(), false)?;
    let until_ts = parse_bound(until.as_deref(), true)?;
    if let (Some(lo), Some(hi)) = (since_ts, until_ts) {
        if lo > hi {
            return Err(CliError::usage("--since is later than --until"));
        }
    }
    let effective_cwd = project.or(cwd);
    let out_resolved = out.as_deref().map(resolve_out_path).transpose()?;
    let q = ExportQuery {
        home: home_dir(),
        runtime,
        since: since_ts,
        until: until_ts,
        status,
        cwd: effective_cwd,
        limit,
        include_errors: false,
        include_missing_cwd: true,
        compact,
        out: out_resolved,
    };
    let data = run_export(&q)?;
    match fmt {
        OutFmt::Jsonl if out.is_none() => {
            if let Some(sessions) = data.get("sessions").and_then(Value::as_array) {
                for s in sessions {
                    println!("{}", serde_json::to_string(s).unwrap());
                }
            } else {
                println!("{}", serde_json::to_string(&data).unwrap());
            }
        }
        _ => {
            print_json(&ok_envelope(data, None), compact);
        }
    }
    Ok(())
}

pub fn cmd_context(
    session: Option<String>,
    project: Option<String>,
    since: Option<String>,
    top: usize,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["tsv", "text"])?;

    if let (Some(sref), None) = (session.as_deref(), project.as_deref()) {
        let opts = ScanOptions {
            limit: 200,
            include_missing_cwd: true,
            home: home_dir(),
        };
        let raw_info = resolve_session_ref(sref, &opts)?;
        let mut live_infos = vec![raw_info];
        seshkit_core::liveness::apply(&mut live_infos, &home_dir());
        let info = live_infos.into_iter().next().unwrap();
        if info.source == "kimi" {
            return Err(CliError::usage(
                "runtime 'kimi' is dormant and not supported for context",
            ));
        }
        let key = info.key();
        let cid = derive_corral_id(&info.source, &info.id);
        let link = session_link(&info.source, &info.id);
        let plan = prepare_handoff(&key, &info.source, None)
            .map_err(|e| CliError::not_found(format!("history unavailable for {key}: {e}")))?;
        let resume_command = build_resume_argv(&info.source, &info.id, &info.path, &info.cwd)
            .map(|argv| format_shell_argv(&argv));
        let titles = load_titles(&titles_path());
        let snap_sess = SnapshotSession::from_seshkit(info.clone(), None, None)
            .with_generated_title(titles.get(&key).map(String::as_str));
        let cwd_exists = !info.cwd.trim().is_empty() && Path::new(&info.cwd).is_dir();
        let data = json!({
            "ref": if cid.is_empty() { key.clone() } else { cid.clone() },
            "corral_id": cid,
            "link": link,
            "runtime": info.source,
            "runtime_name": plan.target_runtime,
            "id": info.id,
            "title": snap_sess.display_title(),
            "status": normalize_status_enum(&info.status_tag),
            "live": info.live,
            "pid": info.pid,
            "cwd": info.cwd,
            "cwd_exists": cwd_exists,
            "history_path": info.path,
            "history_reading_hint": format!("Read transcript via `corral show {key} --full` or `corral share {key}`."),
            "suggested_prompt": plan.inline_prompt,
            "handoff_package": plan.package_path,
            "resume_command": resume_command,
        });
        match fmt {
            OutFmt::Json => print_json(&ok_envelope(data, None), compact),
            OutFmt::Tsv => {
                println!("ref\truntime\tstatus\tcwd\ttitle\tlink");
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    tsv_cell(&key),
                    tsv_cell(&info.source),
                    normalize_status_enum(&info.status_tag),
                    tsv_cell(&info.cwd),
                    truncate_chars(&snap_sess.display_title(), 90),
                    tsv_cell(&link),
                );
            }
            OutFmt::Text | OutFmt::Jsonl => {
                println!("Session: {} ({})", key, snap_sess.display_title());
                if !link.is_empty() {
                    println!("Link: {link}");
                }
                println!("CWD: {}", info.cwd);
                println!("Handoff package: {}", plan.package_path.display());
                println!("\n{}", plan.inline_prompt);
            }
        }
        return Ok(());
    }

    let since_ts = parse_bound(since.as_deref(), false)?;
    let target_project = project.unwrap_or_else(|| ".".to_string());
    let resolved = crate::envelope::resolve_project_filter(&target_project);

    let cfg = ScanConfig {
        limit_per_runtime: 100,
        ..Default::default()
    };
    let hidden_keys = load_hidden_db_keys();
    let snap = scan_sidebar_snapshot(&cfg);
    let active_runs = load_active_runs();
    let attention_map = load_attention_map(&attention_db_path());
    let hide_prefixes = session_hide_prefixes();
    let now = now_unix();

    let mut rows: Vec<&SnapshotSession> = snap
        .sessions
        .values()
        .flatten()
        .filter(|s| !is_session_hidden(s, &hide_prefixes, &hidden_keys))
        .filter(|s| matches_project(&s.cwd, &resolved))
        .filter(|s| since_ts.is_none_or(|lo| s.effective_mtime() >= lo))
        .collect();
    rows.sort_by(|a, b| b.effective_mtime().total_cmp(&a.effective_mtime()));
    rows.truncate(top);

    let items: Vec<Value> = rows
        .iter()
        .map(|s| {
            let key = s.key();
            let short_key = format!("{}:{}", s.source, s.short_id);
            let run = active_runs
                .get(&key)
                .or_else(|| active_runs.get(&short_key));
            session_to_json(s, lookup_attention_row(&attention_map, s), run, now)
        })
        .collect();
    let active_count = rows
        .iter()
        .filter(|s| s.live || s.keepalive_name.is_some())
        .count();

    match fmt {
        OutFmt::Json => {
            print_json(
                &ok_envelope(
                    json!({
                        "project": resolved,
                        "active_count": active_count,
                        "sessions": items,
                        "count": items.len(),
                    }),
                    None,
                ),
                compact,
            );
        }
        OutFmt::Tsv => {
            println!("ref\truntime\tlive\tupdated\ttitle\tlink");
            for s in &rows {
                let link = session_link(&s.source, &s.id);
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    tsv_cell(&s.key()),
                    tsv_cell(&s.source),
                    s.live,
                    tsv_cell(&s.display_time),
                    truncate_chars(&s.display_title(), 90),
                    tsv_cell(&link),
                );
            }
            println!("# returned={} potentially_limited=false", rows.len());
        }
        OutFmt::Text | OutFmt::Jsonl => {
            let is_tty = std::io::stdout().is_terminal();
            println!(
                "Project context: {} ({} active, {} shown)",
                resolved,
                active_count,
                rows.len()
            );
            for s in &rows {
                let link = session_link(&s.source, &s.id);
                let padded_key = format!("{:<36}", s.key());
                let rendered_key = osc8_hyperlink(&padded_key, &link, is_tty);
                println!(
                    "  {}  {:<8}  {}",
                    rendered_key,
                    if s.live { "live" } else { "idle" },
                    truncate_chars(&s.display_title(), 72)
                );
            }
        }
    }
    Ok(())
}

pub fn cmd_describe(
    targets: Vec<String>,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let mut specs: BTreeMap<String, Value> = BTreeMap::new();
    for spec in builtin_command_specs() {
        if let Some(name) = spec.get("name").and_then(Value::as_str) {
            specs.insert(name.to_string(), spec);
        }
    }

    let idx = load_plugin_index();
    let mut plugin_summaries = Vec::new();
    for (pname, entry) in &idx.plugins {
        if !entry.enabled {
            continue;
        }
        let desc_json = entry
            .describe_file
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
        plugin_summaries.push(json!({
            "name": pname,
            "version": entry.version,
            "commands": entry.commands,
            "description": entry.description,
        }));
        for cmd in &entry.commands {
            specs.entry(cmd.clone()).or_insert_with(|| {
                json!({
                    "name": cmd,
                    "source": format!("plugin:{pname}"),
                    "help": entry.description,
                    "description": entry.description,
                    "plugin_describe": desc_json,
                })
            });
        }
    }

    let joined = targets
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");

    if !joined.is_empty() {
        if let Some(spec) = specs.get(&joined) {
            if fmt.is_json() {
                print_json(&ok_envelope(spec.clone(), None), compact);
            } else {
                println!("{}: {}", joined, spec["help"].as_str().unwrap_or(""));
            }
            return Ok(());
        }
        let group_prefix = format!("{joined} ");
        let group_matches: Vec<Value> = specs
            .iter()
            .filter(|(k, _)| k.starts_with(&group_prefix))
            .map(|(_, v)| v.clone())
            .collect();
        if !group_matches.is_empty() {
            if fmt.is_json() {
                print_json(
                    &ok_envelope(json!({ "commands": group_matches }), None),
                    compact,
                );
            } else {
                for spec in &group_matches {
                    println!(
                        "{:<18} {}",
                        spec["name"].as_str().unwrap_or(""),
                        spec["help"].as_str().unwrap_or("")
                    );
                }
            }
            return Ok(());
        }
        let low = joined.to_lowercase();
        let mut err =
            CliError::not_found(format!("unknown command: {joined}")).with_next("corral describe");
        if low.contains("skill") {
            err = err.with_hint("Use `skills status`, `skills install`, or `skills uninstall`.");
        } else if low.contains("plugin") {
            err = err.with_hint(
                "Use `plugin list|install|upgrade|bootstrap|init|remove|enable|disable|doctor`.",
            );
        }
        return Err(err);
    }

    let all_commands: Vec<Value> = specs.values().cloned().collect();
    let custom_runtimes =
        corral_core::custom_runtimes::load_effective_custom_runtimes(None, None, false)
            .unwrap_or_default();
    let data = json!({
        "commands": all_commands,
        "plugins": plugin_summaries,
        "active_runtimes": ACTIVE_RUNTIMES,
        "custom_runtimes": custom_runtimes,
    });
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        for spec in &all_commands {
            println!(
                "{:<18} {}",
                spec["name"].as_str().unwrap_or(""),
                spec["help"].as_str().unwrap_or("")
            );
        }
    }
    Ok(())
}

fn probe_tmux_version() -> Option<Vec<u32>> {
    let out = Command::new("tmux").arg("-V").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let ver_part = text.split_whitespace().nth(1)?;
    let mut nums = Vec::new();
    for seg in ver_part.split('.') {
        let digits: String = seg.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<u32>() {
            nums.push(n);
        }
    }
    (!nums.is_empty()).then_some(nums)
}

fn probe_keepalive_server() -> Value {
    let socket = socket_for_session_name("corral-probe");
    let pid_out = Command::new("tmux")
        .args(["-L", &socket, "display-message", "-p", "#{pid}"])
        .output();
    let running = pid_out.as_ref().is_ok_and(|o| o.status.success());
    let pid = pid_out.ok().filter(|o| o.status.success()).and_then(|o| {
        String::from_utf8_lossy(&o.stdout)
            .trim()
            .parse::<u32>()
            .ok()
    });
    json!({
        "socket": socket,
        "default_socket": KEEPALIVE_SOCKET,
        "running": running,
        "pid": pid,
        "tmux_conf_path": keepalive_tmux_conf_path(),
        "tmux_conf_exists": keepalive_tmux_conf_path().is_file(),
    })
}

pub fn cmd_diagnose(
    session_ref: Option<String>,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let runtimes = detect_installed_runtimes();
    let hosted = list_hosted_tmux_sessions();
    let active_runs_by_session = load_active_runs();
    let total_active_runs = crate::runs::read_all_runs_ro(500, true).len();
    let titles = load_titles(&titles_path());
    let plugin_idx = load_plugin_index();

    let cdir = cache_dir();
    let events_log = cdir.join("events.log");
    let embed_error_log = cdir.join("embed-errors.log");
    let stacks_log = cdir.join("stacks.log");
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("corral"));
    let (install_channel, _) = crate::detect_install_channel(&exe);

    let mut payload = Map::new();
    payload.insert("version".into(), json!(env!("CARGO_PKG_VERSION")));
    payload.insert("install_channel".into(), json!(install_channel));
    payload.insert("active_runtimes".into(), json!(ACTIVE_RUNTIMES));
    payload.insert("installed_runtimes".into(), json!(runtimes));
    payload.insert("cache_dir".into(), json!(cdir));
    payload.insert("control_root".into(), json!(control_root()));
    payload.insert("events_log".into(), json!(events_log));
    payload.insert("events_log_exists".into(), json!(events_log.is_file()));
    payload.insert(
        "events_log_previous".into(),
        json!(cdir.join("events.log.1")),
    );
    payload.insert("embed_error_log".into(), json!(embed_error_log));
    payload.insert(
        "embed_error_log_exists".into(),
        json!(embed_error_log.is_file()),
    );
    payload.insert(
        "embed_error_log_previous".into(),
        json!(cdir.join("embed-errors.log.1")),
    );
    payload.insert("stacks_log".into(), json!(stacks_log));
    payload.insert("stacks_log_exists".into(), json!(stacks_log.is_file()));
    payload.insert("tmux_version".into(), json!(probe_tmux_version()));
    payload.insert("keepalive_server".into(), probe_keepalive_server());
    payload.insert("titles_cached".into(), json!(titles.len()));
    payload.insert(
        "attention_db_exists".into(),
        json!(attention_db_path().is_file()),
    );
    payload.insert("hosted_tmux_sessions".into(), json!(hosted.len()));
    payload.insert("active_runs".into(), json!(total_active_runs));
    payload.insert(
        "active_run_sessions".into(),
        json!(active_runs_by_session.len()),
    );
    payload.insert("plugins_installed".into(), json!(plugin_idx.plugins.len()));
    payload.insert(
        "hints".into(),
        json!([
            "Use `corral doctor` for runtime/binary availability and `corral plugin doctor` for plugin health.",
            "Hosted tmux panes run on `corral-keepalive` (override via CORRAL_TMUX_SOCKET).",
        ]),
    );

    if let Some(ref sref) = session_ref {
        let opts = ScanOptions {
            limit: 500,
            include_missing_cwd: true,
            home: home_dir(),
        };
        let raw_info = resolve_session_ref(sref, &opts)?;
        let mut live_infos = vec![raw_info];
        seshkit_core::liveness::apply(&mut live_infos, &home_dir());
        let info = live_infos.into_iter().next().unwrap();
        let key = info.key();
        let keepalive = hosted
            .iter()
            .find(|h| {
                h.runtime == info.source && (h.ident == info.id || info.id.starts_with(&h.ident))
            })
            .map(|h| h.tmux_name.clone());
        let lock_path = keepalive.as_deref().map(corral_core::paths::pane_lock_path);
        payload.insert(
            "session".into(),
            json!({
                "ref": key,
                "corral_id": derive_corral_id(&info.source, &info.id),
                "path": info.path,
                "path_exists": std::path::Path::new(&info.path).exists(),
                "cwd": info.cwd,
                "live": info.live,
                "keepalive_name": keepalive,
                "pane_lock_path": lock_path,
                "cached_title": titles.get(&key),
                "active_run": active_runs_by_session.get(&key),
            }),
        );
    }

    let val = Value::Object(payload);
    if fmt.is_json() {
        print_json(&ok_envelope(val, None), compact);
    } else {
        println!("{}", serde_json::to_string_pretty(&val).unwrap());
    }
    Ok(())
}

fn validate_link_view(view: Option<&str>) -> Result<Option<String>, CliError> {
    let Some(raw) = view.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let lower = raw.to_ascii_lowercase();
    if lower == "chat" || lower == "terminal" {
        Ok(Some(lower))
    } else {
        Err(CliError::usage(format!(
            "invalid --view '{raw}' (expected chat or terminal)"
        )))
    }
}

struct ResolvedLink {
    preferred_ref: String,
    key: String,
    corral_id: String,
    host_prefix: Option<String>,
    link: String,
}

fn resolve_link_target(
    raw_target: &str,
    no_host: bool,
    view: Option<&str>,
    split: bool,
) -> Result<ResolvedLink, CliError> {
    let trimmed = raw_target.trim();
    if trimmed.is_empty() {
        return Err(CliError::usage("session reference cannot be empty"));
    }
    let validated_view = validate_link_view(view)?;
    let local_host = if no_host { None } else { local_host_id() };

    if trimmed.eq_ignore_ascii_case("coco") || trimmed.eq_ignore_ascii_case("coco:main") {
        let host_pref = local_host
            .as_deref()
            .and_then(corral_core::deep_link::host_prefix);
        let link = build_session_link(
            "coco:main",
            &SessionLinkOptions {
                host: local_host.as_deref(),
                view: validated_view.as_deref(),
                split,
            },
        );
        return Ok(ResolvedLink {
            preferred_ref: "coco:main".to_string(),
            key: "coco:main".to_string(),
            corral_id: "coco:main".to_string(),
            host_prefix: host_pref,
            link,
        });
    }

    if let Some(parsed) = parse_session_link(trimmed) {
        let effective_host = if no_host {
            None
        } else {
            parsed.host.clone().or_else(local_host_id)
        };
        let effective_view = validated_view.or(parsed.view);
        let effective_split = split || parsed.split;
        let host_pref = effective_host
            .as_deref()
            .and_then(corral_core::deep_link::host_prefix);
        let ref_str = parsed.session_ref;
        let opts = ScanOptions {
            limit: 500,
            include_missing_cwd: true,
            home: home_dir(),
        };
        if let Ok(info) = resolve_session_ref(&ref_str, &opts) {
            let key = info.key();
            let cid = derive_corral_id(&info.source, &info.id);
            let target_ref = if cid.is_empty() {
                key.clone()
            } else {
                cid.clone()
            };
            let link = build_session_link(
                &target_ref,
                &SessionLinkOptions {
                    host: effective_host.as_deref(),
                    view: effective_view.as_deref(),
                    split: effective_split,
                },
            );
            return Ok(ResolvedLink {
                preferred_ref: target_ref,
                key,
                corral_id: cid,
                host_prefix: host_pref,
                link,
            });
        }
        let link = build_session_link(
            &ref_str,
            &SessionLinkOptions {
                host: effective_host.as_deref(),
                view: effective_view.as_deref(),
                split: effective_split,
            },
        );
        if link.is_empty() {
            return Err(CliError::usage(format!(
                "cannot build deep link for '{trimmed}'"
            )));
        }
        let cid = if corral_core::corral_id::looks_like_corral_id(&ref_str) {
            normalize_corral_id(&ref_str)
        } else {
            String::new()
        };
        return Ok(ResolvedLink {
            preferred_ref: ref_str.clone(),
            key: ref_str,
            corral_id: cid,
            host_prefix: host_pref,
            link,
        });
    }

    let opts = ScanOptions {
        limit: 500,
        include_missing_cwd: true,
        home: home_dir(),
    };
    let info = resolve_session_ref(trimmed, &opts)?;
    let key = info.key();
    let cid = derive_corral_id(&info.source, &info.id);
    if cid.is_empty() {
        return Err(CliError::usage(format!(
            "session '{key}' does not support a deep link"
        )));
    }
    let host_pref = if no_host { None } else { local_host_prefix() };
    let link = build_session_link(
        &cid,
        &SessionLinkOptions {
            host: local_host.as_deref(),
            view: validated_view.as_deref(),
            split,
        },
    );
    Ok(ResolvedLink {
        preferred_ref: cid.clone(),
        key,
        corral_id: cid,
        host_prefix: host_pref,
        link,
    })
}

pub fn cmd_link(
    session_ref: String,
    no_host: bool,
    view: Option<String>,
    split: bool,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let want_json = as_json
        || compact
        || format
            .as_deref()
            .is_some_and(|f| f.trim().eq_ignore_ascii_case("json"));
    if let Some(ref f) = format {
        let lower = f.trim().to_ascii_lowercase();
        if !lower.is_empty() && lower != "json" && lower != "text" {
            return Err(CliError::usage(format!(
                "invalid --format '{f}' (expected json or text)"
            )));
        }
    }
    let resolved = resolve_link_target(&session_ref, no_host, view.as_deref(), split)?;
    if want_json {
        let data = json!({
            "ref": resolved.preferred_ref,
            "key": resolved.key,
            "corral_id": resolved.corral_id,
            "host": resolved.host_prefix,
            "link": resolved.link,
        });
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!("{}", resolved.link);
    }
    Ok(())
}

fn launch_system_url(url: &str) -> Result<(), CliError> {
    #[cfg(target_os = "macos")]
    let status = Command::new("/usr/bin/open").arg(url).status();
    #[cfg(target_os = "linux")]
    let status = Command::new("xdg-open").arg(url).status();
    #[cfg(target_os = "windows")]
    let status = Command::new("cmd").args(["/C", "start", "", url]).status();
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let status: std::io::Result<std::process::ExitStatus> = Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "opening URLs is not supported on this platform",
    ));

    match status {
        Ok(st) if st.success() => Ok(()),
        Ok(st) => Err(CliError::usage(format!(
            "system URL opener exited with status {st}"
        ))),
        Err(e) => Err(CliError::usage(format!("failed to launch URL opener: {e}"))),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_open(
    target: String,
    no_host: bool,
    view: Option<String>,
    split: bool,
    dry_run: bool,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let want_json = as_json
        || compact
        || format
            .as_deref()
            .is_some_and(|f| f.trim().eq_ignore_ascii_case("json"));
    if let Some(ref f) = format {
        let lower = f.trim().to_ascii_lowercase();
        if !lower.is_empty() && lower != "json" && lower != "text" {
            return Err(CliError::usage(format!(
                "invalid --format '{f}' (expected json or text)"
            )));
        }
    }
    let resolved = resolve_link_target(&target, no_host, view.as_deref(), split)?;
    if !dry_run {
        launch_system_url(&resolved.link)?;
    }
    if want_json {
        let data = json!({
            "target": target,
            "ref": resolved.preferred_ref,
            "corral_id": resolved.corral_id,
            "host": resolved.host_prefix,
            "link": resolved.link,
            "opened": !dry_run,
            "dry_run": dry_run,
        });
        print_json(&ok_envelope(data, None), compact);
    } else if dry_run {
        println!("{}", resolved.link);
    } else {
        println!("Opened {}", resolved.link);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stub_peer(live: bool, status_tag: &str, mtime: f64) -> SnapshotSession {
        SnapshotSession {
            source: "codex".into(),
            id: "peer-12345678".into(),
            short_id: "peer-123".into(),
            keepalive_name: live.then(|| "corral-codex-peer-123".into()),
            path: "/tmp/peer.jsonl".into(),
            cwd: "/tmp/proj".into(),
            cwd_display: "/tmp/proj".into(),
            mtime,
            display_time: "just now".into(),
            time_source: "event".into(),
            event_time: Some(mtime),
            file_mtime: mtime,
            size_bytes: 256,
            size_kb: 0.3,
            native_title: Some("Peer".into()),
            fallback_title: "Peer".into(),
            status_tag: status_tag.into(),
            completion_id: String::new(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
            live,
            pid: live.then_some(42),
            pid_started_at: None,
            first_user_msg: "hi".into(),
            last_user_msg: "hi".into(),
            last_agent_msg: "done".into(),
            last_msg_role: Some("assistant".into()),
            loop_count: Some(1),
            viewed_at: None,
        }
    }

    #[test]
    fn peer_state_returns_idle_for_idle_and_dead_and_honors_attention_and_supervised_runs() {
        let now = 1_796_500_000.0;
        let idle_live = stub_peer(true, "✅已完成", now - 600.0);
        let dead_sess = stub_peer(false, "✅已完成", now - 600.0);

        assert_eq!(peer_state(&idle_live, None, None, now), "idle");
        assert_eq!(peer_state(&dead_sess, None, None, now), "idle");

        let queued = DelegatedRunInfo {
            run_id: "run_q".into(),
            session_ref: "codex:peer-12345678".into(),
            execution: "queued".into(),
            delivery: "accepted".into(),
            has_questions: false,
            actor: "peer".into(),
            supervisor_alive: false,
        };
        assert_eq!(peer_state(&idle_live, None, Some(&queued), now), "idle");

        let working_row = AttentionRow {
            phase: "working".into(),
            activity_token: Some("aaaabbbbccccddddeeeeffff".into()),
            question_token: None,
            seen_token: None,
            observed_at: now - 5.0,
            updated_at: now - 5.0,
        };
        let waiting_row = AttentionRow {
            phase: "waiting".into(),
            question_token: Some("q:1".into()),
            ..working_row.clone()
        };
        assert_eq!(
            peer_state(&idle_live, Some(&working_row), None, now),
            "working"
        );
        assert_eq!(
            peer_state(&idle_live, Some(&waiting_row), None, now),
            "waiting"
        );
        assert_eq!(
            peer_state(&dead_sess, Some(&working_row), None, now),
            "idle"
        );
        assert_eq!(
            peer_state(&dead_sess, Some(&waiting_row), None, now),
            "idle"
        );
    }

    #[test]
    fn status_enum_normalizes_chinese_tags_and_unknown() {
        assert_eq!(normalize_status_enum("✅已完成"), "done");
        assert_eq!(normalize_status_enum("正在执行"), "pending");
        assert_eq!(normalize_status_enum("已中断"), "aborted");
        assert_eq!(normalize_status_enum(""), "unknown");
        assert_eq!(normalize_status_enum("random"), "unknown");
    }

    #[test]
    fn origin_classification_accepts_compact_and_legacy_corral_markers() {
        let run_id = "run_17b3c837d04d488d9d3c2f98a2704c30";
        let compact =
            seshctl_core::correlation::wire_prompt(run_id, "initial", "check build", "Corral");
        assert!(compact.ends_with("\n\n[corral:17b3c837]"));
        let (init, _, conf, ev) = infer_origin_from_text(&compact, None);
        assert_eq!(
            (init, conf, ev),
            ("agent", "medium", vec!["corral.run_marker"])
        );
        assert_eq!(classify_message_origin("user", &compact), "agent");

        let steer =
            seshctl_core::correlation::wire_prompt(run_id, "msg_a1b2", "follow up", "Corral");
        assert!(steer.ends_with("\n\n[corral:17b3c837.msg_a1b2]"));
        assert_eq!(classify_message_origin("user", &steer), "agent");

        let legacy = format!("old brief\n\n[Corral run={run_id} message=initial]");
        let (init_l, _, conf_l, ev_l) = infer_origin_from_text(&legacy, None);
        assert_eq!(
            (init_l, conf_l, ev_l),
            ("agent", "medium", vec!["corral.run_marker"])
        );
        assert_eq!(classify_message_origin("user", &legacy), "agent");

        let (init_h, _, _, _) = infer_origin_from_text("hello human prompt", None);
        assert_eq!(init_h, "human");
        assert_eq!(
            classify_message_origin("user", "hello human prompt"),
            "human"
        );
    }
}
