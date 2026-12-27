//! Canonical Corral filesystem paths, tmux socket routing, and cross-process
//! advisory pane lock paths byte-identical to Python Corral.

use std::path::PathBuf;

pub const KEEPALIVE_SOCKET: &str = "corral-keepalive";
pub const LEGACY_KEEPALIVE_SOCKET: &str = "pickup-keepalive";

/// Environment prefixes in lookup order: current name, then the `pickup` and
/// SessionContinue (`SC_`) rename-compat names (legacy `corral.legacy_names.getenv`).
pub const ENV_PREFIXES: [&str; 3] = ["CORRAL_", "PICKUP_", "SC_"];

/// Reads `CORRAL_<suffix>`, falling back to `PICKUP_<suffix>` then `SC_<suffix>`.
/// Blank values are treated as unset.
pub fn corral_env(suffix: &str) -> Option<String> {
    ENV_PREFIXES.iter().find_map(|prefix| {
        std::env::var(format!("{prefix}{suffix}"))
            .ok()
            .filter(|v| !v.trim().is_empty())
    })
}

/// True when any rename-compat spelling of `suffix` is set to a non-blank value.
pub fn corral_env_is_set(suffix: &str) -> bool {
    corral_env(suffix).is_some()
}

/// True when `CORRAL_<suffix>` (or a legacy spelling) is explicitly disabled (`0/false/no/off`).
pub fn corral_env_disabled(suffix: &str) -> bool {
    corral_env(suffix).is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    })
}

/// Effective Unix UID (0 on non-Unix).
pub fn effective_uid() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` is always safe to call.
        unsafe { libc::geteuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// Resolves the tmux-compatible multiplexer executable (`tmux` on Unix;
/// `CORRAL_TMUX_BIN`, sibling `psmux.exe`/`tmux.exe`, or PATH `psmux`/`tmux` on Windows).
pub fn resolve_tmux_bin() -> &'static str {
    static BIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        if let Some(explicit) = corral_env("TMUX_BIN") {
            return explicit;
        }
        #[cfg(windows)]
        {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    for name in ["psmux.exe", "tmux.exe"] {
                        let cand = dir.join(name);
                        if cand.is_file() {
                            return cand.display().to_string();
                        }
                    }
                }
            }
            for name in ["psmux", "tmux"] {
                if let Some(p) = crate::shell_env::which(name) {
                    return p.display().to_string();
                }
            }
            "psmux".to_string()
        }
        #[cfg(not(windows))]
        {
            if let Some(p) = crate::shell_env::which("tmux") {
                return p.display().to_string();
            }
            if std::path::Path::new("/opt/homebrew/bin/tmux").exists() {
                "/opt/homebrew/bin/tmux".to_string()
            } else if std::path::Path::new("/usr/local/bin/tmux").exists() {
                "/usr/local/bin/tmux".to_string()
            } else {
                "tmux".to_string()
            }
        }
    })
}

pub fn config_dir() -> PathBuf {
    if let Some(dir) = corral_env("CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("corral");
        }
    }
    home_dir().join(".config").join("corral")
}

pub fn cache_dir() -> PathBuf {
    if let Some(dir) = corral_env("CACHE_DIR") {
        return PathBuf::from(dir);
    }
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("corral");
        }
    }
    home_dir().join(".cache").join("corral")
}

/// Corral's historical control store root (`$XDG_CONFIG_HOME/corral/control`),
/// overridable via `CORRAL_CONTROL_ROOT`.
pub fn control_root() -> PathBuf {
    if let Some(dir) = corral_env("CONTROL_ROOT") {
        return PathBuf::from(dir);
    }
    config_dir().join("control")
}

/// XDG state root (`CORRAL_STATE_DIR` > `$XDG_STATE_HOME/corral` > `~/.local/state/corral`).
pub fn state_dir() -> PathBuf {
    if let Some(dir) = corral_env("STATE_DIR") {
        return PathBuf::from(dir);
    }
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("corral");
        }
    }
    home_dir().join(".local").join("state").join("corral")
}

/// Dedicated isolated working directory for Coco personal-agent sessions
/// (`CORRAL_COCO_DIR` > `$CORRAL_STATE_DIR/coco` > `~/.local/state/corral/coco`).
pub fn coco_workspace_dir() -> PathBuf {
    if let Some(dir) = corral_env("COCO_DIR") {
        return PathBuf::from(dir);
    }
    state_dir().join("coco")
}

/// Creates Coco's isolated workspace directory, initializes `memory.sqlite3`,
/// and atomically renders `AGENTS.md` (plus `CLAUDE.md -> AGENTS.md` on Unix).
pub fn ensure_coco_workspace() -> PathBuf {
    crate::coco_memory::ensure_coco_workspace()
}

/// Returns true when `cwd` belongs to Coco's isolated workspace directory so
/// workspace session lists (`sessions.list`) can cleanly separate Coco sessions
/// from coding sessions across restarts and provisional->canonical key migrations.
pub fn is_coco_workspace_cwd(cwd: &str) -> bool {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return false;
    }
    let home = home_dir();
    let expanded = if trimmed == "~" {
        home.display().to_string()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        format!("{}/{rest}", home.display())
    } else {
        trimmed.to_string()
    };
    let norm = expanded.trim_end_matches(['/', '\\']);
    if norm.is_empty() {
        return false;
    }
    let coco_root = coco_workspace_dir();
    let coco_str = coco_root.display().to_string();
    let coco_norm = coco_str.trim_end_matches(['/', '\\']);
    if norm == coco_norm
        || norm
            .strip_prefix(coco_norm)
            .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('\\'))
    {
        return true;
    }
    if let Ok(canon_coco) = std::fs::canonicalize(&coco_root) {
        let canon_str = canon_coco.display().to_string();
        let canon_norm = canon_str.trim_end_matches(['/', '\\']);
        if norm == canon_norm
            || norm
                .strip_prefix(canon_norm)
                .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('\\'))
        {
            return true;
        }
    }
    false
}

/// Shared plugin/host state under the config root (`~/.config/corral/state`), where
/// the workflow plugin writes `host-leases.sqlite3` and `hidden-sessions.sqlite3`.
pub fn config_state_dir() -> PathBuf {
    config_dir().join("state")
}

pub fn host_leases_db_path() -> PathBuf {
    config_state_dir().join("host-leases.sqlite3")
}

pub fn hidden_sessions_db_path() -> PathBuf {
    config_state_dir().join("hidden-sessions.sqlite3")
}

/// Durable append-only audit log of reclaimed (retired) hosted panes.
pub fn retired_sessions_log_path() -> PathBuf {
    cache_dir().join("retired-sessions.jsonl")
}

/// Generated keepalive tmux config (`~/.cache/corral/keepalive.tmux.conf`).
pub fn keepalive_tmux_conf_path() -> PathBuf {
    cache_dir().join("keepalive.tmux.conf")
}

/// Recent quick-start projects file (`CORRAL_QUICK_START_PATH` override).
pub fn quick_start_path() -> PathBuf {
    corral_env("QUICK_START_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| cache_dir().join("recent-starts.json"))
}

/// Cache size budget in MiB (`CORRAL_CACHE_MAX_MB`, default 512).
pub fn cache_max_mb() -> u64 {
    corral_env("CACHE_MAX_MB")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(512)
}

pub fn sidebar_snapshot_path() -> PathBuf {
    cache_dir().join("sidebar-snapshot.json")
}

pub fn attention_db_path() -> PathBuf {
    cache_dir().join("session-attention.sqlite3")
}

pub fn search_index_db_path() -> PathBuf {
    cache_dir().join("search-index.sqlite3")
}

pub fn agent_search_db_path() -> PathBuf {
    cache_dir().join("agent-search-v1.sqlite3")
}

pub fn models_cache_dir() -> PathBuf {
    cache_dir().join("models")
}

pub fn media_archive_dir() -> PathBuf {
    cache_dir().join("media-archive")
}

pub fn recall_config_path() -> PathBuf {
    config_dir().join("recall.json")
}

pub fn titles_path() -> PathBuf {
    cache_dir().join("titles.json")
}

pub fn plugins_dir() -> PathBuf {
    config_dir().join("plugins")
}

/// Matches Python `corral.legacy_names.socket_for_session` while honoring `CORRAL_TMUX_SOCKET`.
pub fn socket_for_session_name(tmux_name: &str) -> String {
    if let Some(explicit) = corral_env("TMUX_SOCKET") {
        return explicit;
    }
    if tmux_name.starts_with("corral-")
        || tmux_name.starts_with("corralsh-")
        || tmux_name.starts_with("seshctl-")
    {
        KEEPALIVE_SOCKET.to_string()
    } else if tmux_name.starts_with("pickup-") || tmux_name.starts_with("sc-") {
        LEGACY_KEEPALIVE_SOCKET.to_string()
    } else {
        KEEPALIVE_SOCKET.to_string()
    }
}

/// Returns the first 24 lowercase hex characters of SHA-256 over UTF-8 `text`
/// (byte-identical to Python `skill_bundle._hash`).
pub fn sha256_hex_prefix24(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(24);
    for b in &digest[..12] {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Cross-process advisory input lock path byte-identical to Python
/// `corral.terminal_navigation_state.lock_path(name)`.
pub fn pane_lock_path(tmux_name: &str) -> PathBuf {
    let socket = socket_for_session_name(tmux_name);
    let key = seshctl_core::store::digest(&serde_json::json!(["tmux", "-L", socket, tmux_name]));
    config_dir()
        .join("terminal-navigation")
        .join(format!("{key}.lock"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_lock_path_matches_python_corral_sha256_contract() {
        let pane = "corral-codex-12345678";
        let path = pane_lock_path(pane);
        assert_eq!(
            path.file_name().and_then(|s| s.to_str()),
            Some("b94cd696c0d38e16127a462d847169622da3474641dcf97ca1f38bc3fb288a8f.lock")
        );
    }

    #[test]
    fn corral_env_falls_back_to_legacy_prefixes() {
        let suffix = "PATHS_TEST_FALLBACK_ONLY";
        std::env::remove_var(format!("CORRAL_{suffix}"));
        std::env::remove_var(format!("PICKUP_{suffix}"));
        std::env::set_var(format!("SC_{suffix}"), "/sc");
        assert_eq!(corral_env(suffix).as_deref(), Some("/sc"));
        std::env::set_var(format!("CORRAL_{suffix}"), "  ");
        assert_eq!(corral_env(suffix).as_deref(), Some("/sc"));
        std::env::set_var(format!("CORRAL_{suffix}"), "/corral");
        assert_eq!(corral_env(suffix).as_deref(), Some("/corral"));
        std::env::set_var(format!("SC_{suffix}"), "0");
        std::env::remove_var(format!("CORRAL_{suffix}"));
        assert!(corral_env_disabled(suffix));
        std::env::remove_var(format!("SC_{suffix}"));
        assert!(!corral_env_is_set(suffix));
    }

    #[test]
    fn legacy_session_names_route_to_legacy_socket() {
        assert_eq!(
            socket_for_session_name("corral-claude-aabbccdd"),
            KEEPALIVE_SOCKET
        );
        assert_eq!(
            socket_for_session_name("seshctl-corral-pi-fc0a3356"),
            KEEPALIVE_SOCKET
        );
        assert_eq!(
            socket_for_session_name("pickup-codex-aabbccdd"),
            LEGACY_KEEPALIVE_SOCKET
        );
        assert_eq!(
            socket_for_session_name("sc-pi-aabbccdd"),
            LEGACY_KEEPALIVE_SOCKET
        );
    }

    #[test]
    fn config_dir_prefers_corral_config_dir_over_xdg() {
        let prev_corral = std::env::var_os("CORRAL_CONFIG_DIR");
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");

        std::env::set_var("XDG_CONFIG_HOME", "/tmp/fake-xdg-config");
        std::env::set_var("CORRAL_CONFIG_DIR", "/tmp/fake-corral-config");
        assert_eq!(config_dir(), PathBuf::from("/tmp/fake-corral-config"));

        std::env::set_var("CORRAL_CONFIG_DIR", "  ");
        assert_eq!(config_dir(), PathBuf::from("/tmp/fake-xdg-config/corral"));

        match prev_corral {
            Some(v) => std::env::set_var("CORRAL_CONFIG_DIR", v),
            None => std::env::remove_var("CORRAL_CONFIG_DIR"),
        }
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
    }
}
