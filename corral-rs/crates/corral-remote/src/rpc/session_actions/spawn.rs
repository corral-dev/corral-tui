use super::handlers::notify_hosted_sessions_mutated;
use super::*;

pub(super) fn wait_for_startup_failure(socket: &str, tmux_name: &str) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(1);
    let min_alive_check = Instant::now() + Duration::from_millis(350);
    while Instant::now() < deadline {
        let out = std::process::Command::new(tmux_bin())
            .args([
                "-L",
                socket,
                "list-panes",
                "-t",
                tmux_name,
                "-F",
                "#{pane_dead} #{pane_dead_status}",
            ])
            .output();
        match out {
            Ok(o) if o.status.success() => {
                let text = String::from_utf8_lossy(&o.stdout);
                let first = text.lines().next().unwrap_or("").trim();
                let mut parts = first.split_whitespace();
                let dead = parts.next().unwrap_or("0") == "1";
                let code = parts.next().unwrap_or("0");
                if dead {
                    let cap = std::process::Command::new(tmux_bin())
                        .args(["-L", socket, "capture-pane", "-p", "-t", tmux_name])
                        .output()
                        .ok()
                        .map(|c| String::from_utf8_lossy(&c.stdout).into_owned())
                        .unwrap_or_default();
                    let last_line = cap
                        .lines()
                        .map(str::trim)
                        .rfind(|l| !l.is_empty())
                        .unwrap_or("");
                    let _ = corral_core::scanner::kill_tmux_session_and_reap(socket, tmux_name);
                    if code != "0" {
                        if last_line.is_empty() {
                            return Err(format!("assistant exited immediately (code {code})"));
                        }
                        return Err(format!(
                            "assistant exited immediately (code {code}): {last_line}"
                        ));
                    }
                    return Ok(());
                }
                if Instant::now() >= min_alive_check {
                    let cap = std::process::Command::new(tmux_bin())
                        .args(["-L", socket, "capture-pane", "-p", "-t", tmux_name])
                        .output()
                        .ok()
                        .map(|c| String::from_utf8_lossy(&c.stdout).into_owned())
                        .unwrap_or_default();
                    if cap.lines().any(|l| !l.trim().is_empty()) {
                        break;
                    }
                }
            }
            _ => break,
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = std::process::Command::new(tmux_bin())
        .args([
            "-L",
            socket,
            "set-option",
            "-p",
            "-t",
            tmux_name,
            "remain-on-exit",
            "off",
        ])
        .status();
    Ok(())
}

pub(super) fn verify_pane_absent_after_kill(socket: &str, pane: &str) -> bool {
    let deadline = Instant::now() + Duration::from_millis(600);
    while Instant::now() < deadline {
        let status = std::process::Command::new(tmux_bin())
            .args(["-L", socket, "has-session", "-t", pane])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        match status {
            Ok(s) if !s.success() => return true,
            Err(_) => return false,
            Ok(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    false
}

/// Fast non-blocking variant for `session.new` and `session.setModel` respawns:
/// returns immediately once tmux spawns the detached pane instead of blocking
/// 350-1000ms in `wait_for_startup_failure` while the agent TUI boots.
pub(crate) fn spawn_hosted_tmux_fast(
    runtime: &str,
    ident: &str,
    cwd: &str,
    argv: &[String],
    theme: Option<&[u8]>,
) -> Result<String, String> {
    spawn_hosted_tmux_inner(runtime, ident, cwd, argv, theme, false)
}

pub(super) fn configured_tmux_sockets() -> &'static Mutex<HashSet<String>> {
    static SOCKETS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SOCKETS.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(super) const FRESH_PANE_SETTLE_WINDOW: Duration = Duration::from_secs(10);

pub(super) fn freshly_spawned_panes() -> &'static Mutex<HashMap<String, Instant>> {
    static PANES: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    PANES.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn mark_pane_freshly_spawned(pane: &str) {
    let mut guard = freshly_spawned_panes()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    guard.retain(|_, ts| now.duration_since(*ts) < FRESH_PANE_SETTLE_WINDOW);
    guard.insert(pane.to_string(), now);
}

pub(super) fn take_freshly_spawned_pane(pane: &str) -> bool {
    let mut guard = freshly_spawned_panes()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match guard.remove(pane) {
        Some(ts) => ts.elapsed() < FRESH_PANE_SETTLE_WINDOW,
        None => false,
    }
}

pub(super) const INITIAL_PROMPT_BUSY_WINDOW: Duration = Duration::from_secs(60);

pub(super) fn initial_prompt_busy_panes() -> &'static Mutex<HashMap<String, Instant>> {
    static BUSY: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    BUSY.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn mark_pane_initial_prompt_busy(pane: &str) {
    let mut guard = initial_prompt_busy_panes()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    guard.retain(|_, ts| now.duration_since(*ts) < INITIAL_PROMPT_BUSY_WINDOW);
    guard.insert(pane.to_string(), now);
}

pub(crate) fn is_pane_initial_prompt_busy(pane: &str) -> bool {
    let mut guard = initial_prompt_busy_panes()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match guard.get(pane).copied() {
        Some(ts) if ts.elapsed() < INITIAL_PROMPT_BUSY_WINDOW => true,
        Some(_) => {
            guard.remove(pane);
            false
        }
        None => false,
    }
}

/// Grace window after `deliver_chat_text` succeeds so background model-switch
/// flushes cannot race ahead of `session-attention.sqlite3` / scanner updates
/// and kill a hosted pane right as the agent starts a new turn.
const INPUT_SUBMIT_BUSY_GRACE: Duration = Duration::from_secs(12);

fn in_flight_input_panes() -> &'static Mutex<HashMap<String, usize>> {
    static IN_FLIGHT: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    IN_FLIGHT.get_or_init(|| Mutex::new(HashMap::new()))
}

fn recent_input_submit_panes() -> &'static Mutex<HashMap<String, Instant>> {
    static RECENT: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    RECENT.get_or_init(|| Mutex::new(HashMap::new()))
}

/// RAII guard marking a hosted tmux pane busy while `input.text` (`submit: true`)
/// is actively delivering a prompt, extending into a short post-submit grace
/// window once delivery succeeds so concurrent `session.setModel` or background
/// `flush_all_idle_pending_model_switches` never kills an active turn.
pub(crate) struct PaneInputBusyGuard {
    pane: String,
    submitted: bool,
}

impl PaneInputBusyGuard {
    pub(crate) fn mark_submitted(&mut self) {
        self.submitted = true;
    }
}

impl Drop for PaneInputBusyGuard {
    fn drop(&mut self) {
        if self.submitted {
            let mut recent = recent_input_submit_panes()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            recent.retain(|_, ts| now.duration_since(*ts) < INPUT_SUBMIT_BUSY_GRACE);
            recent.insert(self.pane.clone(), now);
        }
        let mut guard = in_flight_input_panes()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(count) = guard.get_mut(&self.pane) {
            if *count <= 1 {
                guard.remove(&self.pane);
            } else {
                *count -= 1;
            }
        }
    }
}

pub(crate) fn begin_pane_input_busy(pane: &str) -> PaneInputBusyGuard {
    let mut guard = in_flight_input_panes()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard.entry(pane.to_string()).or_insert(0) += 1;
    PaneInputBusyGuard {
        pane: pane.to_string(),
        submitted: false,
    }
}

pub(crate) fn is_pane_input_busy(pane: &str) -> bool {
    if is_pane_initial_prompt_busy(pane) {
        return true;
    }
    if in_flight_input_panes()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(pane)
        .copied()
        .unwrap_or(0)
        > 0
    {
        return true;
    }
    let mut recent = recent_input_submit_panes()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match recent.get(pane).copied() {
        Some(ts) if ts.elapsed() < INPUT_SUBMIT_BUSY_GRACE => true,
        Some(_) => {
            recent.remove(pane);
            false
        }
        None => false,
    }
}

pub(super) fn spawn_hosted_tmux(
    runtime: &str,
    ident: &str,
    cwd: &str,
    argv: &[String],
    theme: Option<&[u8]>,
) -> Result<String, String> {
    spawn_hosted_tmux_inner(runtime, ident, cwd, argv, theme, true)
}

pub(super) fn spawn_hosted_tmux_inner(
    runtime: &str,
    ident: &str,
    cwd: &str,
    argv: &[String],
    theme: Option<&[u8]>,
    wait_for_startup: bool,
) -> Result<String, String> {
    if argv.is_empty() {
        return Err("empty launch argv".to_string());
    }
    let tmux_name = format!("corral-{runtime}-{ident}");
    let effective_cwd = if Path::new(cwd).is_dir() {
        cwd.to_string()
    } else {
        corral_core::paths::home_dir().display().to_string()
    };
    let (bound_argv, identity_env) =
        corral_core::identity::hosted_identity_bindings(runtime, argv, &effective_cwd, ident);
    let socket = corral_core::paths::socket_for_session_name(&tmux_name);
    let conf_path = corral_tmux::prepare_keepalive_server(&socket);
    let theme_env = crate::terminal::theme_env_pairs(theme);
    let status = corral_tmux::tmux_cmd_for_socket(&socket)
        .arg("-f")
        .arg(&conf_path)
        .args([
            "new-session",
            "-d",
            "-s",
            &tmux_name,
            "-x",
            "120",
            "-y",
            "36",
            "-c",
            &effective_cwd,
            "-e",
            &format!("CORRAL_RUNTIME={runtime}"),
            "-e",
            &format!("CORRAL_SESSION_ID={ident}"),
        ])
        .args(&theme_env)
        .args(&identity_env)
        .arg("--")
        .args(&bound_argv)
        .status()
        .map_err(|e| format!("failed spawning hosted tmux session: {e}"))?;
    if !status.success() {
        return Err("failed spawning hosted tmux session".to_string());
    }
    let needs_socket_init = {
        let mut guard = configured_tmux_sockets()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(socket.clone())
    };
    if needs_socket_init {
        let _ = corral_tmux::ensure_truecolor_on_socket(&socket);
        ensure_manual_window_size(&socket);
    }
    if let Some(report) = theme {
        if wait_for_startup {
            crate::terminal::send_theme_to_pane(&tmux_name, report);
        } else {
            let pane_for_theme = tmux_name.clone();
            let report_owned = report.to_vec();
            let _ = std::thread::Builder::new()
                .name("corral-theme".to_string())
                .spawn(move || {
                    crate::terminal::send_theme_to_pane(&pane_for_theme, &report_owned);
                });
        }
    }
    if wait_for_startup {
        let _ = corral_tmux::tmux_cmd_for_socket(&socket)
            .args(["set-option", "-p", "-t", &tmux_name, "remain-on-exit", "on"])
            .status();
        wait_for_startup_failure(&socket, &tmux_name)?;
    } else {
        mark_pane_freshly_spawned(&tmux_name);
    }
    Ok(tmux_name)
}

/// Maximum time `input.*` waits for a freshly auto-resumed pane's TUI to
/// finish drawing its startup banner before injecting text (leaves comfortable
/// headroom inside the Apple client's 20-second RPC timeout).
pub(super) const RESUME_INPUT_SETTLE_MAX_WAIT: Duration = Duration::from_secs(12);
pub(super) const RESUME_INPUT_SETTLE_POLL: Duration = Duration::from_millis(250);
pub(super) const RESUME_INPUT_SETTLE_STABLE_POLLS: usize = 4;

pub(crate) fn per_key_resume_lock(canonical_key: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() > 256 {
        guard.retain(|_, v| Arc::strong_count(v) > 1);
    }
    guard
        .entry(canonical_key.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Waits for a freshly auto-resumed tmux pane to finish printing its startup
/// banner and settle (unchanged non-empty screen for ~1 s, bounded by
/// `max_wait`) so the first pasted message or Enter key is not swallowed while
/// the assistant is still initializing (`REMOTE_KNOWLEDGE_BASE.md` /
/// `MOBILE_REMOTE_DATA_PLANE_DESIGN.md` §11).
///
/// Fails fast if the resumed pane exits before becoming ready. If `max_wait`
/// expires while the pane is still alive (e.g. a live spinner or clock),
/// returns `Ok(())` so delivery proceeds without error.
pub(super) fn wait_for_resumed_pane_ready(pane: &str, max_wait: Duration) -> Result<(), String> {
    let socket = corral_core::paths::socket_for_session_name(pane);
    wait_for_resumed_pane_ready_on_socket(&socket, pane, max_wait, RESUME_INPUT_SETTLE_POLL)
}

pub(super) fn wait_for_resumed_pane_ready_on_socket(
    socket: &str,
    pane: &str,
    max_wait: Duration,
    poll_interval: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + max_wait;
    let mut last_screen: Option<String> = None;
    let mut stable_polls: usize = 0;

    while Instant::now() < deadline {
        let out = std::process::Command::new(tmux_bin())
            .args([
                "-L",
                socket,
                "list-panes",
                "-t",
                pane,
                "-F",
                "#{pane_dead} #{pane_dead_status}",
            ])
            .output();
        match out {
            Ok(o) if o.status.success() => {
                let text = String::from_utf8_lossy(&o.stdout);
                let first = text.lines().next().unwrap_or("").trim();
                let mut parts = first.split_whitespace();
                let dead = parts.next().unwrap_or("0") == "1";
                let code = parts.next().unwrap_or("0");
                if dead {
                    return Err(format!(
                        "resumed session exited before becoming ready (code {code})"
                    ));
                }
            }
            Ok(_) => {
                return Err("resumed session exited before becoming ready".to_string());
            }
            Err(e) => {
                return Err(format!("failed checking resumed session liveness: {e}"));
            }
        }

        let cap = std::process::Command::new(tmux_bin())
            .args(["-L", socket, "capture-pane", "-p", "-t", pane])
            .output()
            .ok()
            .filter(|c| c.status.success())
            .map(|c| String::from_utf8_lossy(&c.stdout).trim().to_string())
            .unwrap_or_default();

        if !cap.is_empty() {
            if last_screen.as_deref() == Some(cap.as_str()) {
                stable_polls += 1;
                if stable_polls >= RESUME_INPUT_SETTLE_STABLE_POLLS {
                    return Ok(());
                }
            } else {
                last_screen = Some(cap);
                stable_polls = 0;
            }
        } else {
            last_screen = None;
            stable_polls = 0;
        }

        std::thread::sleep(poll_interval);
    }

    Ok(())
}

/// Ensures `key` has a live hosted tmux pane, auto-resuming a stopped session
/// when possible. Returns `(pane_name, resumed_now)` where `resumed_now` is
/// `true` only when this call freshly spawned the tmux pane.
pub(super) fn ensure_hosted_pane_for_input(
    key: &str,
    ctx: Option<&RpcContext>,
    theme: Option<&[u8]>,
) -> Result<(String, bool), (&'static str, String)> {
    if let Some(existing) = find_hosted_pane_for_key(key) {
        return Ok((existing, false));
    }
    if key.starts_with("shell:") {
        return Err(("not_found", "session is not hosted in tmux".to_string()));
    }
    let canonical = resolve_canonical_session_key(key);
    let key_lock = per_key_resume_lock(&canonical);
    let _guard = key_lock.lock().unwrap_or_else(|e| e.into_inner());

    if let Some(existing) =
        find_hosted_pane_for_key(key).or_else(|| find_hosted_pane_for_key(&canonical))
    {
        return Ok((existing, false));
    }

    // Release any warm chat-mode ACP process before spawning tmux resume so
    // the two backends never contend on the same native session.
    crate::acp_chat::global_acp_chat_manager().release_for_handover(&canonical);

    let (runtime, sid) = canonical
        .split_once(':')
        .ok_or_else(|| ("usage_error", "key must be <runtime>:<id>".to_string()))?;
    if !is_active_runtime(runtime) {
        return Err((
            "usage_error",
            format!("unsupported or dormant runtime: {runtime}"),
        ));
    }
    let resolved = corral_core::search_index::global_search_service()
        .find_session_info(&canonical)
        .or_else(|| {
            let opts = seshkit_core::parsers::ScanOptions {
                limit: 500,
                include_missing_cwd: true,
                home: corral_core::paths::home_dir(),
            };
            seshkit_core::commands::resolve_ref(&canonical, &opts).ok()
        });
    let default_home = corral_core::paths::home_dir().display().to_string();
    let cwd = resolved
        .as_ref()
        .map(|r| r.cwd.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or(default_home);
    let path = resolved
        .as_ref()
        .map(|r| r.path.clone())
        .unwrap_or_default();
    let mut argv = corral_core::control::prepare_resume_argv(runtime, sid, &path, &cwd)
        .map_err(|error| ("unavailable", error.message))?;
    let (sw_extra, sw_model, sw_effort, from_pending) =
        crate::model_switch::resolve_resume_switch_flags(runtime, sid, &path);
    if !sw_extra.is_empty() {
        argv = crate::model_switch::apply_switch_argv_to_plan(runtime, argv, &sw_extra);
    }
    let ident = disambiguated_tmux_ident(runtime, sid);
    let tmux_name =
        spawn_hosted_tmux(runtime, &ident, &cwd, &argv, theme).map_err(|m| ("unavailable", m))?;
    if from_pending {
        crate::model_switch::clear_pending_switch(runtime, sid);
        crate::model_switch::record_switch_override(
            runtime,
            sid,
            sw_model.as_deref(),
            sw_effort.as_deref(),
        );
    }
    notify_hosted_sessions_mutated(ctx);
    Ok((tmux_name, true))
}

/// Computes a tmux session ident from `sid` that avoids 8-char timestamp-prefix
/// collisions across OpenCode (`ses_<ts>...`) and Codex (UUIDv7 `<ts>-...`) panes.
pub(crate) fn disambiguated_tmux_ident(runtime: &str, sid: &str) -> String {
    let base_ident: String = sid
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    let candidate = format!("corral-{runtime}-{base_ident}");
    let hosted_now = crate::rpc::cached_hosted_tmux_sessions(true);
    if !hosted_now.iter().any(|h| h.tmux_name == candidate) {
        return base_ident;
    }
    let extended: String = sid
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(20)
        .collect();
    if extended != base_ident
        && !hosted_now
            .iter()
            .any(|h| h.tmux_name == format!("corral-{runtime}-{extended}"))
    {
        return extended;
    }
    let tail: String = sid
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .rev()
        .take(6)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("{base_ident}{tail}")
}

/// Hands a 0-turn empty ACP session (no native transcript on disk yet) over to
/// a fresh hosted tmux pane whose ident matches `meta.native_id` so subsequent
/// `terminal.*` and `session.*` RPCs resolve the pane via `find_hosted_pane_for_key`,
/// while carrying any model/effort selected before Terminal switch.
pub(crate) fn spawn_tmux_for_empty_acp_handover(
    meta: &crate::acp_chat::AcpWarmSessionMeta,
    ctx: Option<&RpcContext>,
    theme: Option<&[u8]>,
) -> Result<String, String> {
    let abs_cwd = Path::new(&meta.cwd)
        .is_absolute()
        .then_some(meta.cwd.as_str());
    let mut argv = seshctl_core::runtime::build_create_plan(
        &meta.runtime,
        abs_cwd,
        &seshctl_core::runtime::CreatePlanOptions {
            auto_approve: true,
            ..Default::default()
        },
    )
    .ok()
    .map(|p| p.argv)
    .or_else(|| corral_core::control::build_create_argv(&meta.runtime, &meta.cwd))
    .ok_or_else(|| format!("unsupported or unavailable runtime: {}", meta.runtime))?;
    let (sw_extra, sw_model, sw_effort, from_pending) =
        crate::model_switch::resolve_resume_switch_flags(&meta.runtime, &meta.native_id, "");
    if !sw_extra.is_empty() {
        argv = crate::model_switch::apply_switch_argv_to_plan(&meta.runtime, argv, &sw_extra);
    }
    let ident = disambiguated_tmux_ident(&meta.runtime, &meta.native_id);
    let tmux_name = spawn_hosted_tmux(&meta.runtime, &ident, &meta.cwd, &argv, theme)?;
    if from_pending {
        crate::model_switch::clear_pending_switch(&meta.runtime, &meta.native_id);
        crate::model_switch::record_switch_override(
            &meta.runtime,
            &meta.native_id,
            sw_model.as_deref(),
            sw_effort.as_deref(),
        );
    }
    notify_hosted_sessions_mutated(ctx);
    Ok(tmux_name)
}

pub(crate) fn auto_resume_hosted_session(
    key: &str,
    ctx: Option<&RpcContext>,
    theme: Option<&[u8]>,
) -> Result<String, String> {
    ensure_hosted_pane_for_input(key, ctx, theme)
        .map(|(pane, _)| pane)
        .map_err(|(_, msg)| msg)
}

pub(super) fn fresh_short_ident() -> String {
    let mut rand_bytes = [0u8; 4];
    let _ = getrandom::getrandom(&mut rand_bytes);
    format!("{:08x}", u32::from_be_bytes(rand_bytes))
}

pub(crate) fn clone_cursor_session_dir(src_path: &str) -> Option<(String, PathBuf)> {
    let (new_id, ret_path) =
        corral_core::control::fork::clone_cursor_session_with_suffix(src_path, "", " (copy)")
            .ok()?;
    let dst_dir = if ret_path.is_dir() {
        ret_path
    } else {
        ret_path.parent()?.to_path_buf()
    };
    Some((new_id, dst_dir))
}

pub(super) fn clone_opencode_session_id(db_path: &Path, source_id: &str) -> Option<String> {
    corral_core::control::fork::clone_opencode_session(&db_path.to_string_lossy(), source_id, "")
        .ok()
}

pub(super) fn opencode_supports_fork_flag() -> bool {
    corral_core::control::fork::opencode_supports_fork("opencode")
}

pub(super) fn build_native_fork_plan(
    source_rt: &str,
    source_sid: &str,
    info: &seshkit_core::models::SessionInfo,
    cwd: &str,
) -> Option<(String, Vec<String>)> {
    match source_rt {
        "pi" if !Path::new(&info.path).is_file() => None,
        "claude" | "codex" | "pi" => {
            let id = if source_rt == "codex" {
                source_sid
            } else {
                &info.id
            };
            let argv = corral_core::control::prepare_fork_argv(
                source_rt,
                id,
                &info.path,
                cwd,
                source_rt != "codex",
            )
            .ok()?;
            Some((fresh_short_ident(), argv))
        }
        "opencode" if opencode_supports_fork_flag() => {
            let argv =
                corral_core::control::prepare_fork_argv(source_rt, &info.id, &info.path, cwd, true)
                    .ok()?;
            Some((fresh_short_ident(), argv))
        }
        "opencode" => {
            let db_path = if !info.path.is_empty() && Path::new(&info.path).is_file() {
                PathBuf::from(&info.path)
            } else {
                corral_core::paths::home_dir()
                    .join(".local")
                    .join("share")
                    .join("opencode")
                    .join("opencode.db")
            };
            let cloned_id = clone_opencode_session_id(&db_path, &info.id)?;
            let argv = corral_core::control::prepare_resume_argv(
                "opencode",
                &cloned_id,
                &db_path.display().to_string(),
                cwd,
            )
            .ok()?;
            Some((cloned_id, argv))
        }
        "cursor" => {
            let (cloned_id, dst_dir) = clone_cursor_session_dir(&info.path)?;
            let argv = corral_core::control::build_resume_argv(
                "cursor",
                &cloned_id,
                &dst_dir.display().to_string(),
                cwd,
            )?;
            Some((cloned_id, argv))
        }
        _ => None,
    }
}

/// Verifies that an explicitly requested `session.new` working directory falls
/// within a known project root or `cwd_whitelist` (matching `REMOTE_KNOWLEDGE_BASE.md`).
pub(crate) fn assert_cwd_allowed(
    cwd: &str,
    known_projects: &[String],
    whitelist: &[String],
) -> Result<(), String> {
    let expand = |raw: &str| -> PathBuf {
        let trimmed = raw.trim();
        let home = corral_core::paths::home_dir();
        if trimmed == "~" {
            home
        } else if let Some(rest) = trimmed.strip_prefix("~/") {
            home.join(rest)
        } else {
            PathBuf::from(trimmed)
        }
    };
    let target = std::fs::canonicalize(expand(cwd))
        .map_err(|_| format!("invalid or missing project directory: {cwd}"))?;
    if !target.is_dir() {
        return Err(format!("project path is not a directory: {cwd}"));
    }
    for root in known_projects.iter().chain(whitelist.iter()) {
        if root.trim().is_empty() {
            continue;
        }
        if let Ok(allowed) = std::fs::canonicalize(expand(root)) {
            if target == allowed || target.starts_with(&allowed) {
                return Ok(());
            }
        }
    }
    Err(format!(
        "directory is not in known projects or cwd_whitelist: {}",
        target.display()
    ))
}

pub(crate) fn spawn_session_with_options(
    runtime: &str,
    cwd: &str,
    model: Option<&str>,
    effort: Option<&str>,
    extra_args: &[String],
    initial_prompt: Option<&str>,
    theme: Option<&[u8]>,
) -> Result<Value, (&'static str, String)> {
    let resolved = corral_core::custom_runtimes::resolve_runtime_target(None, runtime)
        .map_err(|e| ("usage_error", e.to_string()))?;
    let base_runtime = resolved.base_runtime.as_str();
    let custom_runtime_id = resolved.custom.as_ref().map(|c| c.id.clone());

    let caller_model = model.map(str::trim).filter(|s| !s.is_empty());
    let caller_effort = effort.map(str::trim).filter(|s| !s.is_empty());
    let custom_model = resolved.custom.as_ref().map(|c| c.model.as_str());
    let custom_effort = resolved.custom.as_ref().and_then(|c| c.effort.as_deref());
    let eff_model = caller_model.or(custom_model);
    let eff_effort = caller_effort.or(custom_effort);

    let abs_cwd = Path::new(cwd).is_absolute().then_some(cwd);
    let has_initial_prompt = initial_prompt.map(str::trim).is_some_and(|s| !s.is_empty());
    let mut combined_extra = if has_initial_prompt {
        seshctl_core::runtime::owned_terminal_args(base_runtime)
    } else {
        Vec::new()
    };
    if let Some(ref custom) = resolved.custom {
        for arg in &custom.extra_args {
            if !combined_extra.contains(arg) {
                combined_extra.push(arg.clone());
            }
        }
    }
    for arg in extra_args {
        if !combined_extra.contains(arg) {
            combined_extra.push(arg.clone());
        }
    }

    let mut argv = seshctl_core::runtime::build_create_plan(
        base_runtime,
        abs_cwd,
        &seshctl_core::runtime::CreatePlanOptions {
            model: None,
            auto_approve: true,
            extra_args: &combined_extra,
            ..Default::default()
        },
    )
    .ok()
    .map(|p| p.argv)
    .or_else(|| corral_core::control::build_create_argv(base_runtime, cwd))
    .ok_or_else(|| {
        (
            "usage_error",
            format!("unsupported or unavailable runtime: {base_runtime}"),
        )
    })?;

    // Apply model and effort together so runtimes with joint variant slugs
    // (e.g. antigravity) resolve the exact target variant; fall back to saved
    // runtime defaults only when neither was supplied by caller or preset.
    let mut launched_model = eff_model.map(str::to_string);
    let mut launched_effort = eff_effort.map(str::to_string);
    if eff_model.is_some() || eff_effort.is_some() {
        let model_flags = if base_runtime == "opencode" {
            eff_model
                .map(|m| vec!["--model".to_string(), m.to_string()])
                .unwrap_or_default()
        } else {
            crate::model_switch::build_resume_extra_argv(base_runtime, eff_model, eff_effort)
        };
        argv = crate::model_switch::apply_switch_argv_to_plan(base_runtime, argv, &model_flags);
    } else {
        let (extra, saved_m, saved_e) =
            crate::model_switch::resolve_remembered_launch_flags(base_runtime);
        if !extra.is_empty() {
            argv = crate::model_switch::apply_switch_argv_to_plan(base_runtime, argv, &extra);
            launched_model = saved_m;
            launched_effort = saved_e;
        }
    }

    let mut rand_bytes = [0u8; 4];
    let _ = getrandom::getrandom(&mut rand_bytes);
    let ident = format!("{:08x}", u32::from_be_bytes(rand_bytes));
    let tmux_name = spawn_hosted_tmux_fast(base_runtime, &ident, cwd, &argv, theme)
        .map_err(|msg| ("unavailable", msg))?;

    if let Some(prompt_text) = initial_prompt.map(str::trim).filter(|s| !s.is_empty()) {
        mark_pane_initial_prompt_busy(&tmux_name);
        let pane_clone = tmux_name.clone();
        let text_clone = prompt_text.to_string();
        let runtime_clone = base_runtime.to_string();
        std::thread::spawn(move || {
            let backend = corral_core::control::bound_asc_backend(&pane_clone);
            let _ = backend.submit_text_verified(&pane_clone, &text_clone, &runtime_clone, true);
        });
    }

    if launched_model.is_some() || launched_effort.is_some() {
        crate::model_switch::record_switch_override(
            base_runtime,
            &ident,
            launched_model.as_deref(),
            launched_effort.as_deref(),
        );
    }
    let (cur_model, cur_effort) =
        crate::model_switch::resolve_session_model(base_runtime, &ident, "");

    let key = format!("{base_runtime}:{ident}");
    crate::message_cache::global_message_cache().mark_fresh_placeholder(&key);
    let now = now_unix_f64();
    let initial_attention = if has_initial_prompt {
        "working"
    } else {
        "none"
    };
    let initial_marker = if has_initial_prompt { "working" } else { "" };
    let mut session = json!({
        "key": key,
        "runtime": base_runtime,
        "id": ident,
        "short_id": ident,
        "corral_id": "",
        "title": format!("{} · 新会话", runtime_display_name(base_runtime)),
        "cwd": cwd,
        "cwd_display": cwd_display_for(cwd),
        "mtime": now,
        "time": "just now",
        "size_kb": 0.0,
        "status": "",
        "live": true,
        "hosted": true,
        "keepalive_name": tmux_name,
        "attention": initial_attention,
        "marker": initial_marker,
        "needs_attention": true,
        "last_user": initial_prompt.unwrap_or(""),
        "last_agent": "",
        "completion_id": "",
        "model": cur_model,
        "reasoning_level": cur_effort,
        "rich": true,
        "pinned": false,
    });
    if let Some(ref cr) = custom_runtime_id {
        session
            .as_object_mut()
            .unwrap()
            .insert("custom_runtime".into(), Value::String(cr.clone()));
    }
    Ok(json!({ "session": session }))
}

pub(crate) use corral_core::control::steering::{choose_input_submit_key, input_submit_key};

/// Chat-mode text delivery into a hosted pane with steering semantics.
#[cfg(test)]
pub(super) fn submit_input_text(
    backend: &seshctl_core::terminal::TmuxBackend,
    pane: &str,
    text: &str,
    runtime: &str,
    submit: bool,
    attention: impl FnOnce() -> Option<String>,
) -> Result<(), seshctl_core::errors::ControlError> {
    let submit_key = input_submit_key(runtime, attention);
    backend.submit_text_verified_with_key(pane, text, runtime, submit, submit_key)
}
