//! Session sidebar snapshot projection (`build_sessions_list_payload` and `session_wire_payload`).

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::rpc::load_cached_or_fresh_snapshot;
use crate::rpc_helpers::{is_active_runtime, load_cached_titles, resolve_session_title};

static DELETED_TOMBSTONES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
static TOMBSTONE_GEN: AtomicU64 = AtomicU64::new(0);

fn tombstone_store() -> &'static Mutex<HashSet<String>> {
    DELETED_TOMBSTONES.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(crate) fn mark_deleted_tombstones(keys: &[&str]) {
    if let Ok(mut guard) = tombstone_store().lock() {
        for k in keys {
            let trimmed = k.trim();
            if !trimmed.is_empty() {
                guard.insert(trimmed.to_string());
            }
        }
        TOMBSTONE_GEN.fetch_add(1, Ordering::Release);
    }
}

pub(crate) fn release_deleted_tombstones(keys: &[&str]) {
    if let Ok(mut guard) = tombstone_store().lock() {
        for k in keys {
            guard.remove(k.trim());
        }
        TOMBSTONE_GEN.fetch_add(1, Ordering::Release);
    }
}

struct CachedDefaultSessionsPayload {
    sig: u64,
    built_at: Instant,
    version: String,
    payload: Arc<Value>,
}

/// Fast-path accessor for `push.rs::poll_once()`: returns `(version, Arc<Value>)` without
/// cloning the 250-item JSON payload unless a subscriber's version actually differs.
pub fn default_sessions_list_cached() -> (String, Arc<Value>) {
    let hosted = crate::rpc::cached_hosted_tmux_sessions(false);
    let sig = default_sessions_list_sig(&hosted);
    let cache = DEFAULT_SESSIONS_LIST_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.as_ref() {
            if hit.sig == sig && hit.built_at.elapsed() < Duration::from_secs(30) {
                return (hit.version.clone(), Arc::clone(&hit.payload));
            }
        }
    }
    let built = build_sessions_list_payload(&json!({}));
    let ver = built
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.as_ref() {
            if hit.version == ver {
                return (hit.version.clone(), Arc::clone(&hit.payload));
            }
        }
    }
    (ver, Arc::new(built))
}

static DEFAULT_SESSIONS_LIST_CACHE: OnceLock<Mutex<Option<CachedDefaultSessionsPayload>>> =
    OnceLock::new();

fn meta_hash(h: &mut DefaultHasher, path: &std::path::Path) {
    if let Ok(m) = std::fs::metadata(path) {
        let nanos = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        nanos.hash(h);
        m.len().hash(h);
    } else {
        0u8.hash(h);
    }
}

fn default_sessions_list_sig(hosted: &[corral_core::scanner::HostedTmuxSession]) -> u64 {
    let mut h = DefaultHasher::new();
    let snap_p = corral_core::paths::sidebar_snapshot_path();
    meta_hash(&mut h, &snap_p);
    let att_p = corral_core::paths::attention_db_path();
    meta_hash(&mut h, &att_p);
    let mut att_wal = att_p.into_os_string();
    att_wal.push("-wal");
    meta_hash(&mut h, std::path::Path::new(&att_wal));
    let layout_p = corral_core::paths::cache_dir().join("sidebar-layout.sqlite3");
    meta_hash(&mut h, &layout_p);
    let mut layout_wal = layout_p.into_os_string();
    layout_wal.push("-wal");
    meta_hash(&mut h, std::path::Path::new(&layout_wal));
    let titles_p = corral_core::paths::titles_path();
    meta_hash(&mut h, &titles_p);
    corral_core::control::runs_db_fingerprint().hash(&mut h);
    TOMBSTONE_GEN.load(Ordering::Acquire).hash(&mut h);
    crate::acp_chat::global_acp_chat_manager()
        .state_generation()
        .hash(&mut h);
    hosted.len().hash(&mut h);
    for item in hosted {
        item.tmux_name.hash(&mut h);
        item.pane_pid.hash(&mut h);
    }
    h.finish()
}

pub(crate) fn is_session_tombstoned(key: &str, short_key: &str) -> bool {
    tombstone_store()
        .lock()
        .map(|g| g.contains(key) || g.contains(short_key))
        .unwrap_or(false)
}

pub(crate) fn session_wire_payload(
    s: &corral_core::snapshot::SnapshotSession,
    pinned_keys: &HashMap<String, f64>,
    active_runs: &HashMap<String, corral_core::control::DelegatedRunInfo>,
    attention_map: &HashMap<String, corral_core::attention::AttentionRow>,
    titles_map: &HashMap<String, String>,
    now: f64,
) -> Value {
    let key = s.key();
    let short_key = format!("{}:{}", s.source, s.short_id);
    let is_provisional = s.time_source == "provisional" && s.path.is_empty();
    let title = if is_provisional {
        s.fallback_title.clone()
    } else {
        resolve_session_title(
            &key,
            titles_map,
            s.native_title.as_deref(),
            &s.fallback_title,
        )
    };
    let db_row = corral_core::attention::lookup_attention_row(attention_map, s);
    let active_run = active_runs
        .get(&key)
        .or_else(|| active_runs.get(&short_key));
    let acp_mgr = crate::acp_chat::global_acp_chat_manager();
    let acp_warm = acp_mgr.has_warm_session(&key);
    let acp_active = acp_mgr.has_active_turn(&key);
    let resolved = corral_core::attention::resolve_session_attention(s, db_row, active_run, now);
    let (attention, marker, needs_attention) = if acp_active {
        ("working", "working", true)
    } else {
        (
            resolved.attention,
            resolved.marker,
            resolved.needs_attention,
        )
    };
    // Ownership contract with Mac / iPhone / iPad clients:
    // `live == true && hosted == false` exclusively means `runsElsewhere` (an external
    // terminal owns the session). Therefore an IDLE warm ACP handle reports
    // `live: false, hosted: false` (switch-to-Terminal cleanly hands off via
    // `session.resume`), while an ACTIVELY RUNNING ACP turn reports BOTH `live: true`
    // and `hosted: true` (+ `backend: "acp"`), preventing false `runsElsewhere` lockouts.
    let effective_live = s.live || s.keepalive_name.is_some() || acp_active;
    let effective_hosted = s.keepalive_name.is_some() || acp_active;
    let is_coco = corral_core::paths::is_coco_workspace_cwd(&s.cwd);
    let raw_last_user = if is_coco {
        corral_core::coco_timeline::strip_turn_sync_prefix(&s.last_user_msg)
    } else {
        s.last_user_msg.as_str()
    };
    let last_user: String = raw_last_user.chars().take(160).collect();
    let mut last_agent: String = s.last_agent_msg.chars().take(160).collect();
    let mut last_msg_role = s.last_msg_role.clone();
    let mut effective_mtime = s.effective_mtime();
    if is_coco {
        let cwd_path = std::path::Path::new(&s.cwd);
        let tl_res = if cwd_path.join("coco-timeline.sqlite3").exists() {
            corral_core::coco_timeline::CocoTimelineStore::open_in_dir(cwd_path)
        } else {
            corral_core::coco_timeline::CocoTimelineStore::open_default()
        };
        if let Ok(tl) = tl_res {
            let active_key = tl
                .active_loop(corral_core::coco_timeline::DEFAULT_THREAD_ID)
                .ok()
                .flatten()
                .and_then(|l| l.session_key);
            let is_active_coco_session = active_key
                .as_deref()
                .is_none_or(|ak| ak.eq_ignore_ascii_case(&key));
            if is_active_coco_session {
                if let Ok(Some(ev)) =
                    tl.latest_proactive_event(corral_core::coco_timeline::DEFAULT_THREAD_ID)
                {
                    let ev_ts = ev.created_at_ms as f64 / 1000.0;
                    if ev_ts > effective_mtime {
                        last_agent = ev.text.chars().take(160).collect();
                        last_msg_role = Some("assistant".to_string());
                        effective_mtime = ev_ts;
                    }
                }
            }
        }
    }
    let hosted = effective_hosted;
    let pinned = pinned_keys.contains_key(&key);
    let corral_id = if is_provisional && !acp_warm {
        String::new()
    } else {
        format!("{}:{}", s.source, s.short_id)
    };
    let mut obj = json!({
        "key": key,
        "runtime": s.source,
        "id": s.id,
        "short_id": s.short_id,
        "corral_id": corral_id,
        "title": title,
        "cwd": s.cwd,
        "cwd_display": s.cwd_display,
        "mtime": effective_mtime,
        "time": s.display_time,
        "size_kb": (s.size_kb * 10.0).round() / 10.0,
        "loop_count": s.loop_count,
        "status": s.status_tag,
        "status_tag": s.status_tag,
        "live": effective_live,
        "hosted": hosted,
        "keepalive_name": s.keepalive_name,
        "attention": attention,
        "marker": marker,
        "needs_attention": needs_attention,
        "last_user": last_user,
        "last_agent": last_agent,
        "last_msg_role": last_msg_role,
        "completion_id": s.completion_id,
        "terminal_error_kind": s.terminal_error_kind,
        "terminal_error_retryable": s.terminal_error_retryable,
        "file_mtime": s.file_mtime,
        "size_bytes": s.size_bytes,
        "rich": true,
        "pinned": pinned,
    });
    if is_coco {
        obj["scope"] = json!("coco");
    }
    if acp_warm && s.keepalive_name.is_none() {
        obj["backend"] = json!("acp");
    }
    if let Some(run) = active_run.filter(|r| r.is_actively_executing()) {
        obj["delegated_run"] = json!(run);
    }
    obj
}

/// Builds a single `SessionSummary` wire payload for a snapshot session using already-loaded
/// `active_runs` and `attention_map` (avoiding redundant SQLite queries inside daemon hooks).
pub fn build_session_summary_payload_with(
    s: &corral_core::snapshot::SnapshotSession,
    active_runs: &HashMap<String, corral_core::control::DelegatedRunInfo>,
    attention_map: &HashMap<String, corral_core::attention::AttentionRow>,
    now: f64,
) -> Value {
    let layout = corral_core::layout::LayoutStore::default_store().read_snapshot();
    let titles_map = load_cached_titles();
    session_wire_payload(
        s,
        &layout.pinned_sessions,
        active_runs,
        attention_map,
        &titles_map,
        now,
    )
}

/// Builds a single `SessionSummary` wire payload for a snapshot session using current
/// layout pins, active runs, attention DB, and titles cache. Used for `kind: "notification"`
/// and `kind: "metadata"` Server Push events.
pub fn build_session_summary_payload(s: &corral_core::snapshot::SnapshotSession) -> Value {
    let active_runs = corral_core::control::load_active_runs();
    let attention_map =
        corral_core::attention::load_attention_map(&corral_core::paths::attention_db_path());
    let now = corral_core::attention::now_unix_f64();
    build_session_summary_payload_with(s, &active_runs, &attention_map, now)
}

/// Looks up a single session by key in the cached snapshot and builds its `SessionSummary`
/// wire payload if present.
pub fn build_session_summary_by_key(key: &str) -> Option<Value> {
    let canonical = crate::rpc::resolve_canonical_session_key(key);
    let (rt, sid) = canonical.split_once(':')?;
    let mut snap = load_cached_or_fresh_snapshot(200);
    let hosted = crate::rpc::cached_hosted_tmux_sessions(false);
    let now = corral_core::attention::now_unix_f64();
    corral_core::scanner::reconcile_live_hosted_overlay(&mut snap, &hosted, now);
    if let Some(s) = snap
        .sessions
        .get(rt)
        .and_then(|list| list.iter().find(|s| s.id == sid))
    {
        return Some(build_session_summary_payload(s));
    }
    let from_catalog =
        corral_core::search_index::global_search_service().find_snapshot_session(&canonical)?;
    Some(build_session_summary_payload(&from_catalog))
}

fn desktop_pinned_keys(layout: &corral_core::layout::LayoutSnapshot) -> HashSet<String> {
    let mut keys: HashSet<String> = layout.pinned_sessions.keys().cloned().collect();
    for g in &layout.groups {
        let group_pinned = g.pinned_at.is_some()
            || g.members
                .iter()
                .any(|m| layout.pinned_sessions.contains_key(m));
        if group_pinned {
            for m in &g.members {
                keys.insert(m.clone());
            }
        }
    }
    keys
}

/// Builds the synthetic `SessionSummary` wire payload for Coco's canonical
/// front-office session (`coco:main`).
pub fn coco_main_wire_payload() -> Value {
    let coco_dir = corral_core::paths::coco_workspace_dir();
    let is_working = corral_core::coco_frontoffice::CocoTurnRegistry::global()
        .is_working_in_dir(&coco_dir, corral_core::coco_timeline::DEFAULT_THREAD_ID);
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
    let last_user = if snap.last_role == "user" {
        snap.last_text.clone()
    } else {
        String::new()
    };
    let last_agent = if snap.last_role != "user" {
        snap.last_text.clone()
    } else {
        String::new()
    };
    let last_msg_role = if snap.last_role.is_empty() {
        None
    } else {
        Some(snap.last_role.clone())
    };
    let cwd_str = coco_dir.display().to_string();
    json!({
        "key": corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY,
        "runtime": corral_core::coco_frontoffice::COCO_RUNTIME_ID,
        "runtime_name": "Coco",
        "id": "main",
        "short_id": "main",
        "corral_id": "coco:main",
        "title": "Coco",
        "cwd": cwd_str,
        "cwd_display": "Coco",
        "mtime": snap.mtime_secs,
        "time": "",
        "size_kb": 0.0,
        "status": if is_working { "working" } else { "idle" },
        "status_tag": if is_working { "working" } else { "idle" },
        "live": true,
        "hosted": true,
        "resumable": true,
        "attention": attention,
        "marker": marker,
        "needs_attention": snap.unread,
        "last_user": last_user,
        "last_agent": last_agent,
        "last_msg_role": last_msg_role,
        "completion_id": format!("coco-seq:{}", snap.latest_seq),
        "rich": true,
        "pinned": true,
        "scope": "coco",
        "coco_active_jobs": snap.active_jobs_count,
    })
}

pub fn build_sessions_list_payload(params: &Value) -> Value {
    let query = params
        .get("q")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let live_only = params
        .get("live_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let req_limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(0);
    let cap = if req_limit > 0 { req_limit } else { 250 };

    let scope_param = params
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let only_coco = scope_param.eq_ignore_ascii_case("coco");
    let include_all_scopes = scope_param.eq_ignore_ascii_case("all");
    let scope_matches = |cwd: &str| -> bool {
        let is_coco = corral_core::paths::is_coco_workspace_cwd(cwd);
        if only_coco {
            is_coco
        } else if include_all_scopes {
            true
        } else {
            !is_coco
        }
    };
    let since_version_param = params
        .get("since_version")
        .and_then(Value::as_str)
        .unwrap_or("");
    let is_default_poll = query.is_empty()
        && !live_only
        && req_limit == 0
        && params.get("retained_keys").is_none()
        && since_version_param.is_empty()
        && !only_coco
        && !include_all_scopes;

    let hosted = crate::rpc::cached_hosted_tmux_sessions(false);
    let default_sig = if is_default_poll {
        let sig = default_sessions_list_sig(&hosted);
        let cache = DEFAULT_SESSIONS_LIST_CACHE.get_or_init(|| Mutex::new(None));
        if let Ok(guard) = cache.lock() {
            if let Some(hit) = guard.as_ref() {
                if hit.sig == sig && hit.built_at.elapsed() < Duration::from_secs(30) {
                    return (*hit.payload).clone();
                }
            }
        }
        Some(sig)
    } else {
        None
    };

    let runtimes = corral_core::control::installed_runtime_descriptors();
    let visible = |runtime: &str| runtimes.iter().any(|r| r.id == runtime);
    let now = corral_core::attention::now_unix_f64();
    let mut snap = load_cached_or_fresh_snapshot(200);
    corral_core::scanner::reconcile_live_hosted_overlay(&mut snap, &hosted, now);
    // Inject newly created warm ACP sessions that have not written a transcript to disk yet
    // so empty `+ New Session` ACP conversations remain visible in the sidebar immediately.
    {
        let warm_acp = crate::acp_chat::global_acp_chat_manager().list_warm_sessions();
        if !warm_acp.is_empty() {
            let existing_keys: HashSet<String> = snap
                .sessions
                .values()
                .flatten()
                .map(corral_core::snapshot::SnapshotSession::key)
                .collect();
            for meta in warm_acp {
                if existing_keys.contains(&meta.canonical_key) {
                    continue;
                }
                let short_id: String = meta.native_id.chars().take(8).collect();
                let short_key = format!("{}:{}", meta.runtime, short_id);
                if is_session_tombstoned(&meta.canonical_key, &short_key) {
                    continue;
                }
                let cwd_display = crate::rpc::cwd_display_for(&meta.cwd);
                let provisional = corral_core::snapshot::SnapshotSession {
                    source: meta.runtime.clone(),
                    id: meta.native_id.clone(),
                    short_id,
                    path: String::new(),
                    cwd: meta.cwd.clone(),
                    cwd_display,
                    mtime: meta.created_at,
                    file_mtime: meta.created_at,
                    time_source: "provisional".to_string(),
                    display_time: "just now".to_string(),
                    size_bytes: 0,
                    size_kb: 0.0,
                    live: meta.active,
                    pid: None,
                    pid_started_at: None,
                    keepalive_name: None,
                    first_user_msg: String::new(),
                    last_user_msg: String::new(),
                    last_agent_msg: String::new(),
                    last_msg_role: None,
                    native_title: None,
                    fallback_title: format!(
                        "{} · 新会话",
                        crate::rpc::runtime_display_name(&meta.runtime)
                    ),
                    status_tag: if meta.active {
                        "🔄思考中".to_string()
                    } else {
                        "⏳待回复".to_string()
                    },
                    completion_id: String::new(),
                    terminal_error_kind: None,
                    terminal_error_retryable: None,
                    superseded_by: None,
                    loop_count: None,
                    viewed_at: None,
                    event_time: None,
                };
                snap.sessions
                    .entry(meta.runtime)
                    .or_default()
                    .push(provisional);
            }
        }
    }

    let layout = corral_core::layout::LayoutStore::default_store().read_snapshot();
    let desktop_pinned = desktop_pinned_keys(&layout);
    let search_svc = corral_core::search_index::global_search_service();
    // Hydrate any desktop-pinned historical session that ranked beyond the 200-session window
    // so pinned sessions stay present in the sidebar without dropping out.
    if !desktop_pinned.is_empty() && search_svc.is_ready() {
        let mut present: HashSet<String> = snap
            .sessions
            .values()
            .flatten()
            .map(corral_core::snapshot::SnapshotSession::key)
            .collect();
        for pk in &desktop_pinned {
            if present.contains(pk) {
                continue;
            }
            if let Some(s) = search_svc.find_existing_snapshot_session(pk) {
                let short_key = format!("{}:{}", s.source, s.short_id);
                if visible(&s.source)
                    && scope_matches(&s.cwd)
                    && !is_session_tombstoned(&s.key(), &short_key)
                {
                    present.insert(s.key());
                    snap.sessions.entry(s.source.clone()).or_default().push(s);
                }
            }
        }
    }
    let active_runs = corral_core::control::load_active_runs();
    let attention_map =
        corral_core::attention::load_attention_map(&corral_core::paths::attention_db_path());
    let titles_map = load_cached_titles();

    // When a sidebar metadata search query `q` is provided, search across the complete
    // metadata catalog (no 200-session ceiling) merged with the fresh live/hosted overlay.
    let catalog_owned: Option<Vec<corral_core::snapshot::SnapshotSession>> = if !query.is_empty() {
        let overlay: Vec<corral_core::snapshot::SnapshotSession> = snap
            .sessions
            .values()
            .flatten()
            .filter(|s| visible(&s.source))
            .cloned()
            .collect();
        corral_core::search_index::global_search_service().complete_catalog_with_overlay(&overlay)
    } else {
        None
    };

    let mut all_rows: Vec<&corral_core::snapshot::SnapshotSession> =
        if let Some(ref full) = catalog_owned {
            full.iter()
                .filter(|s| visible(&s.source) && scope_matches(&s.cwd))
                .filter(|s| {
                    let short_key = format!("{}:{}", s.source, s.short_id);
                    !is_session_tombstoned(&s.key(), &short_key)
                })
                .filter(|s| !live_only || s.live || s.keepalive_name.is_some())
                .collect()
        } else {
            snap.sessions
                .values()
                .flatten()
                .filter(|s| visible(&s.source) && scope_matches(&s.cwd))
                .filter(|s| {
                    let short_key = format!("{}:{}", s.source, s.short_id);
                    !is_session_tombstoned(&s.key(), &short_key)
                })
                .filter(|s| !live_only || s.live || s.keepalive_name.is_some())
                .collect()
        };

    if !query.is_empty() {
        let terms: Vec<&str> = query.split_whitespace().collect();
        all_rows.retain(|s| {
            let key = s.key();
            let title = if s.time_source == "provisional" && s.path.is_empty() {
                s.fallback_title.clone()
            } else {
                resolve_session_title(
                    &key,
                    &titles_map,
                    s.native_title.as_deref(),
                    &s.fallback_title,
                )
            };
            let title_l = title.to_lowercase();
            let cwd_l = s.cwd.to_lowercase();
            let cwd_disp_l = s.cwd_display.to_lowercase();
            let src_l = s.source.to_lowercase();
            let id_l = s.id.to_lowercase();
            let first_u_l = s.first_user_msg.to_lowercase();
            let last_u_l = s.last_user_msg.to_lowercase();
            let last_a_l = s.last_agent_msg.to_lowercase();
            terms.iter().all(|term| {
                title_l.contains(term)
                    || cwd_l.contains(term)
                    || cwd_disp_l.contains(term)
                    || src_l.contains(term)
                    || id_l.contains(term)
                    || first_u_l.contains(term)
                    || last_u_l.contains(term)
                    || last_a_l.contains(term)
            })
        });
    }
    all_rows.sort_by(|a, b| b.effective_mtime().total_cmp(&a.effective_mtime()));
    let total = all_rows.len();

    let mut selected: Vec<&corral_core::snapshot::SnapshotSession> = Vec::with_capacity(cap);
    let mut seen: HashSet<String> = HashSet::new();
    let mut per_rt_count: HashMap<&str, usize> = HashMap::new();

    if query.is_empty() && !live_only {
        for s in &all_rows {
            let key = s.key();
            let short_key = format!("{}:{}", s.source, s.short_id);
            let rt_cnt = per_rt_count.entry(s.source.as_str()).or_insert(0);
            let resolved_att = corral_core::attention::resolve_session_attention(
                s,
                corral_core::attention::lookup_attention_row(&attention_map, s),
                active_runs
                    .get(&key)
                    .or_else(|| active_runs.get(&short_key)),
                now,
            );
            let has_priority_attention =
                matches!(resolved_att.attention, "waiting" | "working" | "unread");
            let acp_mgr = crate::acp_chat::global_acp_chat_manager();
            let acp_live = acp_mgr.has_warm_session(&key) || acp_mgr.has_active_turn(&key);
            let is_priority = desktop_pinned.contains(&key)
                || s.live
                || s.keepalive_name.is_some()
                || acp_live
                || has_priority_attention
                || *rt_cnt < 5;
            if is_priority && seen.insert(key) {
                *rt_cnt += 1;
                selected.push(*s);
            }
        }
    }
    for s in &all_rows {
        if selected.len() >= cap {
            break;
        }
        let key = s.key();
        if seen.insert(key) {
            selected.push(*s);
        }
    }
    selected.sort_by(|a, b| b.effective_mtime().total_cmp(&a.effective_mtime()));
    if req_limit > 0 && selected.len() > req_limit {
        selected.truncate(req_limit);
    }

    let mut items: Vec<Value> = selected
        .iter()
        .map(|s| {
            session_wire_payload(
                s,
                &layout.pinned_sessions,
                &active_runs,
                &attention_map,
                &titles_map,
                now,
            )
        })
        .collect();
    if only_coco {
        if !corral_core::coco_frontoffice::coco_enabled() {
            items.clear();
        } else if corral_core::coco_frontoffice::frontoffice_available() {
            items.retain(|v| {
                v.get("key").and_then(Value::as_str)
                    != Some(corral_core::coco_frontoffice::COCO_MAIN_SESSION_KEY)
            });
            items.insert(0, coco_main_wire_payload());
        }
    }
    let aliases = corral_core::scanner::resolve_hosted_aliases_with(&snap, &hosted);

    // Optional retained_keys reconciliation (matching legacy remote/sessions.py::_retained_snapshot).
    // Window absence (outside top-200) is NOT deletion: check the complete catalog and exact
    // parser lookup before reporting any key in `missing_keys`.
    let mut retained_sessions: Option<Vec<Value>> = None;
    let mut missing_keys: Option<Vec<String>> = None;
    if let Some(req_retained) = params.get("retained_keys").and_then(Value::as_array) {
        let mut by_key: HashMap<String, &corral_core::snapshot::SnapshotSession> = HashMap::new();
        for s in snap.sessions.values().flatten() {
            by_key.insert(s.key(), s);
        }
        let req_keys: Vec<&str> = req_retained
            .iter()
            .filter_map(Value::as_str)
            .take(100)
            .collect();
        let catalog_ready = search_svc.is_ready();
        let exact_opts = seshkit_core::parsers::ScanOptions {
            limit: 1,
            include_missing_cwd: true,
            home: corral_core::paths::home_dir(),
        };
        let (found_sessions, missing) = reconcile_retained_keys(
            &req_keys,
            &aliases,
            &by_key,
            catalog_ready,
            |key| {
                let short_key = short_key_from_canonical(key);
                is_session_tombstoned(key, &short_key)
            },
            |canonical| {
                if let Some(s) = search_svc.find_existing_snapshot_session(canonical) {
                    if is_active_runtime(&s.source) {
                        return Some(s);
                    }
                }
                let (rt, sid) = canonical.split_once(':')?;
                if !is_active_runtime(rt) || sid.is_empty() {
                    return None;
                }
                let parser = seshkit_core::parsers::parser_by_id(rt)?;
                let info = parser.find_exact_projected(sid, &exact_opts, false)?;
                Some(corral_core::snapshot::SnapshotSession::from_seshkit(
                    info, None, None,
                ))
            },
        );
        let found_payloads: Vec<Value> = found_sessions
            .iter()
            .filter(|s| visible(&s.source) && scope_matches(&s.cwd))
            .map(|s| {
                session_wire_payload(
                    s,
                    &layout.pinned_sessions,
                    &active_runs,
                    &attention_map,
                    &titles_map,
                    now,
                )
            })
            .collect();
        retained_sessions = Some(found_payloads);
        missing_keys = Some(missing);
    }

    let mut sig_hasher = DefaultHasher::new();
    for rt in &runtimes {
        rt.id.hash(&mut sig_hasher);
    }
    total.hash(&mut sig_hasher);
    layout.revision.hash(&mut sig_hasher);
    for (old_k, new_k) in &aliases {
        old_k.hash(&mut sig_hasher);
        new_k.hash(&mut sig_hasher);
    }
    for item in &items {
        item.get("key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .hash(&mut sig_hasher);
        item.get("mtime")
            .and_then(Value::as_f64)
            .map(|f| (f * 1000.0).round() as i64)
            .unwrap_or(0)
            .hash(&mut sig_hasher);
        item.get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .hash(&mut sig_hasher);
        item.get("attention")
            .and_then(Value::as_str)
            .unwrap_or("")
            .hash(&mut sig_hasher);
        item.get("marker")
            .and_then(Value::as_str)
            .unwrap_or("")
            .hash(&mut sig_hasher);
        item.get("needs_attention")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            .hash(&mut sig_hasher);
        item.get("live")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            .hash(&mut sig_hasher);
        item.get("hosted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            .hash(&mut sig_hasher);
        item.get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .hash(&mut sig_hasher);
        item.get("pinned")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            .hash(&mut sig_hasher);
        item.get("loop_count")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .hash(&mut sig_hasher);
        item.get("last_user")
            .and_then(Value::as_str)
            .unwrap_or("")
            .hash(&mut sig_hasher);
        item.get("last_agent")
            .and_then(Value::as_str)
            .unwrap_or("")
            .hash(&mut sig_hasher);
        item.get("last_msg_role")
            .and_then(Value::as_str)
            .unwrap_or("")
            .hash(&mut sig_hasher);
    }
    let version_sig = format!(
        "v2:{}:{}:{:016x}",
        total,
        layout.revision,
        sig_hasher.finish()
    );
    let since_version = params
        .get("since_version")
        .and_then(Value::as_str)
        .unwrap_or("");
    let has_more = total > items.len();
    let mut out = if !since_version.is_empty() && since_version == version_sig && query.is_empty() {
        json!({
            "version": version_sig,
            "revision": layout.revision,
            "unchanged": true,
            "has_more": has_more,
            "total": total,
            "aliases": aliases,
        })
    } else {
        json!({
            "version": version_sig,
            "revision": layout.revision,
            "unchanged": false,
            "has_more": has_more,
            "total": total,
            "aliases": aliases,
            "sessions": items,
        })
    };
    out["runtimes"] = json!(runtimes);
    if let Some(rs) = retained_sessions {
        out["retained_sessions"] = json!(rs);
    }
    if let Some(mk) = missing_keys {
        out["missing_keys"] = json!(mk);
    }
    if let Some(sig) = default_sig {
        let ver = out
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let cache = DEFAULT_SESSIONS_LIST_CACHE.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = cache.lock() {
            *guard = Some(CachedDefaultSessionsPayload {
                sig,
                built_at: Instant::now(),
                version: ver,
                payload: Arc::new(out.clone()),
            });
        }
    }
    out
}

fn short_key_from_canonical(key: &str) -> String {
    if let Some((rt, sid)) = key.split_once(':') {
        let short: String = sid.chars().take(8).collect();
        format!("{rt}:{short}")
    } else {
        key.to_string()
    }
}

fn reconcile_retained_keys<FTomb, FLookup>(
    req_retained: &[&str],
    aliases: &std::collections::BTreeMap<String, String>,
    by_key: &HashMap<String, &corral_core::snapshot::SnapshotSession>,
    catalog_ready: bool,
    is_tombstoned: FTomb,
    lookup_out_of_window: FLookup,
) -> (Vec<corral_core::snapshot::SnapshotSession>, Vec<String>)
where
    FTomb: Fn(&str) -> bool,
    FLookup: Fn(&str) -> Option<corral_core::snapshot::SnapshotSession>,
{
    let mut found_keys: HashSet<String> = HashSet::new();
    let mut found: Vec<corral_core::snapshot::SnapshotSession> = Vec::new();
    let mut missing: Vec<String> = Vec::new();

    for &rk in req_retained {
        let canonical = aliases.get(rk).map(String::as_str).unwrap_or(rk);
        if is_tombstoned(rk) || is_tombstoned(canonical) {
            missing.push(rk.to_string());
            continue;
        }
        if let Some(s) = by_key.get(canonical) {
            if found_keys.insert(s.key()) {
                found.push((*s).clone());
            }
            continue;
        }
        if let Some(s) = lookup_out_of_window(canonical) {
            if found_keys.insert(s.key()) {
                found.push(s);
            }
            continue;
        }
        if catalog_ready {
            missing.push(rk.to_string());
        }
    }

    (found, missing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn stub_snapshot_session(
        source: &str,
        id: &str,
        title: &str,
    ) -> corral_core::snapshot::SnapshotSession {
        corral_core::snapshot::SnapshotSession {
            source: source.into(),
            id: id.into(),
            short_id: id.chars().take(8).collect(),
            keepalive_name: None,
            path: format!("/tmp/{source}-{id}.jsonl"),
            cwd: "/tmp/corral".into(),
            cwd_display: "/tmp/corral".into(),
            mtime: 1795334774.0,
            display_time: "Nov 22".into(),
            time_source: "file_mtime".into(),
            event_time: None,
            file_mtime: 1795334774.0,
            size_bytes: 100,
            size_kb: 0.1,
            native_title: Some(title.into()),
            fallback_title: title.into(),
            status_tag: "✅已完成".into(),
            live: false,
            pid: None,
            pid_started_at: None,
            first_user_msg: "hi".into(),
            last_user_msg: "hi".into(),
            last_agent_msg: "ok".into(),
            last_msg_role: Some("assistant".into()),
            loop_count: Some(1),
            viewed_at: None,
            completion_id: String::new(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
        }
    }

    #[test]
    fn reconcile_retained_keys_hydrates_out_of_window_and_only_retires_confirmed_missing() {
        let in_window = stub_snapshot_session("antigravity", "recent-1", "Recent");
        let out_of_window = stub_snapshot_session(
            "antigravity",
            "5a586db7-616b-4c96-b51b-b6e8459e852f",
            "🎨 优化Agent TUI颜色与灰度",
        );
        let mut by_key = HashMap::new();
        by_key.insert(in_window.key(), &in_window);
        let aliases = BTreeMap::new();

        // Warm complete catalog: out-of-window session is found in catalog (NOT missing_keys!),
        // while a truly deleted/orphan key IS reported in missing_keys.
        let (found, missing) = reconcile_retained_keys(
            &[
                "antigravity:recent-1",
                "antigravity:5a586db7-616b-4c96-b51b-b6e8459e852f",
                "opencode:deadbeef",
                "antigravity:tombstoned-1",
            ],
            &aliases,
            &by_key,
            true,
            |k| k == "antigravity:tombstoned-1",
            |k| (k == out_of_window.key()).then(|| out_of_window.clone()),
        );
        let found_keys: Vec<String> = found.iter().map(|s| s.key()).collect();
        assert_eq!(
            found_keys,
            vec![
                "antigravity:recent-1".to_string(),
                "antigravity:5a586db7-616b-4c96-b51b-b6e8459e852f".to_string(),
            ]
        );
        assert_eq!(
            missing,
            vec![
                "opencode:deadbeef".to_string(),
                "antigravity:tombstoned-1".to_string(),
            ]
        );

        // Cold unready catalog: never falsely evict unverified keys; still evict tombstoned keys.
        let (found_cold, missing_cold) = reconcile_retained_keys(
            &[
                "antigravity:5a586db7-616b-4c96-b51b-b6e8459e852f",
                "antigravity:tombstoned-1",
            ],
            &aliases,
            &by_key,
            false,
            |k| k == "antigravity:tombstoned-1",
            |_| None,
        );
        assert!(found_cold.is_empty());
        assert_eq!(missing_cold, vec!["antigravity:tombstoned-1".to_string()]);
    }
}
