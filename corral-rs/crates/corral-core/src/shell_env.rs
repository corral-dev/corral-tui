//! Resolve and merge the user's login-shell `PATH` for GUI, launchd and daemon
//! host processes (port of legacy `corral.shell_env`).
//!
//! launchd and app-launched processes start with a minimal `PATH`
//! (`/usr/bin:/bin:/usr/sbin:/sbin`), so agent CLIs installed via nvm, volta,
//! bun, Homebrew or `~/.local/bin` are invisible. [`resolved_path`] probes the
//! login shell once per process (sentinel-wrapped, noise tolerant), merges it
//! with the current `PATH` and well-known tool-manager bins, and caches the result.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::paths::home_dir;

const SENTINEL_BEGIN: &str = "__CORRAL_PATH_BEGIN__";
const SENTINEL_END: &str = "__CORRAL_PATH_END__";
const SYSTEM_DIRS: [&str; 4] = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"];
pub const SKIP_PROBE_ENV: &str = "CORRAL_SKIP_SHELL_PATH_PROBE";

fn normalize_dir(entry: &str) -> String {
    let s = entry.trim();
    if s.len() > 1 {
        s.trim_end_matches('/').to_string()
    } else {
        s.to_string()
    }
}

/// True when `path_value` contains only system or basic static install bins.
pub fn is_minimal_path(path_value: &str, home: &Path) -> bool {
    let mut minimal: HashSet<String> = SYSTEM_DIRS.iter().map(|s| normalize_dir(s)).collect();
    for extra in [
        "/opt/homebrew/bin",
        "/opt/homebrew/sbin",
        "/usr/local/bin",
        "/usr/local/sbin",
    ] {
        minimal.insert(extra.to_string());
    }
    minimal.insert(normalize_dir(&home.join(".local/bin").to_string_lossy()));
    let parts: Vec<String> = path_value
        .split(':')
        .filter(|p| !p.trim().is_empty())
        .map(normalize_dir)
        .collect();
    parts.is_empty() || parts.iter().all(|p| minimal.contains(p))
}

/// Extracts the last sentinel-wrapped PATH, ignoring shell startup noise.
pub fn parse_sentinel_path(output: &str) -> Option<String> {
    let start = output.rfind(SENTINEL_BEGIN)? + SENTINEL_BEGIN.len();
    let end = output[start..].find(SENTINEL_END)? + start;
    let extracted = output[start..end].trim();
    (!extracted.is_empty()).then(|| extracted.to_string())
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// The account's executable login shell (passwd entry, then `$SHELL`, then platform default).
pub fn user_login_shell() -> String {
    #[cfg(unix)]
    {
        // SAFETY: getpwuid returns a pointer to static storage or null; we copy immediately.
        let pw_shell = unsafe {
            let pw = libc::getpwuid(libc::getuid());
            if pw.is_null() || (*pw).pw_shell.is_null() {
                String::new()
            } else {
                std::ffi::CStr::from_ptr((*pw).pw_shell)
                    .to_string_lossy()
                    .into_owned()
            }
        };
        if !pw_shell.is_empty() && is_executable(Path::new(&pw_shell)) {
            return pw_shell;
        }
    }
    if let Ok(env_shell) = std::env::var("SHELL") {
        if !env_shell.is_empty() && is_executable(Path::new(&env_shell)) {
            return env_shell;
        }
    }
    if cfg!(target_os = "macos") {
        "/bin/zsh".to_string()
    } else {
        "/bin/sh".to_string()
    }
}

/// Shell snippet printing `PATH` wrapped in sentinels (fish joins its list form).
pub fn probe_command(shell_path: &str) -> String {
    let base = Path::new(shell_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if base == "fish" {
        format!("printf '{SENTINEL_BEGIN}%s{SENTINEL_END}' (string join : $PATH)")
    } else {
        format!("printf \"{SENTINEL_BEGIN}%s{SENTINEL_END}\" \"$PATH\"")
    }
}

pub(crate) fn run_with_timeout(mut cmd: Command, timeout: Duration) -> Option<String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut out = String::new();
                use std::io::Read;
                child.stdout.take()?.read_to_string(&mut out).ok()?;
                return Some(out);
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return None,
        }
    }
}

fn skip_probe() -> bool {
    std::env::var(SKIP_PROBE_ENV)
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// Queries the login shell for its configured PATH (`-l -i -c`, then `-l -c`). Empty on failure.
pub fn probe_login_shell_path(shell: Option<&str>) -> String {
    if skip_probe() {
        return String::new();
    }
    let shell_path = shell.map(str::to_string).unwrap_or_else(user_login_shell);
    let snippet = probe_command(&shell_path);
    for (flags, timeout) in [
        (&["-l", "-i", "-c"][..], Duration::from_secs(3)),
        (&["-l", "-c"][..], Duration::from_secs(2)),
    ] {
        let mut cmd = Command::new(&shell_path);
        cmd.args(flags).arg(&snippet).env_clear();
        cmd.env("HOME", home_dir())
            .env("PATH", SYSTEM_DIRS.join(":"))
            .env("TERM", "dumb")
            .env("NO_COLOR", "1")
            .env("CORRAL_PATH_PROBE", "1");
        for key in ["USER", "LOGNAME", "LANG"] {
            if let Ok(v) = std::env::var(key) {
                if !v.is_empty() {
                    cmd.env(key, v);
                }
            }
        }
        if let Some(parsed) = run_with_timeout(cmd, timeout).and_then(|o| parse_sentinel_path(&o)) {
            return parsed;
        }
    }
    String::new()
}

fn semver_key(text: &str) -> Vec<u64> {
    text.split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse().ok())
        .collect()
}

fn matching_subdirs(base: &Path, prefix: &str, suffix: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(base) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(prefix))
        })
        .collect();
    dirs.sort_by(|a, b| {
        let an = a.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let bn = b.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        (semver_key(bn), bn).cmp(&(semver_key(an), an))
    });
    dirs.into_iter()
        .map(|d| if suffix.is_empty() { d } else { d.join(suffix) })
        .filter(|d| d.is_dir())
        .map(|d| d.to_string_lossy().into_owned())
        .collect()
}

/// Existing tool-manager bin directories followed by standard system bins.
pub fn discover_common_bin_dirs(home: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let add_if_dir = |p: PathBuf, found: &mut Vec<String>| {
        if p.is_dir() {
            found.push(p.to_string_lossy().into_owned());
        }
    };
    add_if_dir(home.join(".local/share/nodejs/current/bin"), &mut found);
    found.extend(matching_subdirs(
        &home.join(".local/share/nodejs"),
        "current",
        "bin",
    ));
    found.extend(matching_subdirs(
        &home.join(".nvm/versions/node"),
        "",
        "bin",
    ));
    for rel in [
        ".volta/bin",
        ".fnm/aliases/default/bin",
        "Library/Application Support/fnm/aliases/default/bin",
        ".local/share/fnm/aliases/default/bin",
        ".local/share/mise/shims",
        ".asdf/shims",
        ".nodenv/shims",
        ".npm-global/bin",
        "Library/pnpm",
        ".local/share/pnpm",
        ".bun/bin",
        ".claude/local/bin",
        ".claude/local",
        ".opencode/bin",
        ".antigravity/antigravity/bin",
        ".cargo/bin",
    ] {
        add_if_dir(home.join(rel), &mut found);
    }
    found.push(home.join(".local/bin").to_string_lossy().into_owned());
    for d in [
        "/opt/homebrew/bin",
        "/opt/homebrew/sbin",
        "/usr/local/bin",
        "/usr/local/sbin",
    ] {
        found.push(d.to_string());
    }
    found.extend(SYSTEM_DIRS.iter().map(|s| s.to_string()));
    found
}

/// Merges PATH sources keeping first-seen order without duplicates.
pub fn merge_path_entries(sources: &[&str]) -> String {
    let mut seen = HashSet::new();
    let mut parts = Vec::new();
    for source in sources {
        for raw in source.split(':') {
            let item = raw.trim();
            if !item.is_empty() && seen.insert(item.to_string()) {
                parts.push(item.to_string());
            }
        }
    }
    parts.join(":")
}

/// Pure resolution: a minimal current PATH yields shell-first ordering; otherwise current-first.
pub fn resolve_user_path_with(current: &str, shell_path: &str, home: &Path) -> String {
    let common = discover_common_bin_dirs(home).join(":");
    if is_minimal_path(current, home) {
        merge_path_entries(&[shell_path, current, &common])
    } else {
        merge_path_entries(&[current, shell_path, &common])
    }
}

/// Enriched PATH merging login shell, current and common tool dirs (cached per process).
pub fn resolved_path() -> &'static str {
    static CACHE: OnceLock<String> = OnceLock::new();
    CACHE.get_or_init(|| {
        #[cfg(windows)]
        {
            let mut entries: Vec<PathBuf> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            let mut push_dir = |p: PathBuf| {
                let s = p.to_string_lossy().into_owned();
                let key = s.trim_end_matches(['\\', '/']).to_ascii_lowercase();
                if !key.is_empty() && seen.insert(key) {
                    entries.push(p);
                }
            };
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    push_dir(dir.to_path_buf());
                }
            }
            if let Some(cur) = std::env::var_os("PATH") {
                for p in std::env::split_paths(&cur) {
                    push_dir(p);
                }
            }
            let home = home_dir();
            for rel in [".cargo\\bin", ".local\\bin", ".bun\\bin", ".volta\\bin"] {
                let d = home.join(rel);
                if d.is_dir() {
                    push_dir(d);
                }
            }
            if let Ok(appdata) = std::env::var("APPDATA") {
                let npm = PathBuf::from(appdata).join("npm");
                if npm.is_dir() {
                    push_dir(npm);
                }
            }
            if let Ok(local) = std::env::var("LOCALAPPDATA") {
                let corral_bin = PathBuf::from(&local).join("Corral").join("bin");
                if corral_bin.is_dir() {
                    push_dir(corral_bin);
                }
            }
            std::env::join_paths(&entries)
                .map(|os| os.to_string_lossy().into_owned())
                .unwrap_or_else(|_| std::env::var("PATH").unwrap_or_default())
        }
        #[cfg(not(windows))]
        {
            let current = std::env::var("PATH").unwrap_or_default();
            let home = home_dir();
            // Only pay for a login-shell probe when the inherited PATH is minimal (launchd/GUI).
            let shell = if is_minimal_path(&current, &home) {
                probe_login_shell_path(None)
            } else {
                String::new()
            };
            resolve_user_path_with(&current, &shell, &home)
        }
    })
}

/// Finds an executable on [`resolved_path`] (absolute paths are checked directly).
pub fn which(bin: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if bin.contains('/') || bin.contains('\\') {
            let p = PathBuf::from(bin);
            return is_executable(&p).then_some(p);
        }
        let exts: Vec<String> = std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM;.PS1".to_string())
            .split(';')
            .map(|e| e.trim().to_ascii_lowercase())
            .filter(|e| !e.is_empty())
            .collect();
        let has_ext = Path::new(bin).extension().is_some();
        for dir in std::env::split_paths(resolved_path()) {
            if has_ext {
                let cand = dir.join(bin);
                if is_executable(&cand) {
                    return Some(cand);
                }
            } else {
                for ext in &exts {
                    let cand = dir.join(format!("{bin}{ext}"));
                    if is_executable(&cand) {
                        return Some(cand);
                    }
                }
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        if bin.contains('/') {
            let p = PathBuf::from(bin);
            return is_executable(&p).then_some(p);
        }
        resolved_path()
            .split(':')
            .filter(|d| !d.is_empty())
            .map(|d| Path::new(d).join(bin))
            .find(|p| is_executable(p))
    }
}

/// Applies [`resolved_path`] to a child command's environment.
pub fn apply_to_command(cmd: &mut Command) -> &mut Command {
    cmd.env("PATH", resolved_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentinel_parsing_ignores_noise_and_takes_last() {
        let out = format!(
            "motd\n{SENTINEL_BEGIN}/a{SENTINEL_END}\nnoise {SENTINEL_BEGIN} /x:/y {SENTINEL_END}"
        );
        assert_eq!(parse_sentinel_path(&out).as_deref(), Some("/x:/y"));
        assert_eq!(parse_sentinel_path("nothing"), None);
        assert_eq!(
            parse_sentinel_path(&format!("{SENTINEL_BEGIN}{SENTINEL_END}")),
            None
        );
    }

    #[test]
    fn minimal_path_detection() {
        let home = Path::new("/Users/u");
        assert!(is_minimal_path("/usr/bin:/bin:/usr/sbin:/sbin", home));
        assert!(is_minimal_path("/usr/bin/:/Users/u/.local/bin", home));
        assert!(is_minimal_path("", home));
        assert!(!is_minimal_path(
            "/usr/bin:/Users/u/.nvm/versions/node/v22/bin",
            home
        ));
    }

    #[test]
    fn merge_dedups_in_order() {
        assert_eq!(merge_path_entries(&["/a:/b", " /b:/c", ""]), "/a:/b:/c");
    }

    #[test]
    fn resolve_orders_shell_first_only_for_minimal_paths() {
        let home = std::env::temp_dir().join("corral-shell-env-test-home");
        let minimal = resolve_user_path_with("/usr/bin:/bin", "/shell/bin", &home);
        assert!(minimal.starts_with("/shell/bin:/usr/bin:/bin"));
        let rich = resolve_user_path_with("/custom/bin:/usr/bin", "/shell/bin", &home);
        assert!(rich.starts_with("/custom/bin:/usr/bin:/shell/bin"));
        assert!(rich.contains("/opt/homebrew/bin"));
    }

    #[test]
    fn fish_probe_uses_string_join() {
        assert!(probe_command("/opt/homebrew/bin/fish").contains("string join"));
        assert!(probe_command("/bin/zsh").contains("\"$PATH\""));
    }
}
