//! Pure-Rust in-process multi-runtime session scanner backed by `seshkit-core`
//! and live Corral tmux keepalive session matching.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use seshkit_core::parsers::{registered_parsers, ScanOptions};

use crate::paths::{
    attention_db_path, home_dir, titles_path, KEEPALIVE_SOCKET, LEGACY_KEEPALIVE_SOCKET,
};
use crate::snapshot::{
    load_titles, load_viewed_at, SidebarSnapshot, SnapshotSession, SNAPSHOT_SCHEMA_VERSION,
};

/// Active 6-runtime product allowlist (hides dormant `kimi` by default).
pub const ACTIVE_RUNTIMES: &[&str] =
    &["claude", "codex", "opencode", "cursor", "pi", "antigravity"];

#[derive(Clone, Debug)]
pub struct HostedTmuxSession {
    pub tmux_name: String,
    pub runtime: String,
    pub ident: String,
    pub cwd: String,
    pub created_ts: f64,
    pub activity_ts: f64,
    pub pane_pid: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct ScanConfig {
    pub limit_per_runtime: usize,
    pub include_missing_cwd: bool,
    pub include_loop_count: bool,
    pub home: PathBuf,
    pub attention_db: PathBuf,
    pub titles_path: PathBuf,
    pub runtimes_filter: Option<Vec<String>>,
}

impl Default for ScanConfig {
    fn default() -> Self {
        Self {
            limit_per_runtime: 200,
            include_missing_cwd: true,
            include_loop_count: true,
            home: home_dir(),
            attention_db: attention_db_path(),
            titles_path: titles_path(),
            runtimes_filter: None,
        }
    }
}

fn tmux_bin() -> &'static str {
    crate::paths::resolve_tmux_bin()
}

pub fn parse_hosted_session_name(name: &str) -> Option<(String, String)> {
    let rest = if let Some(after_seshctl) = name.strip_prefix("seshctl-") {
        // SeshCtl hosted naming: `seshctl-<namespace>-<runtime>-<id8>`
        // (e.g. `seshctl-corral-pi-fc0a3356` or `seshctl-default-codex-abcdef12`).
        let (ns, after_ns) = after_seshctl.split_once('-')?;
        if ns.is_empty() {
            return None;
        }
        after_ns
    } else {
        name.strip_prefix("corral-")
            .or_else(|| name.strip_prefix("pickup-"))
            .or_else(|| name.strip_prefix("sc-"))?
    };
    let (runtime, ident) = rest.split_once('-')?;
    if runtime.is_empty() || ident.is_empty() {
        return None;
    }
    Some((runtime.to_string(), ident.to_string()))
}

#[cfg(unix)]
fn tmux_socket_exists(socket: &str) -> bool {
    if socket.contains('/') {
        return Path::new(socket).exists();
    }
    let tmp_dir = std::env::var("TMUX_TMPDIR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "/tmp".to_string());
    // SAFETY: `geteuid()` is always safe to call on Unix.
    let uid = unsafe { libc::geteuid() };
    let sock_path = PathBuf::from(tmp_dir)
        .join(format!("tmux-{uid}"))
        .join(socket);
    sock_path.exists()
}

#[cfg(not(unix))]
fn tmux_socket_exists(_socket: &str) -> bool {
    true
}

fn is_benign_tmux_empty_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("no server running")
        || lower.contains("can't find")
        || lower.contains("no sessions")
        || lower.contains("failed to connect")
        || lower.contains("no such file or directory")
}

pub fn try_list_hosted_tmux_sessions() -> Result<Vec<HostedTmuxSession>, String> {
    let sockets = match std::env::var("CORRAL_TMUX_SOCKET") {
        Ok(explicit) if !explicit.trim().is_empty() => vec![explicit.trim().to_string()],
        _ => vec![
            KEEPALIVE_SOCKET.to_string(),
            LEGACY_KEEPALIVE_SOCKET.to_string(),
        ],
    };

    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut first_error: Option<String> = None;
    for socket in sockets {
        if !tmux_socket_exists(&socket) {
            continue;
        }
        let output = match Command::new(tmux_bin())
            .args([
                "-L",
                &socket,
                "list-sessions",
                "-F",
                "#{session_name}\t#{session_created}\t#{session_activity}\t#{pane_current_path}\t#{pane_pid}",
            ])
            .output()
        {
            Ok(o) => o,
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(format!("tmux spawn failed on socket {socket}: {err}"));
                }
                continue;
            }
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !is_benign_tmux_empty_error(&stderr) && first_error.is_none() {
                first_error = Some(format!(
                    "tmux list-sessions failed on socket {socket}: {}",
                    stderr.trim()
                ));
            }
            continue;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            let mut parts = line.splitn(5, '\t');
            let name = parts.next().unwrap_or("").trim();
            if name.is_empty() || !seen.insert(name.to_string()) {
                continue;
            }
            let created_ts = parts
                .next()
                .unwrap_or("0")
                .trim()
                .parse::<f64>()
                .unwrap_or(0.0);
            let activity_ts = parts
                .next()
                .unwrap_or("0")
                .trim()
                .parse::<f64>()
                .unwrap_or(0.0);
            let cwd = parts.next().unwrap_or("").trim().to_string();
            let pane_pid = parts
                .next()
                .and_then(|p| p.trim().parse::<u32>().ok())
                .filter(|&p| p > 0);
            if let Some((runtime, ident)) = parse_hosted_session_name(name) {
                out.push(HostedTmuxSession {
                    tmux_name: name.to_string(),
                    runtime,
                    ident,
                    cwd,
                    created_ts,
                    activity_ts,
                    pane_pid,
                });
            }
        }
    }
    if out.is_empty() {
        if let Some(err) = first_error {
            return Err(err);
        }
    }
    Ok(out)
}

pub fn list_hosted_tmux_sessions() -> Vec<HostedTmuxSession> {
    try_list_hosted_tmux_sessions().unwrap_or_default()
}

fn build_ppid_map() -> std::collections::HashMap<u32, u32> {
    let mut map = std::collections::HashMap::new();
    #[cfg(unix)]
    {
        let Ok(output) = Command::new("/bin/ps").args(["-eo", "pid=,ppid="]).output() else {
            return map;
        };
        if !output.status.success() {
            return map;
        }
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let mut it = line.split_whitespace();
            if let (Some(p), Some(pp)) = (it.next(), it.next()) {
                if let (Ok(pid), Ok(ppid)) = (p.parse::<u32>(), pp.parse::<u32>()) {
                    map.insert(pid, ppid);
                }
            }
        }
    }
    #[cfg(windows)]
    {
        const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
        const INVALID_HANDLE_VALUE: *mut std::ffi::c_void = -1isize as *mut std::ffi::c_void;
        #[repr(C)]
        struct ProcessEntry32W {
            dw_size: u32,
            cnt_usage: u32,
            th32_process_id: u32,
            th32_default_heap_id: usize,
            th32_module_id: u32,
            cnt_threads: u32,
            th32_parent_process_id: u32,
            pc_pri_class_base: i32,
            dw_flags: u32,
            sz_exe_file: [u16; 260],
        }
        extern "system" {
            fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> *mut std::ffi::c_void;
            fn Process32FirstW(snapshot: *mut std::ffi::c_void, entry: *mut ProcessEntry32W)
                -> i32;
            fn Process32NextW(snapshot: *mut std::ffi::c_void, entry: *mut ProcessEntry32W) -> i32;
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        }
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap != INVALID_HANDLE_VALUE && !snap.is_null() {
                let mut entry: ProcessEntry32W = std::mem::zeroed();
                entry.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
                if Process32FirstW(snap, &mut entry) != 0 {
                    loop {
                        map.insert(entry.th32_process_id, entry.th32_parent_process_id);
                        if Process32NextW(snap, &mut entry) == 0 {
                            break;
                        }
                    }
                }
                let _ = CloseHandle(snap);
            }
        }
    }
    map
}

/// Lists live `#{pane_pid}` values for an exact tmux session name on `socket`.
pub fn query_tmux_session_pane_pids(socket: &str, tmux_name: &str) -> Vec<u32> {
    if tmux_name.trim().is_empty() || !tmux_socket_exists(socket) {
        return Vec::new();
    }
    let exact_target = format!("={tmux_name}");
    let Ok(out) = Command::new(tmux_bin())
        .args([
            "-L",
            socket,
            "list-panes",
            "-t",
            &exact_target,
            "-F",
            "#{pane_pid}",
        ])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .filter(|&p| p > 1)
        .collect()
}

/// Ensures `root_pids` (and their process groups / descendant trees) actually terminate
/// after a `tmux kill-session` (handling runtimes like `agy` whose Go runtime or embedded
/// language server may ignore `SIGHUP` when the PTY master closes).
pub fn terminate_process_trees(root_pids: &[u32]) {
    #[cfg(unix)]
    {
        use std::collections::HashSet;
        use std::thread;
        use std::time::{Duration, Instant};

        let self_pid = std::process::id();
        let valid_roots: Vec<u32> = root_pids
            .iter()
            .copied()
            .filter(|&p| p > 1 && p != self_pid)
            .collect();
        if valid_roots.is_empty() {
            return;
        }

        let collect_targets = |roots: &[u32]| -> Vec<u32> {
            let ppid_map = build_ppid_map();
            let mut set: HashSet<u32> = roots.iter().copied().collect();
            for &pid in ppid_map.keys() {
                if pid > 1
                    && pid != self_pid
                    && roots.iter().any(|&r| is_descendant_pid(pid, r, &ppid_map))
                {
                    set.insert(pid);
                }
            }
            set.into_iter().collect()
        };

        let pid_alive = |pid: u32| -> bool {
            // SAFETY: `kill(pid, 0)` probes process existence without sending a signal.
            unsafe { libc::kill(pid as i32, 0) == 0 }
        };

        let mut targets = collect_targets(&valid_roots);
        let wait_until = |pids: &[u32], timeout: Duration| -> bool {
            let deadline = Instant::now() + timeout;
            loop {
                if !pids.iter().any(|&p| pid_alive(p)) {
                    return true;
                }
                if Instant::now() >= deadline {
                    return false;
                }
                thread::sleep(Duration::from_millis(20));
            }
        };

        // 1. Give SIGHUP from PTY closure up to 120ms to exit naturally.
        if wait_until(&targets, Duration::from_millis(120)) {
            return;
        }

        // 2. Escalate to SIGTERM across each pane's process group and remaining descendants.
        targets = collect_targets(&valid_roots);
        for &root in &valid_roots {
            // SAFETY: tmux places each pane root in its own session/process group (`pgid == root`).
            unsafe {
                let _ = libc::kill(-(root as i32), libc::SIGTERM);
            }
        }
        for &pid in &targets {
            if pid_alive(pid) {
                unsafe {
                    let _ = libc::kill(pid as i32, libc::SIGTERM);
                }
            }
        }
        if wait_until(&targets, Duration::from_millis(200)) {
            return;
        }

        // 3. Final escalation: SIGKILL any stubborn survivor (e.g. hung gRPC/LSP child).
        let survivors = collect_targets(&valid_roots);
        for &root in &valid_roots {
            unsafe {
                let _ = libc::kill(-(root as i32), libc::SIGKILL);
            }
        }
        for &pid in &survivors {
            if pid_alive(pid) {
                unsafe {
                    let _ = libc::kill(pid as i32, libc::SIGKILL);
                }
            }
        }
        let _ = wait_until(&survivors, Duration::from_millis(60));
    }
    #[cfg(not(unix))]
    {
        let _ = root_pids;
    }
}

/// Kills an exact hosted tmux session (`=<tmux_name>`) on `socket` and reaps any pane
/// processes that ignore `SIGHUP` so detached orphan agent processes never leak RAM.
pub fn kill_tmux_session_and_reap(socket: &str, tmux_name: &str) -> bool {
    if tmux_name.trim().is_empty() {
        return false;
    }
    let pane_pids = query_tmux_session_pane_pids(socket, tmux_name);
    let exact_target = format!("={tmux_name}");
    let killed = Command::new(tmux_bin())
        .args(["-L", socket, "kill-session", "-t", &exact_target])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !pane_pids.is_empty() {
        terminate_process_trees(&pane_pids);
    }
    killed
}

/// Non-blocking variant of [`kill_tmux_session_and_reap`] for interactive model-switch
/// respawns: immediately kills the tmux session and sends `SIGTERM` to pane process
/// groups, then escalates any stubborn descendants to `SIGKILL` on a background thread
/// so the caller can spawn the replacement pane without waiting 380+ ms.
pub fn kill_tmux_session_and_reap_fast(socket: &str, tmux_name: &str) -> bool {
    if tmux_name.trim().is_empty() {
        return false;
    }
    let pane_pids = query_tmux_session_pane_pids(socket, tmux_name);
    let exact_target = format!("={tmux_name}");
    let killed = Command::new(tmux_bin())
        .args(["-L", socket, "kill-session", "-t", &exact_target])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !pane_pids.is_empty() {
        terminate_process_trees_async(pane_pids);
    }
    killed
}

fn terminate_process_trees_async(root_pids: Vec<u32>) {
    #[cfg(unix)]
    {
        use std::collections::HashSet;
        use std::thread;
        use std::time::{Duration, Instant};

        let self_pid = std::process::id();
        let valid_roots: Vec<u32> = root_pids
            .into_iter()
            .filter(|&p| p > 1 && p != self_pid)
            .collect();
        if valid_roots.is_empty() {
            return;
        }
        // Immediately signal each pane's process group with SIGTERM so it begins
        // exiting before the replacement tmux session starts.
        for &root in &valid_roots {
            // SAFETY: tmux places each pane root in its own session/process group (`pgid == root`).
            unsafe {
                let _ = libc::kill(-(root as i32), libc::SIGTERM);
                let _ = libc::kill(root as i32, libc::SIGTERM);
            }
        }
        let _ = thread::Builder::new()
            .name("corral-reap".to_string())
            .spawn(move || {
                let collect_targets = |roots: &[u32]| -> Vec<u32> {
                    let ppid_map = build_ppid_map();
                    let mut set: HashSet<u32> = roots.iter().copied().collect();
                    for &pid in ppid_map.keys() {
                        if pid > 1
                            && pid != self_pid
                            && roots.iter().any(|&r| is_descendant_pid(pid, r, &ppid_map))
                        {
                            set.insert(pid);
                        }
                    }
                    set.into_iter().collect()
                };
                let pid_alive = |pid: u32| -> bool {
                    // SAFETY: `kill(pid, 0)` probes process existence without sending a signal.
                    unsafe { libc::kill(pid as i32, 0) == 0 }
                };

                let targets = collect_targets(&valid_roots);
                for &pid in &targets {
                    if pid_alive(pid) {
                        unsafe {
                            let _ = libc::kill(pid as i32, libc::SIGTERM);
                        }
                    }
                }
                let deadline = Instant::now() + Duration::from_millis(200);
                while Instant::now() < deadline {
                    if !targets.iter().any(|&p| pid_alive(p)) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                let survivors = collect_targets(&valid_roots);
                for &root in &valid_roots {
                    unsafe {
                        let _ = libc::kill(-(root as i32), libc::SIGKILL);
                    }
                }
                for &pid in &survivors {
                    if pid_alive(pid) {
                        unsafe {
                            let _ = libc::kill(pid as i32, libc::SIGKILL);
                        }
                    }
                }
            });
    }
    #[cfg(not(unix))]
    {
        let _ = root_pids;
    }
}

fn is_descendant_pid(
    pid: u32,
    ancestor: u32,
    ppid_map: &std::collections::HashMap<u32, u32>,
) -> bool {
    let mut cur = pid;
    for _ in 0..64 {
        let Some(&parent) = ppid_map.get(&cur) else {
            return false;
        };
        if parent == ancestor {
            return true;
        }
        if parent == 0 || parent == cur {
            return false;
        }
        cur = parent;
    }
    false
}

fn canonical_path_opt(path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let canon = std::fs::canonicalize(path).ok()?;
    let s = canon.to_string_lossy().into_owned();
    (s != path).then_some(s)
}

fn insert_session_file_claim(
    map: &mut std::collections::HashMap<(String, String), String>,
    runtime: &str,
    path: &str,
    tmux_name: &str,
) {
    if path.is_empty() {
        return;
    }
    map.insert(
        (runtime.to_string(), path.to_string()),
        tmux_name.to_string(),
    );
    if let Some(canon) = canonical_path_opt(path) {
        map.insert((runtime.to_string(), canon), tmux_name.to_string());
    }
}

fn pi_claim_matches_pane(
    claim: &crate::identity::PiClaim,
    pane_pid: Option<u32>,
    ppid_map: &std::collections::HashMap<u32, u32>,
) -> bool {
    let Some(pid) = claim.pid else {
        return false;
    };
    if !crate::identity::process_alive(pid) {
        return false;
    }
    pane_pid.is_some_and(|pp| pid == pp || is_descendant_pid(pid, pp, ppid_map))
}

fn pi_claim_mtime_fresh(path: &Path) -> bool {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age.as_secs_f64() <= crate::identity::PI_CLAIM_TTL_SECS)
}

fn load_all_non_shutdown_pi_claims(
    root: Option<&Path>,
) -> Vec<(PathBuf, crate::identity::PiClaim)> {
    let dir = crate::identity::pi_claims_dir(root);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.ends_with(".json") || name_str.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let Some(claim) = crate::identity::read_pi_claim_from(&path, 0.0) else {
            continue;
        };
        if claim.state.as_deref() == Some("shutdown") {
            continue;
        }
        out.push((path, claim));
    }
    out
}

#[derive(Default)]
pub struct HostedIdentityIndex {
    /// `(runtime, canonical_session_id) -> tmux_name`
    pub by_session_id: std::collections::HashMap<(String, String), String>,
    /// `(runtime, session_file_path) -> tmux_name`
    pub by_session_file: std::collections::HashMap<(String, String), String>,
    /// `provisional_key ("runtime:ident") -> canonical_session_id`
    pub provisional_to_canonical: BTreeMap<String, String>,
    /// Hosted tmux pane names backed by an explicit authoritative identity claim.
    pub claimed_panes: std::collections::HashSet<String>,
}

impl HostedIdentityIndex {
    pub fn lookup(&self, runtime: &str, id: &str, short_id: &str, path: &str) -> Option<&str> {
        if let Some(name) = self
            .by_session_id
            .get(&(runtime.to_string(), id.to_string()))
        {
            return Some(name.as_str());
        }
        if !short_id.is_empty() {
            if let Some(name) = self
                .by_session_id
                .get(&(runtime.to_string(), short_id.to_string()))
            {
                return Some(name.as_str());
            }
        }
        if !path.is_empty() {
            if let Some(name) = self
                .by_session_file
                .get(&(runtime.to_string(), path.to_string()))
            {
                return Some(name.as_str());
            }
            if let Some(canon) = canonical_path_opt(path) {
                if let Some(name) = self.by_session_file.get(&(runtime.to_string(), canon)) {
                    return Some(name.as_str());
                }
            }
        }
        None
    }
}

fn record_pi_claim(
    idx: &mut HostedIdentityIndex,
    h: &HostedTmuxSession,
    claim: &crate::identity::PiClaim,
) {
    let mut claimed = false;
    if !claim.session_id.is_empty() {
        idx.by_session_id.insert(
            ("pi".to_string(), claim.session_id.clone()),
            h.tmux_name.clone(),
        );
        if claim.session_id != h.ident {
            idx.provisional_to_canonical.insert(
                format!("pi:{}", h.ident),
                format!("pi:{}", claim.session_id),
            );
        }
        claimed = true;
    }
    if !claim.session_file.is_empty() {
        insert_session_file_claim(
            &mut idx.by_session_file,
            "pi",
            &claim.session_file,
            &h.tmux_name,
        );
        claimed = true;
    }
    if claimed {
        idx.claimed_panes.insert(h.tmux_name.clone());
    }
}

pub fn build_hosted_identity_index(hosted: &[HostedTmuxSession]) -> HostedIdentityIndex {
    let ppid_map = if hosted.is_empty() {
        std::collections::HashMap::new()
    } else {
        build_ppid_map()
    };
    build_hosted_identity_index_with_ppid(hosted, &ppid_map)
}

fn build_hosted_identity_index_with_ppid(
    hosted: &[HostedTmuxSession],
    ppid_map: &std::collections::HashMap<u32, u32>,
) -> HostedIdentityIndex {
    build_hosted_identity_index_with_ppid_in(hosted, ppid_map, None)
}

fn build_hosted_identity_index_with_ppid_in(
    hosted: &[HostedTmuxSession],
    ppid_map: &std::collections::HashMap<u32, u32>,
    pi_root: Option<&Path>,
) -> HostedIdentityIndex {
    let mut idx = HostedIdentityIndex::default();
    let mut all_pi_claims: Option<Vec<(PathBuf, crate::identity::PiClaim)>> = None;

    for h in hosted {
        match h.runtime.as_str() {
            "pi" => {
                let direct_path = crate::identity::pi_claim_path_for(&h.ident, pi_root);
                let direct_claim = crate::identity::read_pi_claim_from(&direct_path, 0.0)
                    .filter(|c| c.state.as_deref() != Some("shutdown"))
                    .filter(|c| {
                        pi_claim_mtime_fresh(&direct_path)
                            || pi_claim_matches_pane(c, h.pane_pid, ppid_map)
                    });
                if let Some(claim) = direct_claim {
                    record_pi_claim(&mut idx, h, &claim);
                } else if h.pane_pid.is_some() {
                    let scanned = all_pi_claims
                        .get_or_insert_with(|| load_all_non_shutdown_pi_claims(pi_root));
                    let mut matches = scanned
                        .iter()
                        .filter(|(_, c)| pi_claim_matches_pane(c, h.pane_pid, ppid_map));
                    if let Some((_, first)) = matches.next() {
                        if matches.next().is_none() {
                            record_pi_claim(&mut idx, h, first);
                        }
                    }
                }
            }
            "codex" => {
                if let Some(claim) = crate::identity::read_codex_claim(&h.ident) {
                    let mut claimed = false;
                    if !claim.thread_id.is_empty() {
                        idx.by_session_id.insert(
                            ("codex".to_string(), claim.thread_id.clone()),
                            h.tmux_name.clone(),
                        );
                        if claim.thread_id != h.ident {
                            idx.provisional_to_canonical.insert(
                                format!("codex:{}", h.ident),
                                format!("codex:{}", claim.thread_id),
                            );
                        }
                        claimed = true;
                    }
                    if !claim.rollout_path.is_empty() {
                        insert_session_file_claim(
                            &mut idx.by_session_file,
                            "codex",
                            &claim.rollout_path,
                            &h.tmux_name,
                        );
                        claimed = true;
                    }
                    if claimed {
                        idx.claimed_panes.insert(h.tmux_name.clone());
                    }
                }
            }
            "opencode" => {
                if let Some(ses_id) = crate::identity::opencode_ses_id_for_ident(&h.ident) {
                    idx.by_session_id.insert(
                        ("opencode".to_string(), ses_id.clone()),
                        h.tmux_name.clone(),
                    );
                    if ses_id != h.ident {
                        idx.provisional_to_canonical.insert(
                            format!("opencode:{}", h.ident),
                            format!("opencode:{ses_id}"),
                        );
                    }
                    idx.claimed_panes.insert(h.tmux_name.clone());
                }
            }
            "antigravity" => {
                if let Some(cid) =
                    crate::model_switch::agy_state::conversation_uuid_for_hosted_ident(&h.ident)
                {
                    idx.by_session_id.insert(
                        ("antigravity".to_string(), cid.clone()),
                        h.tmux_name.clone(),
                    );
                    if cid != h.ident {
                        idx.provisional_to_canonical.insert(
                            format!("antigravity:{}", h.ident),
                            format!("antigravity:{cid}"),
                        );
                    }
                    idx.claimed_panes.insert(h.tmux_name.clone());
                }
            }
            _ => {}
        }
    }
    idx
}

/// Computes provisional -> canonical session key aliases (`{"pi:<ident>": "pi:<canonical_id>"}`)
/// from live hosted tmux sessions and their identity claims (Pi, Codex, OpenCode) plus
/// snapshot `keepalive_name` bindings.
pub fn resolve_hosted_aliases(snapshot: &SidebarSnapshot) -> BTreeMap<String, String> {
    let hosted = list_hosted_tmux_sessions();
    resolve_hosted_aliases_with(snapshot, &hosted)
}

/// Variant of `resolve_hosted_aliases` reusing a caller-supplied `hosted` list.
pub fn resolve_hosted_aliases_with(
    snapshot: &SidebarSnapshot,
    hosted: &[HostedTmuxSession],
) -> BTreeMap<String, String> {
    let idx = build_hosted_identity_index(hosted);
    let mut aliases = idx.provisional_to_canonical;

    // Also derive aliases from any snapshot session whose keepalive_name ident differs from its canonical id.
    for list in snapshot.sessions.values() {
        for s in list {
            if s.time_source == "provisional" && s.path.is_empty() {
                continue;
            }
            let Some(ref kname) = s.keepalive_name else {
                continue;
            };
            let Some((rt, ident)) = parse_hosted_session_name(kname) else {
                continue;
            };
            if rt == s.source && ident != s.id {
                aliases
                    .entry(format!("{rt}:{ident}"))
                    .or_insert_with(|| s.key());
            }
        }
    }
    // Never emit an alias whose source key is still present as its own session in the snapshot
    // (e.g. a separate live provisional pane in the same workspace).
    let active_keys: std::collections::HashSet<String> = snapshot
        .sessions
        .values()
        .flatten()
        .map(|s| s.key())
        .collect();
    aliases.retain(|old, target| old == target || !active_keys.contains(old));
    aliases
}

/// Resolves a canonical session `(runtime, session_id)` to a live hosted tmux pane name
/// via explicit identity claims (Pi `PiClaim`, Codex `CodexClaim`, OpenCode `OpenCodeClaim`)
/// or the cached `SidebarSnapshot`'s `keepalive_name` binding (verified against `hosted`).
pub fn find_hosted_pane_via_claims_or_snapshot(
    hosted: &[HostedTmuxSession],
    runtime: &str,
    session_id: &str,
    snapshot: Option<&SidebarSnapshot>,
) -> Option<String> {
    let idx = build_hosted_identity_index(hosted);
    if let Some(name) = idx
        .by_session_id
        .get(&(runtime.to_string(), session_id.to_string()))
    {
        return Some(name.clone());
    }
    let prefix: String = session_id.chars().take(8).collect();
    if let Some(name) = idx
        .by_session_id
        .get(&(runtime.to_string(), prefix.clone()))
    {
        return Some(name.clone());
    }
    // Check snapshot `keepalive_name` binding (covers PID/process-tree matched panes too)
    // and confirm that tmux pane is still live in `hosted`.
    if let Some(snap) = snapshot {
        if let Some(list) = snap.sessions.get(runtime) {
            if let Some(s) = list.iter().find(|s| {
                s.id == session_id
                    || (!s.short_id.is_empty() && s.short_id == session_id)
                    || s.id.starts_with(session_id)
            }) {
                if let Some(ref kname) = s.keepalive_name {
                    if hosted.iter().any(|h| h.tmux_name == *kname) {
                        return Some(kname.clone());
                    }
                }
            }
        }
    }
    None
}

/// Resolves a live Pi session's single-writer owner lock (`owners/v1/<sha256>.lock`) to a
/// hosted tmux pane on `corral-keepalive` when the owner process runs inside one of `hosted`.
pub fn find_hosted_pane_via_owner_lock(
    hosted: &[HostedTmuxSession],
    runtime: &str,
    history_path: &str,
) -> Option<String> {
    find_hosted_pane_via_owner_lock_in(hosted, runtime, history_path, None)
}

fn find_hosted_pane_via_owner_lock_in(
    hosted: &[HostedTmuxSession],
    runtime: &str,
    history_path: &str,
    pi_root: Option<&Path>,
) -> Option<String> {
    if runtime != "pi" || history_path.trim().is_empty() || hosted.is_empty() {
        return None;
    }
    let owner = crate::identity::read_live_pi_owner_lock(history_path, pi_root)?;
    let owner_pid = owner.pid?;
    let ppid_map = build_ppid_map();
    if let Some(h) = hosted.iter().find(|h| {
        h.runtime == "pi"
            && h.pane_pid
                .is_some_and(|pp| owner_pid == pp || is_descendant_pid(owner_pid, pp, &ppid_map))
    }) {
        return Some(h.tmux_name.clone());
    }
    if !owner.instance_id.is_empty() {
        if let Some(h) = hosted.iter().find(|h| {
            h.runtime == "pi"
                && (h.ident == owner.instance_id
                    || (h.ident.len() >= 8 && owner.instance_id.starts_with(&h.ident)))
        }) {
            return Some(h.tmux_name.clone());
        }
    }
    None
}

/// Stamps `pid_started_at` from a newly attached hosted tmux pane's creation time when OS
/// liveness has not yet populated a process start time, so `apply_process_birth_guard`
/// immediately prunes pre-birth unclosed turns (e.g. stale Pi `toolUse` tails) on resume.
fn stamp_hosted_birth(s: &mut SnapshotSession, h: &HostedTmuxSession) {
    if s.pid_started_at.is_none() && h.created_ts > 0.0 && h.created_ts.is_finite() {
        s.pid_started_at = Some(h.created_ts as u64);
    }
}

/// Assigns `keepalive_name` across all scanned sessions using Python `liveness.py::annotate`
/// 3-tier 1-to-1 precedence:
/// 1. Explicit identity claims (Pi `PiClaim`, Codex `CodexClaim`, OpenCode `OpenCodeClaim`)
/// 2. Live process PID match (`pane_pid` exact match first, then `ppid` descendant chain)
/// 3. 1-to-1 managed tmux name fallback (skipping OpenCode short random idents to prevent
///    prefix collisions).
fn annotate_keepalive_names(
    sessions: &mut [SnapshotSession],
    hosted: &[HostedTmuxSession],
    claims: &HostedIdentityIndex,
    ppid_map: &std::collections::HashMap<u32, u32>,
) {
    if hosted.is_empty() || sessions.is_empty() {
        return;
    }
    let hosted_by_name: std::collections::HashMap<&str, &HostedTmuxSession> =
        hosted.iter().map(|h| (h.tmux_name.as_str(), h)).collect();
    let mut assigned_panes: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut assigned_pids: std::collections::HashSet<u32> = std::collections::HashSet::new();

    // Pre-pass: validate already-annotated FORMAL sessions (e.g. overlay mode). Drop stale
    // bindings whose pane died or switched via /new, /resume, or /fork to a different claimed
    // session. Provisional cards are intentionally NOT added to `assigned_panes`/`assigned_pids`
    // so newly arrived formal sessions can always take over the pane and retire them.
    for s in sessions.iter_mut() {
        let Some(name) = s.keepalive_name.clone() else {
            continue;
        };
        let is_provisional = s.time_source == "provisional" && s.path.is_empty();
        let Some(h) = hosted_by_name.get(name.as_str()) else {
            s.keepalive_name = None;
            s.live = false;
            s.pid = None;
            s.pid_started_at = None;
            continue;
        };
        if is_provisional {
            stamp_hosted_birth(s, h);
            continue;
        }
        if claims.claimed_panes.contains(&name)
            && claims.lookup(&s.source, &s.id, &s.short_id, &s.path) != Some(name.as_str())
        {
            s.keepalive_name = None;
            s.live = false;
            s.pid = None;
            s.pid_started_at = None;
            continue;
        }
        stamp_hosted_birth(s, h);
        assigned_panes.insert(name);
        if let Some(pid) = s.pid {
            assigned_pids.insert(pid);
        }
        if let Some(pane_pid) = h.pane_pid {
            assigned_pids.insert(pane_pid);
        }
    }

    // Tier 1: Explicit identity claims (session_id, short_id, or canonical session_file).
    for s in sessions.iter_mut() {
        if s.keepalive_name.is_some() {
            continue;
        }
        if let Some(name) = claims.lookup(&s.source, &s.id, &s.short_id, &s.path) {
            let name = name.to_string();
            if assigned_panes.insert(name.clone()) {
                s.keepalive_name = Some(name.clone());
                s.live = true;
                if let Some(h) = hosted_by_name.get(name.as_str()) {
                    if s.pid.is_none() {
                        s.pid = h.pane_pid;
                    }
                    if let Some(pane_pid) = h.pane_pid {
                        assigned_pids.insert(pane_pid);
                    }
                    stamp_hosted_birth(s, h);
                }
                if let Some(pid) = s.pid {
                    assigned_pids.insert(pid);
                }
            }
        }
    }

    // Tier 2a: Exact PID == pane_pid match.
    for h in hosted {
        if assigned_panes.contains(&h.tmux_name) {
            continue;
        }
        if matches!(h.runtime.as_str(), "pi" | "opencode")
            && claims.claimed_panes.contains(&h.tmux_name)
        {
            continue;
        }
        let Some(pane_pid) = h.pane_pid else {
            continue;
        };
        if let Some(s) = sessions.iter_mut().find(|s| {
            s.keepalive_name.is_none()
                && s.source == h.runtime
                && s.pid == Some(pane_pid)
                && !assigned_pids.contains(&pane_pid)
        }) {
            s.keepalive_name = Some(h.tmux_name.clone());
            s.live = true;
            stamp_hosted_birth(s, h);
            assigned_panes.insert(h.tmux_name.clone());
            assigned_pids.insert(pane_pid);
        }
    }

    // Tier 2b: Process-tree descendant match.
    for h in hosted {
        if assigned_panes.contains(&h.tmux_name) {
            continue;
        }
        let Some(pane_pid) = h.pane_pid else {
            continue;
        };
        if matches!(h.runtime.as_str(), "pi" | "opencode")
            && claims.claimed_panes.contains(&h.tmux_name)
        {
            continue;
        }
        if let Some(s) = sessions.iter_mut().find(|s| {
            s.keepalive_name.is_none()
                && s.source == h.runtime
                && s.pid.is_some_and(|p| {
                    !assigned_pids.contains(&p) && is_descendant_pid(p, pane_pid, ppid_map)
                })
        }) {
            let pid = s.pid.unwrap();
            s.keepalive_name = Some(h.tmux_name.clone());
            s.live = true;
            stamp_hosted_birth(s, h);
            assigned_panes.insert(h.tmux_name.clone());
            assigned_pids.insert(pid);
        }
    }

    // Tier 3: 1-to-1 managed name fallback (excluding OpenCode short random idents).
    for h in hosted {
        if assigned_panes.contains(&h.tmux_name) {
            continue;
        }
        if h.runtime == "opencode" && !h.ident.starts_with("ses_") {
            continue;
        }
        let matching_indices: Vec<usize> = sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                if s.keepalive_name.is_some() || s.source != h.runtime {
                    return false;
                }
                let prefix: String = s.id.chars().take(8).collect();
                h.ident == s.id
                    || (!s.short_id.is_empty() && h.ident == s.short_id)
                    || h.ident == prefix
                    || s.id.starts_with(&h.ident)
                    || h.ident.starts_with(&s.id)
            })
            .map(|(i, _)| i)
            .collect();
        if matching_indices.len() == 1 {
            let s = &mut sessions[matching_indices[0]];
            s.keepalive_name = Some(h.tmux_name.clone());
            s.live = true;
            if s.pid.is_none() {
                s.pid = h.pane_pid;
            }
            stamp_hosted_birth(s, h);
            assigned_panes.insert(h.tmux_name.clone());
        }
    }

    // Reconcile PID exclusivity: no unhosted session may retain the PID (or a descendant PID)
    // of ANY live Corral-hosted active-runtime tmux pane as a ghost `External live` row
    // (including provisional/unmatched panes whose PID SeshKit heuristically matched elsewhere).
    let hosted_agent_pane_pids: Vec<u32> = hosted
        .iter()
        .filter(|h| ACTIVE_RUNTIMES.contains(&h.runtime.as_str()))
        .filter_map(|h| h.pane_pid)
        .collect();
    if !hosted_agent_pane_pids.is_empty() {
        for s in sessions.iter_mut() {
            if s.keepalive_name.is_some() {
                continue;
            }
            if let Some(pid) = s.pid {
                if hosted_agent_pane_pids
                    .iter()
                    .any(|&pane_pid| pid == pane_pid || is_descendant_pid(pid, pane_pid, ppid_map))
                {
                    s.live = false;
                    s.pid = None;
                    s.pid_started_at = None;
                }
            }
        }
    }
}

fn runtime_display_name(rt: &str) -> &'static str {
    match rt {
        "claude" => "Claude Code",
        "codex" => "Codex",
        "cursor" => "Cursor",
        "opencode" => "OpenCode",
        "pi" => "Pi",
        "antigravity" => "Antigravity",
        _ => "Agent",
    }
}

fn shorten_cwd_display(cwd: &str) -> String {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let home = home_dir().display().to_string();
    if trimmed == home {
        "~".to_string()
    } else if let Some(rest) = trimmed.strip_prefix(&home) {
        format!("~{rest}")
    } else {
        trimmed.to_string()
    }
}

/// Host-declared ephemeral automation / E2E workspace path-segment prefixes
/// (per SeshKit `docs/CONTRACT.md`: never match generic `/tmp`).
pub const EPHEMERAL_CWD_PREFIXES: &[&str] = &["oc-manager-", "corral-e2e-", "corral-6rt-e2e-"];

/// Returns true when `cwd` carries an ephemeral automation / E2E workspace signal:
/// any path segment starting with one of `EPHEMERAL_CWD_PREFIXES` (survives temp-dir
/// deletion on teardown) or a `.seshkit-ignore` sentinel in `cwd` or an ancestor.
/// Never matches generic `/tmp` paths.
pub fn has_ephemeral_cwd_marker(cwd: &str) -> bool {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return false;
    }
    let path = Path::new(trimmed);
    for comp in path.components() {
        if let Some(name) = comp.as_os_str().to_str() {
            if EPHEMERAL_CWD_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
            {
                return true;
            }
        }
    }
    let mut cur = Some(path);
    while let Some(dir) = cur {
        if dir.join(".seshkit-ignore").exists() {
            return true;
        }
        cur = dir.parent();
    }
    false
}

/// Mirrors SeshKit/Python `is_ephemeral_agent_cwd`: drops host-declared automation /
/// E2E directories (`oc-manager-*`, `corral-e2e-*`, `corral-6rt-e2e-*`) and any directory
/// (or ancestor) containing `.seshkit-ignore`, unless the current process opts in via
/// `SESHKIT_INCLUDE_EPHEMERAL=1`.
pub fn is_ephemeral_agent_cwd(cwd: &str) -> bool {
    if std::env::var("SESHKIT_INCLUDE_EPHEMERAL").as_deref() == Ok("1") {
        return false;
    }
    has_ephemeral_cwd_marker(cwd)
}

pub(crate) fn ident_matches_session_id(ident: &str, sid: &str) -> bool {
    if ident.is_empty() || sid.is_empty() {
        return false;
    }
    if sid == ident || sid.starts_with(ident) {
        return true;
    }
    let compact: String = sid.chars().filter(|&c| c != '-').collect();
    if compact.starts_with(ident) {
        return true;
    }
    let prefix8: String = compact.chars().take(8).collect();
    !prefix8.is_empty() && ident.starts_with(&prefix8)
}

/// Mirrors Python `store.py::_restarts_known_session`: suppresses flashing a duplicate
/// provisional card when a restart/resume pane (`corral-codex-<id8>`) belongs to an
/// already-scanned formal session whose claim hasn't landed yet.
fn restarts_known_session(hosted: &HostedTmuxSession, sessions: &[SnapshotSession]) -> bool {
    if hosted.runtime == "opencode" && !hosted.ident.starts_with("ses_") {
        return false;
    }
    sessions.iter().any(|s| {
        s.source == hosted.runtime
            && !(s.time_source == "provisional" && s.path.is_empty())
            && ident_matches_session_id(&hosted.ident, &s.id)
    })
}

/// Adopts any unmatched live managed tmux pane (`corral-<runtime>-<ident>`) as a
/// provisional `SnapshotSession` (matching Python `store.py::_adopt_foreign_hosted`).
///
/// Uses `#{session_created}` for stable chronological placement so old empty panes
/// never jump to "just now" on subsequent scans.
pub fn adopt_unmatched_hosted_sessions(
    sessions: &mut Vec<SnapshotSession>,
    hosted: &[HostedTmuxSession],
    now: f64,
) {
    if hosted.is_empty() {
        return;
    }
    let mut claimed_panes: std::collections::HashSet<String> = sessions
        .iter()
        .filter_map(|s| s.keepalive_name.clone())
        .collect();
    let mut existing_keys: std::collections::HashSet<String> =
        sessions.iter().map(SnapshotSession::key).collect();

    for h in hosted {
        if !ACTIVE_RUNTIMES.contains(&h.runtime.as_str()) {
            continue;
        }
        if claimed_panes.contains(&h.tmux_name) {
            continue;
        }
        if is_ephemeral_agent_cwd(&h.cwd) {
            continue;
        }
        if restarts_known_session(h, sessions) {
            continue;
        }
        let key = format!("{}:{}", h.runtime, h.ident);
        if existing_keys.contains(&key) {
            continue;
        }
        let created = if h.created_ts > 0.0 {
            h.created_ts
        } else if h.activity_ts > 0.0 {
            h.activity_ts
        } else {
            now
        };
        let short_id: String = h.ident.chars().filter(|&c| c != '-').take(12).collect();
        let fallback_title = format!("{} · 新会话", runtime_display_name(&h.runtime));
        sessions.push(SnapshotSession {
            source: h.runtime.clone(),
            id: h.ident.clone(),
            short_id,
            keepalive_name: Some(h.tmux_name.clone()),
            path: String::new(),
            cwd: h.cwd.clone(),
            cwd_display: shorten_cwd_display(&h.cwd),
            mtime: created,
            display_time: "just now".to_string(),
            time_source: "provisional".to_string(),
            event_time: Some(created),
            file_mtime: created,
            size_bytes: 0,
            size_kb: 0.0,
            native_title: None,
            fallback_title,
            status_tag: "⏳待回复".to_string(),
            live: true,
            pid: h.pane_pid,
            pid_started_at: (created > 0.0 && created.is_finite()).then_some(created as u64),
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
        });
        claimed_panes.insert(h.tmux_name.clone());
        existing_keys.insert(key);
    }
}

fn lookup_hosted_in_global_catalog(
    h: &HostedTmuxSession,
    claims: &HostedIdentityIndex,
) -> Option<SnapshotSession> {
    let svc = crate::search_index::global_search_service();
    if !svc.is_ready() {
        return None;
    }
    let prov_key = format!("{}:{}", h.runtime, h.ident);
    if let Some(canonical) = claims.provisional_to_canonical.get(&prov_key) {
        if let Some(s) = svc.find_existing_snapshot_session(canonical) {
            return Some(s);
        }
    }
    svc.find_snapshot_session_for_hosted(&h.runtime, &h.ident)
}

fn hydrate_hosted_from_seshkit(
    unmatched: &[&HostedTmuxSession],
    claims: &HostedIdentityIndex,
    home: &Path,
    include_missing_cwd: bool,
    include_loop_count: bool,
) -> Vec<(String, seshkit_core::models::SessionInfo)> {
    if unmatched.is_empty() {
        return Vec::new();
    }
    let mut resolved: Vec<(String, seshkit_core::models::SessionInfo)> = Vec::new();
    let mut still_by_rt: BTreeMap<&str, Vec<&HostedTmuxSession>> = BTreeMap::new();
    let exact_opts = ScanOptions {
        limit: 10_000,
        include_missing_cwd,
        home: home.to_path_buf(),
    };

    for &h in unmatched {
        let Some(parser) = seshkit_core::parsers::parser_by_id(&h.runtime) else {
            continue;
        };
        let prov_key = format!("{}:{}", h.runtime, h.ident);
        let claim_id = claims
            .provisional_to_canonical
            .get(&prov_key)
            .and_then(|ck| ck.split_once(':').map(|(_, id)| id));
        if let Some(cid) = claim_id {
            if let Some(info) = parser.find_exact_projected(cid, &exact_opts, include_loop_count) {
                resolved.push((h.tmux_name.clone(), info));
                continue;
            }
        }
        if h.runtime != "opencode" || h.ident.starts_with("ses_") {
            if let Some(info) =
                parser.find_exact_projected(&h.ident, &exact_opts, include_loop_count)
            {
                resolved.push((h.tmux_name.clone(), info));
                continue;
            }
        }
        still_by_rt.entry(h.runtime.as_str()).or_default().push(h);
    }

    for (rt, panes) in still_by_rt {
        let Some(parser) = seshkit_core::parsers::parser_by_id(rt) else {
            continue;
        };
        let scan_opts = ScanOptions {
            limit: 10_000,
            include_missing_cwd,
            home: home.to_path_buf(),
        };
        let Ok(rows) = parser.scan_projected(&scan_opts, false) else {
            continue;
        };
        for h in panes {
            let prov_key = format!("{}:{}", h.runtime, h.ident);
            let claim_id = claims
                .provisional_to_canonical
                .get(&prov_key)
                .and_then(|ck| ck.split_once(':').map(|(_, id)| id));
            let matched = if let Some(cid) = claim_id {
                rows.iter().find(|r| r.id == cid).cloned()
            } else if h.runtime == "opencode" && !h.ident.starts_with("ses_") {
                None
            } else {
                let mut exact = rows.iter().find(|r| r.id == h.ident).cloned();
                if exact.is_none() {
                    let mut prefix_matches = rows
                        .iter()
                        .filter(|r| ident_matches_session_id(&h.ident, &r.id));
                    if let Some(first) = prefix_matches.next() {
                        if prefix_matches.next().is_none() {
                            exact = Some(first.clone());
                        }
                    }
                }
                exact
            };
            if let Some(info) = matched {
                resolved.push((h.tmux_name.clone(), info));
            }
        }
    }

    resolved
}

/// Overlays live hosted tmux panes onto an existing `SidebarSnapshot` so newly spawned
/// `session.new` panes appear immediately (without waiting for the daemon's 5s scan tick)
/// and confirmed-dead provisional cards disappear immediately.
pub fn reconcile_live_hosted_overlay(
    snapshot: &mut SidebarSnapshot,
    hosted: &[HostedTmuxSession],
    now: f64,
) {
    reconcile_live_hosted_overlay_with_lookup(
        snapshot,
        hosted,
        now,
        lookup_hosted_in_global_catalog,
    );
}

fn reconcile_live_hosted_overlay_with_lookup<F>(
    snapshot: &mut SidebarSnapshot,
    hosted: &[HostedTmuxSession],
    now: f64,
    mut lookup_formal: F,
) where
    F: FnMut(&HostedTmuxSession, &HostedIdentityIndex) -> Option<SnapshotSession>,
{
    let live_panes: std::collections::HashSet<&str> =
        hosted.iter().map(|h| h.tmux_name.as_str()).collect();

    let mut flat: Vec<SnapshotSession> =
        Vec::with_capacity(snapshot.total_sessions() + hosted.len());
    for rows in std::mem::take(&mut snapshot.sessions).into_values() {
        for s in rows {
            let is_prov = s.time_source == "provisional" && s.path.is_empty();
            if is_prov {
                let alive = s
                    .keepalive_name
                    .as_deref()
                    .is_some_and(|k| live_panes.contains(k));
                if !alive {
                    continue;
                }
            }
            flat.push(s);
        }
    }

    // Drop stale keepalive_name on formal sessions whose pane died so they don't block re-adoption
    // or linger as ghost external-live rows until the next daemon scan tick.
    for s in &mut flat {
        if let Some(ref k) = s.keepalive_name {
            if !live_panes.contains(k.as_str()) {
                s.keepalive_name = None;
                s.live = false;
                s.pid = None;
            }
        }
    }

    // Re-run claim/PID/name annotation; build `ppid_map` whenever any hosted pane is unmatched
    // OR any unhosted session has a live PID (so descendant matching and ghost-PID exclusivity
    // work accurately in overlay mode too).
    let needs_ppid = !hosted.is_empty()
        && (hosted.iter().any(|h| {
            !flat
                .iter()
                .any(|s| s.keepalive_name.as_deref() == Some(h.tmux_name.as_str()))
        }) || flat
            .iter()
            .any(|s| s.keepalive_name.is_none() && s.live && s.pid.is_some()));
    let ppid_map = if needs_ppid {
        build_ppid_map()
    } else {
        std::collections::HashMap::new()
    };
    let claims = build_hosted_identity_index_with_ppid(hosted, &ppid_map);
    annotate_keepalive_names(&mut flat, hosted, &claims, &ppid_map);

    // Hydrate any live hosted pane whose formal session ranked beyond the 200-session
    // snapshot cap so resumed historical sessions keep their real key and title instead
    // of degrading into a provisional `<Runtime> · 新会话` card.
    let mut formal_claimed: std::collections::HashSet<String> = flat
        .iter()
        .filter(|s| !(s.time_source == "provisional" && s.path.is_empty()))
        .filter_map(|s| s.keepalive_name.clone())
        .collect();
    let mut existing_keys: std::collections::HashSet<String> =
        flat.iter().map(SnapshotSession::key).collect();
    for h in hosted {
        if !ACTIVE_RUNTIMES.contains(&h.runtime.as_str())
            || formal_claimed.contains(&h.tmux_name)
            || is_ephemeral_agent_cwd(&h.cwd)
        {
            continue;
        }
        if let Some(mut formal) = lookup_formal(h, &claims) {
            if !is_ephemeral_agent_cwd(&formal.cwd) && existing_keys.insert(formal.key()) {
                formal.keepalive_name = Some(h.tmux_name.clone());
                formal.live = true;
                if formal.pid.is_none() {
                    formal.pid = h.pane_pid;
                }
                stamp_hosted_birth(&mut formal, h);
                formal_claimed.insert(h.tmux_name.clone());
                flat.push(formal);
            }
        }
    }

    // Retire any provisional card whose pane has now been claimed by a formal session.
    let formal_panes: std::collections::HashSet<String> = flat
        .iter()
        .filter(|s| !(s.time_source == "provisional" && s.path.is_empty()))
        .filter_map(|s| s.keepalive_name.clone())
        .collect();
    flat.retain(|s| {
        if s.time_source == "provisional" && s.path.is_empty() {
            !s.keepalive_name
                .as_deref()
                .is_some_and(|k| formal_panes.contains(k))
        } else {
            true
        }
    });

    adopt_unmatched_hosted_sessions(&mut flat, hosted, now);

    let mut sessions: BTreeMap<String, Vec<SnapshotSession>> = BTreeMap::new();
    let mut flat_order: Vec<(String, f64)> = Vec::with_capacity(flat.len());
    for row in flat {
        flat_order.push((row.key(), row.effective_mtime()));
        sessions.entry(row.source.clone()).or_default().push(row);
    }
    for rt_rows in sessions.values_mut() {
        rt_rows.sort_by(|a, b| {
            b.effective_mtime()
                .total_cmp(&a.effective_mtime())
                .then_with(|| a.id.cmp(&b.id))
        });
    }
    flat_order.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    snapshot.order = flat_order.into_iter().map(|(k, _)| k).collect();
    snapshot.sessions = sessions;
}

/// Prompt marker and internal automation prefixes filtered out of user-facing session lists.
pub const PROMPT_MARKER: &str = "你将看到一批编程助手会话的摘录";
pub const TITLE_NOISE_PREFIXES: &[&str] = &[
    PROMPT_MARKER,
    "你是 OpenConductor 的管理者 Agent",
    "你是 OpenConductor 的聊天意图解析器",
];

pub fn is_title_noise_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    trimmed.contains(PROMPT_MARKER)
        || TITLE_NOISE_PREFIXES
            .iter()
            .any(|prefix| trimmed.starts_with(prefix))
}

fn is_noise_session_info(info: &seshkit_core::models::SessionInfo) -> bool {
    is_title_noise_text(&info.first_user_msg)
        || is_title_noise_text(&info.fallback_title)
        || info
            .native_title
            .as_deref()
            .is_some_and(is_title_noise_text)
}

/// Merges superseded sessions into their latest listed continuation target (`superseded_by`),
/// transferring live `keepalive_name`/`live`/`pid` so hosted resumed panes never duplicate or lose state.
pub fn merge_superseded_sessions(sessions: &mut Vec<SnapshotSession>) {
    let mut by_key: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (idx, s) in sessions.iter().enumerate() {
        by_key.insert(s.key(), idx);
    }

    let mut drop_indices = std::collections::HashSet::new();
    let len = sessions.len();
    for idx in 0..len {
        let src = sessions[idx].source.clone();
        let mut target_id = sessions[idx].superseded_by.clone();
        let mut seen = std::collections::HashSet::new();
        seen.insert(sessions[idx].id.clone());
        let mut latest_idx = None;
        while let Some(tid) = target_id {
            let trimmed = tid.trim();
            if trimmed.is_empty() || !seen.insert(trimmed.to_string()) {
                break;
            }
            let tkey = format!("{src}:{trimmed}");
            let Some(&next_idx) = by_key.get(&tkey) else {
                break;
            };
            latest_idx = Some(next_idx);
            target_id = sessions[next_idx].superseded_by.clone();
        }
        if let Some(target_idx) = latest_idx {
            if target_idx != idx {
                let kname = sessions[idx].keepalive_name.clone();
                let live = sessions[idx].live;
                let pid = sessions[idx].pid;
                if sessions[target_idx].keepalive_name.is_none() && kname.is_some() {
                    sessions[target_idx].keepalive_name = kname;
                    sessions[target_idx].live |= live;
                    if sessions[target_idx].pid.is_none() {
                        sessions[target_idx].pid = pid;
                    }
                }
                drop_indices.insert(idx);
            }
        }
    }

    if !drop_indices.is_empty() {
        let mut i = 0usize;
        sessions.retain(|_| {
            let keep = !drop_indices.contains(&i);
            i += 1;
            keep
        });
    }
}

/// Scans all registered runtimes directly in-process via `seshkit-core` in parallel
/// and constructs a schema-compatible `SidebarSnapshot`.
/// (Helper `load_hidden_session_keys` reads workflow-hidden session keys.)
fn load_hidden_session_keys() -> std::collections::HashSet<String> {
    use std::sync::{Arc, Mutex, OnceLock};

    use crate::attention_signals::{open_sqlite_ro, sqlite_file_sig, SqliteFileSig};

    type HiddenCacheEntry = (
        PathBuf,
        SqliteFileSig,
        Arc<std::collections::HashSet<String>>,
    );
    static HIDDEN_CACHE: OnceLock<Mutex<Option<HiddenCacheEntry>>> = OnceLock::new();

    let db = crate::paths::hidden_sessions_db_path();
    let Some(sig) = sqlite_file_sig(&db) else {
        return std::collections::HashSet::new();
    };
    let cache = HIDDEN_CACHE.get_or_init(|| Mutex::new(None));
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_path, cached_sig, cached_keys)) = guard.as_ref() {
            if *cached_path == db && *cached_sig == sig {
                return (**cached_keys).clone();
            }
        }
    }

    let mut keys = std::collections::HashSet::new();
    if let Some(conn) = open_sqlite_ro(&db, false) {
        if let Ok(mut stmt) =
            conn.prepare("SELECT session_key, keepalive_name FROM hidden_sessions")
        {
            if let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1).unwrap_or(None),
                ))
            }) {
                for (sk, kn) in rows.flatten() {
                    if !sk.trim().is_empty() {
                        keys.insert(sk);
                    }
                    if let Some(k) = kn.filter(|s| !s.trim().is_empty()) {
                        keys.insert(k);
                    }
                }
            }
        }
    }
    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some((db, sig, Arc::new(keys.clone())));
    }
    keys
}

pub fn scan_sidebar_snapshot(cfg: &ScanConfig) -> SidebarSnapshot {
    scan_sidebar_snapshot_with_hosted(cfg).0
}

/// Filters hosted tmux sessions to match an optional runtime allowlist.
pub fn filter_hosted_by_runtimes(
    mut hosted: Vec<HostedTmuxSession>,
    filter: Option<&[String]>,
) -> Vec<HostedTmuxSession> {
    if let Some(allow) = filter {
        hosted.retain(|h| allow.iter().any(|r| r == &h.runtime));
    }
    hosted
}

/// Variant of `scan_sidebar_snapshot` that also returns the already-queried `HostedTmuxSession`
/// list so callers like `corral-daemon` avoid forking `tmux list-sessions` a second time.
pub fn scan_sidebar_snapshot_with_hosted(
    cfg: &ScanConfig,
) -> (SidebarSnapshot, Vec<HostedTmuxSession>) {
    let opts = ScanOptions {
        limit: cfg.limit_per_runtime,
        include_missing_cwd: cfg.include_missing_cwd,
        home: cfg.home.clone(),
    };
    let parsers: Vec<_> = registered_parsers()
        .into_iter()
        .filter(|parser| match cfg.runtimes_filter.as_ref() {
            Some(allow) => allow.iter().any(|r| r == parser.id()),
            None => ACTIVE_RUNTIMES.contains(&parser.id()),
        })
        .collect();

    let hidden = load_hidden_session_keys();
    let (hosted, viewed, titles, raw_results) = std::thread::scope(|scope| {
        let hosted_h = scope.spawn(list_hosted_tmux_sessions);
        let viewed_h = scope.spawn(|| load_viewed_at(&cfg.attention_db));
        let titles_h = scope.spawn(|| load_titles(&cfg.titles_path));
        let parser_handles: Vec<_> = parsers
            .iter()
            .map(|parser| {
                let hidden_ref = &hidden;
                let opts_ref = &opts;
                scope.spawn(move || {
                    let rt_id = parser.id();
                    let raw = parser
                        .scan_projected(opts_ref, cfg.include_loop_count)
                        .unwrap_or_default();
                    let raw_count = raw.len();
                    let scanned: Vec<_> = raw
                        .into_iter()
                        .filter(|info| {
                            !is_ephemeral_agent_cwd(&info.cwd)
                                && !is_noise_session_info(info)
                                && !hidden_ref.contains(&info.key())
                        })
                        .collect();
                    (rt_id, raw_count, scanned)
                })
            })
            .collect();

        let hosted = filter_hosted_by_runtimes(
            hosted_h.join().unwrap_or_default(),
            cfg.runtimes_filter.as_deref(),
        );
        let viewed = viewed_h.join().unwrap_or_default();
        let titles = titles_h.join().unwrap_or_default();
        let mut raw_results = Vec::with_capacity(parser_handles.len());
        for h in parser_handles {
            if let Ok(item) = h.join() {
                raw_results.push(item);
            }
        }
        (hosted, viewed, titles, raw_results)
    });

    let truncated_runtimes: std::collections::HashSet<&str> = raw_results
        .iter()
        .filter(|(_, raw_count, _)| *raw_count >= cfg.limit_per_runtime)
        .map(|(rt_id, _, _)| *rt_id)
        .collect();
    let ppid_map = if hosted.is_empty() {
        std::collections::HashMap::new()
    } else {
        build_ppid_map()
    };
    let claims = build_hosted_identity_index_with_ppid(&hosted, &ppid_map);
    let mut all_seshkit: Vec<seshkit_core::models::SessionInfo> = raw_results
        .into_iter()
        .flat_map(|(_rt_id, _raw_count, scanned)| scanned)
        .collect();
    // Apply OS-level live process detection (`presence/*.lock`, `conversations/*.db`, open `.jsonl`
    // / `store.db`, argv `--conversation`/`--session-id`/`--resume`, and bare Pi 1-to-1 CWD match)
    // so `s.live` and `s.pid` are populated before binding hosted tmux panes across all 6 runtimes.
    seshkit_core::liveness::apply(&mut all_seshkit, &cfg.home);

    let mut flat_sessions: Vec<SnapshotSession> = Vec::with_capacity(all_seshkit.len());
    for info in all_seshkit {
        let key = info.key();
        let viewed_at = viewed.get(&key).copied();
        let row = SnapshotSession::from_seshkit(info, None, viewed_at)
            .with_generated_title(titles.get(&key).map(String::as_str));
        flat_sessions.push(row);
    }

    annotate_keepalive_names(&mut flat_sessions, &hosted, &claims, &ppid_map);
    merge_superseded_sessions(&mut flat_sessions);

    // Hydrate any live hosted pane whose formal session ranked beyond `cfg.limit_per_runtime`
    // so resumed older sessions never degrade into provisional `<Runtime> · 新会话` cards.
    if !hosted.is_empty() {
        let mut claimed_panes: std::collections::HashSet<String> = flat_sessions
            .iter()
            .filter_map(|s| s.keepalive_name.clone())
            .collect();
        let mut existing_keys: std::collections::HashSet<String> =
            flat_sessions.iter().map(SnapshotSession::key).collect();
        let use_global_catalog = cfg.home == home_dir();
        let catalog_ready =
            use_global_catalog && crate::search_index::global_search_service().is_ready();
        let mut fallback_unmatched: Vec<&HostedTmuxSession> = Vec::new();
        for h in &hosted {
            if !ACTIVE_RUNTIMES.contains(&h.runtime.as_str())
                || claimed_panes.contains(&h.tmux_name)
                || is_ephemeral_agent_cwd(&h.cwd)
                || restarts_known_session(h, &flat_sessions)
            {
                continue;
            }
            if let Some(ref allow) = cfg.runtimes_filter {
                if !allow.iter().any(|r| r == &h.runtime) {
                    continue;
                }
            }
            if catalog_ready {
                if let Some(mut formal) = lookup_hosted_in_global_catalog(h, &claims) {
                    let key = formal.key();
                    if !is_ephemeral_agent_cwd(&formal.cwd)
                        && !hidden.contains(&key)
                        && !hidden.contains(&h.tmux_name)
                        && existing_keys.insert(key.clone())
                    {
                        formal.keepalive_name = Some(h.tmux_name.clone());
                        formal.live = true;
                        if formal.pid.is_none() {
                            formal.pid = h.pane_pid;
                        }
                        if formal.viewed_at.is_none() {
                            formal.viewed_at = viewed.get(&key).copied();
                        }
                        let formal =
                            formal.with_generated_title(titles.get(&key).map(String::as_str));
                        claimed_panes.insert(h.tmux_name.clone());
                        flat_sessions.push(formal);
                    }
                }
                continue;
            }
            if truncated_runtimes.contains(h.runtime.as_str()) {
                fallback_unmatched.push(h);
            }
        }

        if !fallback_unmatched.is_empty() {
            let hydrated = hydrate_hosted_from_seshkit(
                &fallback_unmatched,
                &claims,
                &cfg.home,
                cfg.include_missing_cwd,
                cfg.include_loop_count,
            );
            for (tmux_name, info) in hydrated {
                if is_ephemeral_agent_cwd(&info.cwd) || is_noise_session_info(&info) {
                    continue;
                }
                let key = info.key();
                if hidden.contains(&key)
                    || hidden.contains(&tmux_name)
                    || !existing_keys.insert(key.clone())
                {
                    continue;
                }
                let pane_pid = hosted
                    .iter()
                    .find(|h| h.tmux_name == tmux_name)
                    .and_then(|h| h.pane_pid);
                let viewed_at = viewed.get(&key).copied();
                let mut row =
                    SnapshotSession::from_seshkit(info, Some(tmux_name.clone()), viewed_at)
                        .with_generated_title(titles.get(&key).map(String::as_str));
                row.live = true;
                if row.pid.is_none() {
                    row.pid = pane_pid;
                }
                claimed_panes.insert(tmux_name);
                flat_sessions.push(row);
            }
        }
    }

    adopt_unmatched_hosted_sessions(
        &mut flat_sessions,
        &hosted,
        crate::attention::now_unix_f64(),
    );

    let mut sessions: BTreeMap<String, Vec<SnapshotSession>> = BTreeMap::new();
    let mut flat_order: Vec<(String, f64)> = Vec::with_capacity(flat_sessions.len());
    for row in flat_sessions {
        flat_order.push((row.key(), row.effective_mtime()));
        sessions.entry(row.source.clone()).or_default().push(row);
    }
    for rt_rows in sessions.values_mut() {
        rt_rows.sort_by(|a, b| {
            b.effective_mtime()
                .total_cmp(&a.effective_mtime())
                .then_with(|| a.id.cmp(&b.id))
        });
    }

    flat_order.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let order = flat_order.into_iter().map(|(k, _)| k).collect();

    (
        SidebarSnapshot {
            version: SNAPSHOT_SCHEMA_VERSION,
            order,
            sessions,
        },
        hosted,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stub_snap_session(source: &str, id: &str, pid: Option<u32>) -> SnapshotSession {
        SnapshotSession {
            source: source.into(),
            id: id.into(),
            short_id: id.chars().take(8).collect(),
            keepalive_name: None,
            path: format!("/tmp/{id}.jsonl"),
            cwd: "/tmp".into(),
            cwd_display: "/tmp".into(),
            mtime: 1700000100.0,
            display_time: "just now".into(),
            time_source: "event".into(),
            event_time: Some(1700000100.0),
            file_mtime: 1700000100.0,
            size_bytes: 128,
            size_kb: 0.1,
            native_title: Some("Test".into()),
            fallback_title: "Test".into(),
            status_tag: String::new(),
            live: pid.is_some(),
            pid,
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
    fn parses_corral_pickup_and_sc_hosted_names() {
        assert_eq!(
            parse_hosted_session_name("corral-codex-12345678"),
            Some(("codex".into(), "12345678".into()))
        );
        assert_eq!(
            parse_hosted_session_name("pickup-claude-abcdef01"),
            Some(("claude".into(), "abcdef01".into()))
        );
        assert_eq!(
            parse_hosted_session_name("sc-pi-99aa"),
            Some(("pi".into(), "99aa".into()))
        );
        assert_eq!(
            parse_hosted_session_name("seshctl-corral-pi-fc0a3356"),
            Some(("pi".into(), "fc0a3356".into()))
        );
        assert_eq!(
            parse_hosted_session_name("seshctl-default-codex-abcdef12"),
            Some(("codex".into(), "abcdef12".into()))
        );
        assert_eq!(parse_hosted_session_name("seshctl-corral-onlytwo"), None);
        assert_eq!(parse_hosted_session_name("seshctl--pi-12345678"), None);
        assert_eq!(parse_hosted_session_name("random-tmux"), None);
    }

    #[test]
    fn annotate_binds_provisional_pi_claim_and_exact_or_descendant_pids_exclusively() {
        let mut sessions = vec![
            stub_snap_session("pi", "01a2470f-0de3-7720-9ea6-709500b523ab", None),
            stub_snap_session("claude", "claude-child", Some(2002)),
            stub_snap_session("opencode", "ses_54113c27abcdef", None),
        ];
        let hosted = vec![
            HostedTmuxSession {
                tmux_name: "corral-pi-54113c27".into(),
                runtime: "pi".into(),
                ident: "54113c27".into(),
                cwd: "/tmp".into(),
                created_ts: 1700000000.0,
                activity_ts: 1700000100.0,
                pane_pid: Some(1000),
            },
            HostedTmuxSession {
                tmux_name: "corral-claude-99887766".into(),
                runtime: "claude".into(),
                ident: "99887766".into(),
                cwd: "/tmp".into(),
                created_ts: 1700000000.0,
                activity_ts: 1700000100.0,
                pane_pid: Some(2000),
            },
            HostedTmuxSession {
                tmux_name: "corral-opencode-54113c27".into(),
                runtime: "opencode".into(),
                ident: "54113c27".into(),
                cwd: "/tmp".into(),
                created_ts: 1700000000.0,
                activity_ts: 1700000100.0,
                pane_pid: Some(3000),
            },
        ];
        let mut claims = HostedIdentityIndex::default();
        claims.by_session_id.insert(
            ("pi".into(), "01a2470f-0de3-7720-9ea6-709500b523ab".into()),
            "corral-pi-54113c27".into(),
        );
        let mut ppid_map = std::collections::HashMap::new();
        ppid_map.insert(2001, 2000);
        ppid_map.insert(2002, 2001);

        annotate_keepalive_names(&mut sessions, &hosted, &claims, &ppid_map);

        // Pi provisional ident bound via claim -> live = true + keepalive_name set.
        assert_eq!(
            sessions[0].keepalive_name.as_deref(),
            Some("corral-pi-54113c27")
        );
        assert!(sessions[0].live);
        // Claude bound via descendant pid chain 2002 -> 2001 -> 2000.
        assert_eq!(
            sessions[1].keepalive_name.as_deref(),
            Some("corral-claude-99887766")
        );
        assert!(sessions[1].live);
        // OpenCode short random ident must NOT accidentally bind without a claim.
        assert_eq!(sessions[2].keepalive_name, None);
    }

    #[test]
    fn annotate_clears_ghost_external_live_when_pid_belongs_to_claimed_hosted_pane() {
        let mut owned = stub_snap_session("pi", "22b73d3b", None);
        owned.live = false;
        let mut ghost = stub_snap_session("pi", "4ccbf2fe", Some(67695));
        ghost.live = true;
        ghost.pid_started_at = Some(1797153235);
        let mut sessions = vec![owned, ghost];
        let hosted = vec![HostedTmuxSession {
            tmux_name: "corral-pi-22b73d3b".into(),
            runtime: "pi".into(),
            ident: "22b73d3b".into(),
            cwd: "/Users/me/Codes".into(),
            created_ts: 1797153235.0,
            activity_ts: 1797160783.0,
            pane_pid: Some(67695),
        }];
        let mut claims = HostedIdentityIndex::default();
        claims.by_session_id.insert(
            ("pi".into(), "22b73d3b".into()),
            "corral-pi-22b73d3b".into(),
        );

        annotate_keepalive_names(
            &mut sessions,
            &hosted,
            &claims,
            &std::collections::HashMap::new(),
        );

        assert_eq!(
            sessions[0].keepalive_name.as_deref(),
            Some("corral-pi-22b73d3b")
        );
        assert!(sessions[0].live);
        assert_eq!(sessions[0].pid, Some(67695));
        assert!(
            !sessions[1].live && sessions[1].pid.is_none() && sessions[1].pid_started_at.is_none(),
            "unhosted session must not keep ghost External live state when its PID belongs to a claimed hosted pane"
        );
    }

    #[test]
    fn adopt_unmatched_hosted_creates_provisional_and_filters_shell_ephemeral_and_restart() {
        let mut formal = stub_snap_session("codex", "abcdef01-1111-2222-3333-444444444444", None);
        formal.keepalive_name = None;
        let mut claimed = stub_snap_session("pi", "01a2470f-0de3-7720-9ea6-709500b523ab", None);
        claimed.keepalive_name = Some("corral-pi-54113c27".into());
        let mut sessions = vec![formal, claimed];

        let hosted = vec![
            // Brand-new empty Pi pane -> MUST be adopted as provisional with created_ts.
            HostedTmuxSession {
                tmux_name: "corral-pi-e1851c2e".into(),
                runtime: "pi".into(),
                ident: "e1851c2e".into(),
                cwd: "/Users/dev/NeatEditor".into(),
                created_ts: 1796489963.0,
                activity_ts: 1796489965.0,
                pane_pid: Some(45904),
            },
            // Already claimed by formal session -> MUST NOT duplicate.
            HostedTmuxSession {
                tmux_name: "corral-pi-54113c27".into(),
                runtime: "pi".into(),
                ident: "54113c27".into(),
                cwd: "/Users/dev/NeatEditor".into(),
                created_ts: 1796488498.0,
                activity_ts: 1796489773.0,
                pane_pid: Some(15636),
            },
            // Restarting known Codex session (ident matches formal id prefix) -> MUST NOT flash duplicate provisional.
            HostedTmuxSession {
                tmux_name: "corral-codex-abcdef01".into(),
                runtime: "codex".into(),
                ident: "abcdef01".into(),
                cwd: "/tmp".into(),
                created_ts: 1796489900.0,
                activity_ts: 1796489900.0,
                pane_pid: Some(50000),
            },
            // Project shell pane -> MUST NOT be adopted.
            HostedTmuxSession {
                tmux_name: "corral-shell-77c169da".into(),
                runtime: "shell".into(),
                ident: "77c169da".into(),
                cwd: "/Users/dev/Codes".into(),
                created_ts: 1796480386.0,
                activity_ts: 1796480386.0,
                pane_pid: Some(59094),
            },
            // Ephemeral oc-manager-* cwd -> MUST NOT be adopted.
            HostedTmuxSession {
                tmux_name: "corral-claude-deadbeef".into(),
                runtime: "claude".into(),
                ident: "deadbeef".into(),
                cwd: "/tmp/oc-manager-claude/run1".into(),
                created_ts: 1796489900.0,
                activity_ts: 1796489900.0,
                pane_pid: Some(51000),
            },
        ];

        adopt_unmatched_hosted_sessions(&mut sessions, &hosted, 1796490000.0);

        let provs: Vec<&SnapshotSession> = sessions
            .iter()
            .filter(|s| s.time_source == "provisional")
            .collect();
        assert_eq!(provs.len(), 1);
        assert_eq!(provs[0].key(), "pi:e1851c2e");
        assert_eq!(provs[0].fallback_title, "Pi · 新会话");
        assert_eq!(
            provs[0].keepalive_name.as_deref(),
            Some("corral-pi-e1851c2e")
        );
        assert_eq!(provs[0].mtime, 1796489963.0);
        assert!(provs[0].live);
        assert_eq!(provs[0].status_tag, "⏳待回复");
    }

    #[test]
    fn reconcile_live_hosted_overlay_adds_new_and_drops_dead_provisional() {
        let mut snap = SidebarSnapshot {
            version: SNAPSHOT_SCHEMA_VERSION,
            order: Vec::new(),
            sessions: BTreeMap::new(),
        };
        let hosted_initial = vec![HostedTmuxSession {
            tmux_name: "corral-pi-e1851c2e".into(),
            runtime: "pi".into(),
            ident: "e1851c2e".into(),
            cwd: "/Users/dev/NeatEditor".into(),
            created_ts: 1796489963.0,
            activity_ts: 1796489965.0,
            pane_pid: Some(45904),
        }];
        reconcile_live_hosted_overlay(&mut snap, &hosted_initial, 1796490000.0);
        assert_eq!(snap.total_sessions(), 1);
        assert_eq!(snap.order, vec!["pi:e1851c2e".to_string()]);

        // When pane dies, provisional card is dropped immediately.
        reconcile_live_hosted_overlay(&mut snap, &[], 1796490010.0);
        assert_eq!(snap.total_sessions(), 0);
        assert!(snap.order.is_empty());
    }

    #[test]
    fn antigravity_and_six_runtimes_promote_provisional_without_duplicates_and_emit_aliases() {
        // Reproduces the exact screenshot regression:
        // `corral-antigravity-704a47c3` (pane_pid=94860) creates canonical session
        // `1365c5c1-6070-409a-8e11-552a0acd355d` (pid=Some(94860) from seshkit liveness).
        // Also verifies all 6 active runtimes promote cleanly and never duplicate when 2
        // concurrent panes run in the same CWD.
        let mut snap = SidebarSnapshot {
            version: SNAPSHOT_SCHEMA_VERSION,
            order: Vec::new(),
            sessions: BTreeMap::new(),
        };
        let hosted = vec![
            HostedTmuxSession {
                tmux_name: "corral-antigravity-704a47c3".into(),
                runtime: "antigravity".into(),
                ident: "704a47c3".into(),
                cwd: "/Users/dev/Corral".into(),
                created_ts: 1796527900.0,
                activity_ts: 1796527930.0,
                pane_pid: Some(94860),
            },
            HostedTmuxSession {
                tmux_name: "corral-antigravity-f8b8295b".into(),
                runtime: "antigravity".into(),
                ident: "f8b8295b".into(),
                cwd: "/Users/dev/Corral".into(),
                created_ts: 1796527910.0,
                activity_ts: 1796527935.0,
                pane_pid: Some(99952),
            },
            HostedTmuxSession {
                tmux_name: "corral-claude-ab12cd34".into(),
                runtime: "claude".into(),
                ident: "ab12cd34".into(),
                cwd: "/Users/dev/Corral".into(),
                created_ts: 1796527920.0,
                activity_ts: 1796527940.0,
                pane_pid: Some(31001),
            },
            HostedTmuxSession {
                tmux_name: "corral-cursor-cc11dd22".into(),
                runtime: "cursor".into(),
                ident: "cc11dd22".into(),
                cwd: "/Users/dev/Corral".into(),
                created_ts: 1796527921.0,
                activity_ts: 1796527941.0,
                pane_pid: Some(31002),
            },
            HostedTmuxSession {
                tmux_name: "corral-codex-ee33ff44".into(),
                runtime: "codex".into(),
                ident: "ee33ff44".into(),
                cwd: "/Users/dev/Corral".into(),
                created_ts: 1796527922.0,
                activity_ts: 1796527942.0,
                pane_pid: Some(31003),
            },
        ];

        // Phase 1: Before any runtime writes history, all 5 panes appear as provisional cards.
        reconcile_live_hosted_overlay(&mut snap, &hosted, 1796527945.0);
        assert_eq!(snap.total_sessions(), 5);
        assert!(snap
            .sessions
            .values()
            .flatten()
            .all(|s| s.time_source == "provisional"));

        // Phase 2: Formal sessions appear on disk with real PIDs populated by `seshkit_core::liveness::apply`.
        snap.sessions
            .entry("antigravity".into())
            .or_default()
            .extend([
                stub_snap_session(
                    "antigravity",
                    "1365c5c1-6070-409a-8e11-552a0acd355d",
                    Some(94860),
                ),
                stub_snap_session(
                    "antigravity",
                    "f938d3fc-5df3-4dd5-b02f-aab8a1439ce0",
                    Some(99952),
                ),
            ]);
        snap.sessions
            .entry("claude".into())
            .or_default()
            .push(stub_snap_session(
                "claude",
                "ab12cd34-1111-4222-8333-444444444444",
                Some(31001),
            ));
        snap.sessions
            .entry("cursor".into())
            .or_default()
            .push(stub_snap_session(
                "cursor",
                "99998888-7777-4666-8555-444444444444",
                Some(31002),
            ));
        snap.sessions
            .entry("codex".into())
            .or_default()
            .push(stub_snap_session(
                "codex",
                "01a20000-0000-7000-8000-000000000001",
                Some(31003),
            ));

        reconcile_live_hosted_overlay(&mut snap, &hosted, 1796527950.0);

        // Zero provisional cards remain; exactly 5 canonical sessions bound 1-to-1 to their panes.
        let all: Vec<&SnapshotSession> = snap.sessions.values().flatten().collect();
        assert_eq!(
            all.len(),
            5,
            "expected 0 duplicate provisional cards, got: {all:#?}"
        );
        assert!(all.iter().all(|s| s.time_source != "provisional"));

        let by_id: std::collections::HashMap<&str, &SnapshotSession> =
            all.iter().map(|s| (s.id.as_str(), *s)).collect();
        assert_eq!(
            by_id["1365c5c1-6070-409a-8e11-552a0acd355d"]
                .keepalive_name
                .as_deref(),
            Some("corral-antigravity-704a47c3")
        );
        assert_eq!(
            by_id["f938d3fc-5df3-4dd5-b02f-aab8a1439ce0"]
                .keepalive_name
                .as_deref(),
            Some("corral-antigravity-f8b8295b")
        );
        assert_eq!(
            by_id["ab12cd34-1111-4222-8333-444444444444"]
                .keepalive_name
                .as_deref(),
            Some("corral-claude-ab12cd34")
        );
        assert_eq!(
            by_id["99998888-7777-4666-8555-444444444444"]
                .keepalive_name
                .as_deref(),
            Some("corral-cursor-cc11dd22")
        );
        assert_eq!(
            by_id["01a20000-0000-7000-8000-000000000001"]
                .keepalive_name
                .as_deref(),
            Some("corral-codex-ee33ff44")
        );

        // Aliases map every provisional key to its canonical key for Mac/iPhone/TUI migration.
        let aliases = resolve_hosted_aliases_with(&snap, &hosted);
        assert_eq!(
            aliases.get("antigravity:704a47c3").map(String::as_str),
            Some("antigravity:1365c5c1-6070-409a-8e11-552a0acd355d")
        );
        assert_eq!(
            aliases.get("antigravity:f8b8295b").map(String::as_str),
            Some("antigravity:f938d3fc-5df3-4dd5-b02f-aab8a1439ce0")
        );
        assert_eq!(
            aliases.get("claude:ab12cd34").map(String::as_str),
            Some("claude:ab12cd34-1111-4222-8333-444444444444")
        );
        assert_eq!(
            aliases.get("cursor:cc11dd22").map(String::as_str),
            Some("cursor:99998888-7777-4666-8555-444444444444")
        );
        assert_eq!(
            aliases.get("codex:ee33ff44").map(String::as_str),
            Some("codex:01a20000-0000-7000-8000-000000000001")
        );

        // Phase 3: Stopping one hosted pane immediately clears keepalive_name, live, and pid
        // (no ghost external-live flicker until the next daemon scan tick).
        let remaining_hosted: Vec<HostedTmuxSession> = hosted
            .into_iter()
            .filter(|h| h.tmux_name != "corral-antigravity-704a47c3")
            .collect();
        reconcile_live_hosted_overlay(&mut snap, &remaining_hosted, 1796527960.0);
        let stopped = snap
            .sessions
            .values()
            .flatten()
            .find(|s| s.id == "1365c5c1-6070-409a-8e11-552a0acd355d")
            .unwrap();
        assert_eq!(stopped.keepalive_name, None);
        assert!(!stopped.live);
        assert_eq!(stopped.pid, None);
    }

    #[test]
    fn noise_filter_and_superseded_merge_work() {
        assert!(is_title_noise_text("你将看到一批编程助手会话的摘录\n{}"));
        assert!(is_title_noise_text("你是 OpenConductor 的管理者 Agent"));
        assert!(!is_title_noise_text("Fix login timeout"));

        let mut old = stub_snap_session("claude", "old-id", Some(1111));
        old.keepalive_name = Some("corral-claude-oldid".into());
        old.superseded_by = Some("new-id".into());
        let new = stub_snap_session("claude", "new-id", None);
        let mut sessions = vec![old, new];
        merge_superseded_sessions(&mut sessions);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "new-id");
        assert_eq!(
            sessions[0].keepalive_name.as_deref(),
            Some("corral-claude-oldid")
        );
        assert!(sessions[0].live);
        assert_eq!(sessions[0].pid, Some(1111));
    }

    #[test]
    fn reconcile_live_hosted_overlay_hydrates_out_of_window_formal_session_and_retires_provisional()
    {
        // Start with a 200-capped snapshot that missed an older formal Antigravity session
        // (`5a586db7-616b-4c96-b51b-b6e8459e852f`) and previously adopted a bogus provisional card.
        let mut bogus_prov = stub_snap_session("antigravity", "5a586db7", Some(9001));
        bogus_prov.path = String::new();
        bogus_prov.time_source = "provisional".into();
        bogus_prov.fallback_title = "Antigravity · 新会话".into();
        bogus_prov.keepalive_name = Some("corral-antigravity-5a586db7".into());
        bogus_prov.live = true;

        let mut snap = SidebarSnapshot {
            version: SNAPSHOT_SCHEMA_VERSION,
            order: vec![bogus_prov.key()],
            sessions: BTreeMap::from([("antigravity".to_string(), vec![bogus_prov])]),
        };

        let hosted = vec![
            HostedTmuxSession {
                tmux_name: "corral-antigravity-5a586db7".into(),
                runtime: "antigravity".into(),
                ident: "5a586db7".into(),
                cwd: "/tmp/corral".into(),
                created_ts: 1796550893.0,
                activity_ts: 1796550893.0,
                pane_pid: Some(9001),
            },
            HostedTmuxSession {
                tmux_name: "corral-antigravity-bfb6705e".into(),
                runtime: "antigravity".into(),
                ident: "bfb6705e".into(),
                cwd: "/tmp/corral".into(),
                created_ts: 1796550900.0,
                activity_ts: 1796550900.0,
                pane_pid: Some(9002),
            },
        ];

        let mut historical_formal =
            stub_snap_session("antigravity", "5a586db7-616b-4c96-b51b-b6e8459e852f", None);
        historical_formal.native_title = Some("🎨 优化Agent TUI颜色与灰度".into());
        historical_formal.fallback_title = "🎨 优化Agent TUI颜色与灰度".into();
        historical_formal.mtime = 1795334774.0;

        reconcile_live_hosted_overlay_with_lookup(&mut snap, &hosted, 1796551000.0, |h, _| {
            if h.runtime == "antigravity" && h.ident == "5a586db7" {
                Some(historical_formal.clone())
            } else {
                None
            }
        });

        let rows = snap.sessions.get("antigravity").unwrap();
        // Formal session hydrated and bound; bogus provisional card retired; genuinely new pane kept provisional.
        assert_eq!(rows.len(), 2);
        let formal = rows
            .iter()
            .find(|s| s.id == "5a586db7-616b-4c96-b51b-b6e8459e852f")
            .expect("out-of-window formal session must be hydrated");
        assert_eq!(
            formal.keepalive_name.as_deref(),
            Some("corral-antigravity-5a586db7")
        );
        assert!(formal.live);
        assert_eq!(formal.pid, Some(9001));
        assert_eq!(formal.display_title(), "🎨 优化Agent TUI颜色与灰度");
        assert!(
            rows.iter().all(|s| s.id != "5a586db7"),
            "provisional duplicate must be retired once formal session hydrates"
        );

        let genuinely_new = rows
            .iter()
            .find(|s| s.id == "bfb6705e")
            .expect("genuinely new empty pane should remain provisional");
        assert_eq!(genuinely_new.time_source, "provisional");
        assert_eq!(genuinely_new.fallback_title, "Antigravity · 新会话");

        // Alias map emits provisional -> canonical so clients holding the provisional key promote seamlessly.
        let aliases = resolve_hosted_aliases_with(&snap, &hosted);
        assert_eq!(
            aliases.get("antigravity:5a586db7").map(String::as_str),
            Some("antigravity:5a586db7-616b-4c96-b51b-b6e8459e852f")
        );
    }

    #[test]
    fn antigravity_hosted_log_binds_tier1_without_pid_match() {
        let tmp = std::env::temp_dir().join(format!(
            "corral-agy-tier1-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let log_dir = tmp.join("cache").join("agy-logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let ident = "7770a59b";
        let uuid = "4de6e32d-0414-422d-ba70-70d383282c01";
        std::fs::write(
            log_dir.join(format!("{ident}.log")),
            format!("I1221 10:15:10.677 1 server.go:1579] Created conversation {uuid}\n"),
        )
        .unwrap();

        let parsed =
            crate::model_switch::agy_state::conversation_uuid_for_hosted_ident_in(&log_dir, ident);
        assert_eq!(parsed.as_deref(), Some(uuid));

        // Simulate Tier-1 index binding without any OS PID match.
        let mut idx = HostedIdentityIndex::default();
        let cid = parsed.unwrap();
        let tmux_name = format!("corral-antigravity-{ident}");
        idx.by_session_id
            .insert(("antigravity".to_string(), cid.clone()), tmux_name.clone());
        idx.provisional_to_canonical
            .insert(format!("antigravity:{ident}"), format!("antigravity:{cid}"));

        let hosted = vec![HostedTmuxSession {
            tmux_name: tmux_name.clone(),
            runtime: "antigravity".into(),
            ident: ident.into(),
            cwd: "/Users/me/Codes".into(),
            created_ts: 1797819299.0,
            activity_ts: 1797819320.0,
            pane_pid: None,
        }];
        let mut sessions = vec![stub_snap_session("antigravity", uuid, None)];
        annotate_keepalive_names(
            &mut sessions,
            &hosted,
            &idx,
            &std::collections::HashMap::new(),
        );
        assert_eq!(
            sessions[0].keepalive_name.as_deref(),
            Some(tmux_name.as_str())
        );
        assert!(sessions[0].live);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn filter_hosted_by_runtimes_blocks_unmatched_adoption() {
        let hosted = vec![
            HostedTmuxSession {
                tmux_name: "corral-pi-11111111".into(),
                runtime: "pi".into(),
                ident: "11111111".into(),
                cwd: "/Users/me/Codes".into(),
                created_ts: 1797819299.0,
                activity_ts: 1797819320.0,
                pane_pid: None,
            },
            HostedTmuxSession {
                tmux_name: "corral-antigravity-22222222".into(),
                runtime: "antigravity".into(),
                ident: "22222222".into(),
                cwd: "/Users/me/Codes".into(),
                created_ts: 1797819299.0,
                activity_ts: 1797819320.0,
                pane_pid: None,
            },
            HostedTmuxSession {
                tmux_name: "corral-cursor-33333333".into(),
                runtime: "cursor".into(),
                ident: "33333333".into(),
                cwd: "/Users/me/Codes".into(),
                created_ts: 1797819299.0,
                activity_ts: 1797819320.0,
                pane_pid: None,
            },
        ];

        // Allowlist ["cursor"]: only cursor survives adoption.
        let cursor_only = filter_hosted_by_runtimes(hosted.clone(), Some(&["cursor".to_string()]));
        let mut sessions = Vec::new();
        adopt_unmatched_hosted_sessions(&mut sessions, &cursor_only, 1797819400.0);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].source, "cursor");

        // Empty allowlist (unknown/dormant runtime): zero hosted panes adopted.
        let empty = filter_hosted_by_runtimes(hosted.clone(), Some(&[]));
        let mut none_sessions = Vec::new();
        adopt_unmatched_hosted_sessions(&mut none_sessions, &empty, 1797819400.0);
        assert!(none_sessions.is_empty());

        // No filter: all active hosted panes remain eligible.
        let all = filter_hosted_by_runtimes(hosted, None);
        let mut all_sessions = Vec::new();
        adopt_unmatched_hosted_sessions(&mut all_sessions, &all, 1797819400.0);
        assert_eq!(all_sessions.len(), 3);
    }

    #[test]
    fn ghost_pid_cleared_for_unmatched_provisional_and_subagent_descendant() {
        let mut ghost_exact = stub_snap_session("pi", "older-exited", Some(42000));
        ghost_exact.live = true;
        ghost_exact.pid_started_at = Some(1797000000);
        let mut ghost_subagent = stub_snap_session("pi", "subagent-ghost", Some(42005));
        ghost_subagent.live = true;
        ghost_subagent.pid_started_at = Some(1797000005);
        let mut unrelated = stub_snap_session("pi", "genuinely-external", Some(99999));
        unrelated.live = true;

        // Hosted provisional Pi pane whose claim points to a not-yet-scanned session id.
        let hosted = vec![HostedTmuxSession {
            tmux_name: "corral-pi-abcd1234".into(),
            runtime: "pi".into(),
            ident: "abcd1234".into(),
            cwd: "/Users/me/Codes".into(),
            created_ts: 1797100000.0,
            activity_ts: 1797100010.0,
            pane_pid: Some(42000),
        }];
        let mut claims = HostedIdentityIndex::default();
        claims.by_session_id.insert(
            ("pi".into(), "unscanned-new-session".into()),
            "corral-pi-abcd1234".into(),
        );
        claims.claimed_panes.insert("corral-pi-abcd1234".into());

        let mut ppid_map = std::collections::HashMap::new();
        ppid_map.insert(42001, 42000);
        ppid_map.insert(42005, 42001);

        let mut sessions = vec![ghost_exact, ghost_subagent, unrelated];
        annotate_keepalive_names(&mut sessions, &hosted, &claims, &ppid_map);

        // Claimed Pi pane must NOT hijack wrong session via Tier 2a/2b.
        assert!(sessions.iter().all(|s| s.keepalive_name.is_none()));
        // Both exact pane_pid and descendant subagent PID must have ghost live cleared.
        assert!(!sessions[0].live && sessions[0].pid.is_none());
        assert!(!sessions[1].live && sessions[1].pid.is_none());
        // Truly external process PID remains untouched.
        assert!(sessions[2].live && sessions[2].pid == Some(99999));
    }

    #[test]
    fn stale_pi_claim_recovers_via_live_pane_pid_and_fallback_scan() {
        let tmp = std::env::temp_dir().join(format!(
            "corral-pi-stale-claim-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let claims_dir = crate::identity::pi_claims_dir(Some(&tmp));
        std::fs::create_dir_all(&claims_dir).unwrap();
        let my_pid = std::process::id();
        let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(300);

        // Claim 1: direct ident file mtime is stale (>60s), e.g. right after system sleep.
        let direct_path = claims_dir.join("abcd1111.json");
        std::fs::write(
            &direct_path,
            format!(
                r#"{{"instanceId":"abcd1111","sessionId":"sess-sleep-direct","sessionFile":"/tmp/direct.jsonl","cwd":"/tmp","state":"active","pid":{my_pid}}}"#
            ),
        )
        .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&direct_path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old_time))
            .unwrap();

        let hosted_direct = vec![HostedTmuxSession {
            tmux_name: "corral-pi-abcd1111".into(),
            runtime: "pi".into(),
            ident: "abcd1111".into(),
            cwd: "/tmp".into(),
            created_ts: 1797100000.0,
            activity_ts: 1797100010.0,
            pane_pid: Some(my_pid),
        }];
        let idx = build_hosted_identity_index_with_ppid_in(
            &hosted_direct,
            &std::collections::HashMap::new(),
            Some(&tmp),
        );
        assert_eq!(
            idx.lookup("pi", "sess-sleep-direct", "", "/tmp/direct.jsonl"),
            Some("corral-pi-abcd1111")
        );
        assert!(idx.claimed_panes.contains("corral-pi-abcd1111"));

        // Claim 2: mismatched instance_id (e.g. restarted pane), recovered uniquely via live PID.
        let hosted_mismatched = vec![HostedTmuxSession {
            tmux_name: "corral-pi-zzzz9999".into(),
            runtime: "pi".into(),
            ident: "zzzz9999".into(),
            cwd: "/tmp".into(),
            created_ts: 1797100000.0,
            activity_ts: 1797100010.0,
            pane_pid: Some(my_pid),
        }];
        let idx2 = build_hosted_identity_index_with_ppid_in(
            &hosted_mismatched,
            &std::collections::HashMap::new(),
            Some(&tmp),
        );
        assert_eq!(
            idx2.lookup("pi", "sess-sleep-direct", "", "/tmp/direct.jsonl"),
            Some("corral-pi-zzzz9999")
        );
        assert!(idx2.claimed_panes.contains("corral-pi-zzzz9999"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn annotate_rebinds_pane_when_claimed_session_switches_in_place() {
        let mut old_sess = stub_snap_session("pi", "old-sess", Some(55000));
        old_sess.keepalive_name = Some("corral-pi-55555555".into());
        old_sess.live = true;
        let new_sess = stub_snap_session("pi", "new-sess", None);
        let hosted = vec![HostedTmuxSession {
            tmux_name: "corral-pi-55555555".into(),
            runtime: "pi".into(),
            ident: "55555555".into(),
            cwd: "/tmp".into(),
            created_ts: 1797100000.0,
            activity_ts: 1797100010.0,
            pane_pid: Some(55000),
        }];
        let mut claims = HostedIdentityIndex::default();
        claims.by_session_id.insert(
            ("pi".into(), "new-sess".into()),
            "corral-pi-55555555".into(),
        );
        claims.claimed_panes.insert("corral-pi-55555555".into());

        let mut sessions = vec![old_sess, new_sess];
        annotate_keepalive_names(
            &mut sessions,
            &hosted,
            &claims,
            &std::collections::HashMap::new(),
        );
        assert_eq!(sessions[0].keepalive_name, None);
        assert!(!sessions[0].live && sessions[0].pid.is_none());
        assert_eq!(
            sessions[1].keepalive_name.as_deref(),
            Some("corral-pi-55555555")
        );
        assert!(sessions[1].live);
    }

    #[test]
    fn all_six_active_runtimes_never_misclassify_hosted_pane_as_external_live() {
        let hosted = vec![
            HostedTmuxSession {
                tmux_name: "corral-claude-11111111".into(),
                runtime: "claude".into(),
                ident: "11111111".into(),
                cwd: "/tmp".into(),
                created_ts: 100.0,
                activity_ts: 100.0,
                pane_pid: Some(1001),
            },
            HostedTmuxSession {
                tmux_name: "corral-codex-22222222".into(),
                runtime: "codex".into(),
                ident: "22222222".into(),
                cwd: "/tmp".into(),
                created_ts: 100.0,
                activity_ts: 100.0,
                pane_pid: Some(1002),
            },
            HostedTmuxSession {
                tmux_name: "corral-opencode-33333333".into(),
                runtime: "opencode".into(),
                ident: "33333333".into(),
                cwd: "/tmp".into(),
                created_ts: 100.0,
                activity_ts: 100.0,
                pane_pid: Some(1003),
            },
            HostedTmuxSession {
                tmux_name: "corral-cursor-44444444".into(),
                runtime: "cursor".into(),
                ident: "44444444".into(),
                cwd: "/tmp".into(),
                created_ts: 100.0,
                activity_ts: 100.0,
                pane_pid: Some(1004),
            },
            HostedTmuxSession {
                tmux_name: "corral-pi-55555555".into(),
                runtime: "pi".into(),
                ident: "55555555".into(),
                cwd: "/tmp".into(),
                created_ts: 100.0,
                activity_ts: 100.0,
                pane_pid: Some(1005),
            },
            HostedTmuxSession {
                tmux_name: "corral-antigravity-66666666".into(),
                runtime: "antigravity".into(),
                ident: "66666666".into(),
                cwd: "/tmp".into(),
                created_ts: 100.0,
                activity_ts: 100.0,
                pane_pid: Some(1006),
            },
        ];
        let mut sessions = vec![
            stub_snap_session("claude", "11111111-aaaa-4aaa-8aaa-aaaaaaaaaaaa", Some(1001)),
            stub_snap_session("codex", "01a20000-0000-7000-8000-222222222222", Some(1002)),
            stub_snap_session("opencode", "ses_33333333abcdef", Some(1003)),
            stub_snap_session("cursor", "cur-44444444", Some(1004)),
            stub_snap_session("pi", "pi-55555555", Some(1005)),
            stub_snap_session(
                "antigravity",
                "66666666-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
                Some(1006),
            ),
        ];
        let mut claims = HostedIdentityIndex::default();
        claims.by_session_id.insert(
            ("opencode".into(), "ses_33333333abcdef".into()),
            "corral-opencode-33333333".into(),
        );
        claims
            .claimed_panes
            .insert("corral-opencode-33333333".into());
        claims.by_session_id.insert(
            ("pi".into(), "pi-55555555".into()),
            "corral-pi-55555555".into(),
        );
        claims.claimed_panes.insert("corral-pi-55555555".into());

        annotate_keepalive_names(
            &mut sessions,
            &hosted,
            &claims,
            &std::collections::HashMap::new(),
        );
        for s in &sessions {
            assert!(
                s.live && s.keepalive_name.is_some(),
                "runtime {} must stay hosted, not external live: {s:?}",
                s.source
            );
        }
    }

    #[test]
    fn benign_tmux_empty_errors_are_recognized() {
        assert!(is_benign_tmux_empty_error(
            "no server running on /tmp/tmux-501/corral-keepalive"
        ));
        assert!(is_benign_tmux_empty_error(
            "error connecting to /tmp/sock (No such file or directory)"
        ));
        assert!(is_benign_tmux_empty_error("can't find session: foo"));
        assert!(!is_benign_tmux_empty_error("server exited unexpectedly"));
        assert!(!is_benign_tmux_empty_error("Permission denied"));
    }

    #[test]
    fn ephemeral_cwd_marker_matches_e2e_prefixes_and_ignore_file_without_matching_plain_tmp() {
        // Path-segment prefixes survive temp-dir teardown (non-existent paths still match).
        assert!(has_ephemeral_cwd_marker(
            "/tmp/corral-e2e-apple-99999/claude"
        ));
        assert!(has_ephemeral_cwd_marker("/tmp/corral-6rt-e2e-codex-12345"));
        assert!(has_ephemeral_cwd_marker("/tmp/oc-manager-job-1/work"));

        // Generic /tmp workspaces must remain visible per SeshKit CONTRACT.
        assert!(!has_ephemeral_cwd_marker("/tmp"));
        assert!(!has_ephemeral_cwd_marker("/tmp/my-real-scratch-project"));
        assert!(!has_ephemeral_cwd_marker(""));

        // `.seshkit-ignore` sentinel in ancestor directory also matches.
        let root = std::env::temp_dir().join(format!(
            "corral-scanner-ignore-check-{}",
            std::process::id()
        ));
        let nested = root.join("child");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&nested).unwrap();
        assert!(!has_ephemeral_cwd_marker(&nested.display().to_string()));
        std::fs::write(root.join(".seshkit-ignore"), "").unwrap();
        assert!(has_ephemeral_cwd_marker(&nested.display().to_string()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn find_hosted_pane_via_owner_lock_matches_seshctl_prefixed_pi_pane() {
        let root =
            std::env::temp_dir().join(format!("corral-scanner-owner-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let sess_file = root.join("2026-12-26T17-01-23-505Z_55698006.jsonl");
        std::fs::write(
            &sess_file, "{}
",
        )
        .unwrap();
        let sess_str = sess_file.to_string_lossy().to_string();

        let lock_path = crate::identity::pi_owner_lock_path(&sess_str, Some(&root));
        std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let payload = serde_json::json!({
            "protocolVersion": 1,
            "canonicalSessionFile": sess_str,
            "instanceId": "fc0a3356776a",
            "pid": std::process::id(),
            "tmuxSocket": "/private/tmp/tmux-501/corral-keepalive"
        });
        std::fs::write(&lock_path, payload.to_string()).unwrap();

        let hosted = vec![HostedTmuxSession {
            tmux_name: "seshctl-corral-pi-fc0a3356".into(),
            runtime: "pi".into(),
            ident: "fc0a3356".into(),
            cwd: "/tmp/voxlab".into(),
            created_ts: 1.0,
            activity_ts: 1.0,
            pane_pid: Some(std::process::id()),
        }];

        // Matches by exact PID.
        assert_eq!(
            find_hosted_pane_via_owner_lock_in(&hosted, "pi", &sess_str, Some(&root)),
            Some("seshctl-corral-pi-fc0a3356".into())
        );

        // Also matches by 8-char prefix of 12-char instanceId when pane_pid differs.
        let hosted_prefix = vec![HostedTmuxSession {
            tmux_name: "seshctl-corral-pi-fc0a3356".into(),
            runtime: "pi".into(),
            ident: "fc0a3356".into(),
            cwd: "/tmp/voxlab".into(),
            created_ts: 1.0,
            activity_ts: 1.0,
            pane_pid: None,
        }];
        assert_eq!(
            find_hosted_pane_via_owner_lock_in(&hosted_prefix, "pi", &sess_str, Some(&root)),
            Some("seshctl-corral-pi-fc0a3356".into())
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
