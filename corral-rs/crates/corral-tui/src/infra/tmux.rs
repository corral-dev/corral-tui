//! TUI-specific tmux helpers layered on top of the shared `corral-tmux` control-channel
//! pool (`corral_tmux`) and `corral-core` advisory pane locking.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub use corral_tmux::{
    capture_pane, close_all_channels, close_channel, get_or_open_channel, list_hosted_sessions,
    register_stream_sink, tmux_cmd, tmux_quote, LiveHostEntry, PaneState, TmuxStreamEvent,
};

/// Opens a local file or URL using `open` on macOS, `cmd /c start` on Windows, and `xdg-open` on Linux/Unix.
#[allow(dead_code)]
pub fn open_path(path: &Path) -> bool {
    #[cfg(windows)]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
    }
    #[cfg(not(windows))]
    {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        std::process::Command::new(opener)
            .arg(path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
    }
}

fn strip_path_location_and_punct(token: &str) -> &str {
    let mut s = token.trim();
    const TRAILING_PUNCT: &[char] = &['.', ',', ';', '!', '?', ')', ']', '}', '\'', '"'];
    while s.len() > 1 && s.ends_with(TRAILING_PUNCT) {
        if let Some(ch) = s.chars().next_back() {
            s = &s[..s.len() - ch.len_utf8()];
        } else {
            break;
        }
    }
    // Strip trailing `#L123` or `#L123-L456`
    if let Some(hash_idx) = s.rfind("#L") {
        let suffix = &s[hash_idx + 2..];
        let valid_loc = !suffix.is_empty()
            && suffix.split('-').enumerate().all(|(idx, part)| {
                let digits = if idx > 0 {
                    part.strip_prefix('L').unwrap_or(part)
                } else {
                    part
                };
                !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
            });
        if valid_loc {
            s = &s[..hash_idx];
        }
    }
    // Strip up to two trailing `:123` line/col suffixes
    for _ in 0..2 {
        if let Some(colon) = s.rfind(':') {
            let digits = &s[colon + 1..];
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) && colon > 0 {
                s = &s[..colon];
                continue;
            }
        }
        break;
    }
    s
}

fn lexically_normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_)) | None
                ) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Pure path resolver against an optional `cwd`: handles `~/`, absolute paths,
/// relative/bare filenames, `:line[:col]` and `#Lline[-Lline]` suffixes, and
/// existing parent directories for deleted slash-containing paths.
pub fn resolve_token_against_cwd(token: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let cleaned = strip_path_location_and_punct(token);
    if cleaned.is_empty() {
        return None;
    }
    let expanded = if cleaned == "~" {
        corral_core::paths::home_dir()
    } else if let Some(rest) = cleaned
        .strip_prefix("~/")
        .or_else(|| cleaned.strip_prefix("~\\"))
    {
        corral_core::paths::home_dir().join(rest)
    } else {
        let p = Path::new(cleaned);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            let base = cwd?;
            base.join(p)
        }
    };
    let normalized = lexically_normalize_path(&expanded);
    if normalized.exists() {
        return Some(normalized);
    }
    if !cleaned.contains('/') && !cleaned.contains('\\') {
        return None;
    }
    let parent = normalized.parent()?;
    if parent.as_os_str().is_empty() || parent == Path::new("/") {
        return None;
    }
    parent.is_dir().then(|| parent.to_path_buf())
}

/// Queries live `#{pane_current_path}` for a hosted tmux pane.
pub fn query_pane_current_path(tmux_name: &str) -> Option<PathBuf> {
    let fmt = "#{pane_current_path}";
    let raw = if let Some(ch) = get_or_open_channel(tmux_name) {
        ch.request(
            &format!("display-message -t {} -p \"{fmt}\"", tmux_quote(tmux_name)),
            Duration::from_millis(300),
        )
        .ok()
    } else {
        None
    }
    .or_else(|| {
        let out = tmux_cmd()
            .args(["display-message", "-t", tmux_name, "-p", fmt])
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    })?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

/// Resolves a file/directory token (including bare filenames and `:line` / `#Lline`
/// mentions) against the live tmux pane's `#{pane_current_path}`.
pub fn resolve_pane_path(tmux_name: &str, token: &str) -> Option<PathBuf> {
    let cleaned = strip_path_location_and_punct(token);
    if cleaned.starts_with('/') || cleaned == "~" || cleaned.starts_with("~/") {
        if let Some(hit) = resolve_token_against_cwd(token, None) {
            return Some(hit);
        }
    }
    let cwd = query_pane_current_path(tmux_name);
    resolve_token_against_cwd(token, cwd.as_deref())
}

/// Parses `tmux -V` output (e.g. `"tmux 3.5a"`, `"tmux next-3.7"`, `"tmux 3.8"`) into `(major, minor)`.
pub fn parse_tmux_version(output: &str) -> Option<(u32, u32)> {
    for tok in output.split_whitespace() {
        let trimmed = tok.trim_start_matches("next-");
        let mut digits_and_dots = String::new();
        for ch in trimmed.chars() {
            if ch.is_ascii_digit() || ch == '.' {
                digits_and_dots.push(ch);
            } else {
                break;
            }
        }
        if let Some((maj_s, min_s)) = digits_and_dots.split_once('.') {
            if let (Ok(maj), Ok(min)) = (maj_s.parse::<u32>(), min_s.parse::<u32>()) {
                return Some((maj, min));
            }
        }
    }
    None
}

/// Returns whether the installed `tmux` supports `refresh-client -r` (>= 3.5).
pub fn supports_theme_report() -> bool {
    static VER: OnceLock<Option<(u32, u32)>> = OnceLock::new();
    let ver = *VER.get_or_init(|| {
        let out = std::process::Command::new(corral_tmux::tmux_bin())
            .arg("-V")
            .output()
            .ok()?;
        let s = String::from_utf8_lossy(&out.stdout);
        parse_tmux_version(&s)
    });
    ver.is_some_and(|v| v >= (3, 5))
}

/// Formats a foreground (`10`) or background (`11`) color value into a clean OSC report sequence.
/// Accepts raw OSC (`\x1b]11;rgb:...\x07`), `rgb:rrrr/gggg/bbbb`, or `#rrggbb`.
pub fn format_osc_color_report(osc_code: u8, spec: &str) -> Option<String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Reject control bytes other than ESC and BEL, plus newlines/backticks, before quoting into tmux -C.
    if trimmed.chars().any(|c| {
        c == '\n' || c == '\r' || c == '`' || (c.is_control() && c != '\x1b' && c != '\x07')
    }) {
        return None;
    }
    if trimmed.starts_with("\x1b]") {
        return Some(trimmed.to_string());
    }
    if trimmed.starts_with("rgb:") {
        return Some(format!("\x1b]{osc_code};{trimmed}\x07"));
    }
    if let Some(hex) = trimmed.strip_prefix('#') {
        if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let r = &hex[0..2];
            let g = &hex[2..4];
            let b = &hex[4..6];
            return Some(format!("\x1b]{osc_code};rgb:{r}{r}/{g}{g}/{b}{b}\x07"));
        }
    }
    None
}

fn query_pane_id(tmux_name: &str) -> Option<String> {
    let fmt = "#{pane_id}";
    let raw = if let Some(ch) = get_or_open_channel(tmux_name) {
        ch.request(
            &format!("display-message -t {} -p \"{fmt}\"", tmux_quote(tmux_name)),
            Duration::from_millis(250),
        )
        .ok()
    } else {
        None
    }
    .or_else(|| {
        let out = tmux_cmd()
            .args(["display-message", "-t", tmux_name, "-p", fmt])
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    })?;
    let id = raw.trim().to_string();
    (!id.is_empty()).then_some(id)
}

/// Injects outer terminal foreground (`OSC 10`) and background (`OSC 11`) colors into a
/// hosted tmux pane via `refresh-client -r <pane_id>:<osc>` over the pooled control channel.
/// Sends background first (used for dark/light detection) and degrades silently on tmux < 3.5.
pub fn inject_pane_colors(tmux_name: &str, fg: &str, bg: &str) -> bool {
    if tmux_name.is_empty() || tmux_name == "__demo_live__" || !supports_theme_report() {
        return false;
    }
    let bg_seq = format_osc_color_report(11, bg);
    let fg_seq = format_osc_color_report(10, fg);
    if bg_seq.is_none() && fg_seq.is_none() {
        return false;
    }
    let Some(ch) = get_or_open_channel(tmux_name) else {
        return false;
    };
    let Some(pane_id) = query_pane_id(tmux_name) else {
        return false;
    };
    let mut ok = false;
    for seq in [bg_seq, fg_seq].into_iter().flatten() {
        let payload = format!("{pane_id}:{seq}");
        if ch.command(&format!("refresh-client -r {}", tmux_quote(&payload))) {
            ok = true;
        }
    }
    ok
}

#[cfg(test)]
pub use corral_tmux::{
    parse_control_line, parse_hosted_session_name, parse_pane_state_line, ControlLine,
    KEEPALIVE_SOCKET,
};

/// Cross-process advisory input lock path delegated to `corral-core`.
#[cfg(all(test, feature = "embedded-seshctl"))]
pub fn pane_lock_path(tmux_name: &str) -> PathBuf {
    corral_core::paths::pane_lock_path(tmux_name)
}

#[cfg(feature = "embedded-seshctl")]
fn acquire_pane_input_lock(tmux_name: &str) -> Option<seshctl_core::terminal::PaneInputLockGuard> {
    if tmux_name.is_empty() || tmux_name == "__demo_live__" {
        return None;
    }
    bound_asc_backend(tmux_name)
        .acquire_pane_lock(tmux_name)
        .ok()
}

#[cfg(not(feature = "embedded-seshctl"))]
fn acquire_pane_input_lock(_tmux_name: &str) -> Option<()> {
    None
}

/// Host-bound `seshctl_core::terminal::TmuxBackend` delegated to `corral-core`.
#[cfg(feature = "embedded-seshctl")]
pub fn bound_asc_backend(tmux_name: &str) -> seshctl_core::terminal::TmuxBackend {
    corral_core::control::bound_asc_backend(tmux_name)
}

pub fn detect_installed_runtimes() -> HashMap<String, bool> {
    corral_core::control::detect_installed_runtimes()
}

fn command_exists(name: &str) -> bool {
    corral_core::shell_env::which(name).is_some()
}

pub fn resize_pane(tmux_name: &str, width: u16, height: u16) {
    let (win_w, win_h) =
        crate::infra::data::claim_host_view_and_desired(tmux_name, width, height, true)
            .unwrap_or((width, height));
    let _ = corral_tmux::resize_pane_window(tmux_name, win_w, win_h);
}

fn query_pane_dimensions(tmux_name: &str) -> Option<(u16, u16)> {
    let fmt = "#{pane_width}\t#{pane_height}";
    let raw = if let Some(ch) = get_or_open_channel(tmux_name) {
        ch.request(
            &format!("display-message -t {} -p \"{fmt}\"", tmux_quote(tmux_name)),
            Duration::from_millis(250),
        )
        .ok()
    } else {
        None
    };
    let text = raw?;
    let (w, h) = text.trim().split_once('\t')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// Claims active focus for this TUI pane in `host-viewers.sqlite3` and resizes +
/// recaptures ONLY if the live tmux pane's current dimensions differ from the
/// arbitrated winning size (zero flicker when already matched).
pub fn ensure_host_view_active(
    tmux_name: &str,
    width: u16,
    height: u16,
    history_offset: usize,
) -> Option<(String, PaneState)> {
    let (win_w, win_h) =
        crate::infra::data::claim_host_view_and_desired(tmux_name, width, height, true)
            .unwrap_or((width, height));
    if query_pane_dimensions(tmux_name) == Some((win_w, win_h)) {
        return None;
    }
    if corral_tmux::resize_pane_window(tmux_name, win_w, win_h) {
        thread::sleep(Duration::from_millis(25));
        return capture_pane(tmux_name, history_offset, height);
    }
    None
}

/// Resizes the hosted tmux window & control client viewport, waits briefly for the
/// inner Agent TUI to process `SIGWINCH`, and returns a clean, size-aligned snapshot.
pub fn sync_pane_size_and_capture(
    tmux_name: &str,
    width: u16,
    height: u16,
    history_offset: usize,
) -> Option<(String, PaneState)> {
    resize_pane(tmux_name, width, height);
    thread::sleep(Duration::from_millis(25));
    capture_pane(tmux_name, history_offset, height)
}

/// Reconciles a drifted hosted pane back to the live-viewer arbitrated size without
/// claiming `used_at` (a background heal must never steal the latest-used viewer's grid),
/// then recaptures only when a resize was issued.
pub fn heal_pane_size_and_capture(
    tmux_name: &str,
    width: u16,
    height: u16,
    history_offset: usize,
    actual: (u16, u16),
) -> Option<(String, PaneState)> {
    let (win_w, win_h) =
        crate::infra::data::claim_host_view_and_desired(tmux_name, width, height, false)
            .unwrap_or((width, height));
    if actual == (win_w, win_h) {
        return None;
    }
    if !corral_tmux::resize_pane_window(tmux_name, win_w, win_h) {
        return None;
    }
    thread::sleep(Duration::from_millis(25));
    capture_pane(tmux_name, history_offset, win_h)
}

pub use corral_tmux::prompt_nav::{
    at_conversation_top, codex_backtrack_ready, codex_in_find_mode, extract_prompt_rows,
    find_prompt_candidates, jump_to_prompt, normalize_whitespace_query,
    opencode_ready_for_timeline, reconcile_wrapped_lines, return_to_latest_cancellable,
    screen_matches_prompt, select_prompt_line_with_occurrence, PromptJumpRequest, PromptJumpResult,
    PromptTextMatch, TerminalTextLine,
};

/// Backward-compatible wrapper around `jump_to_prompt` returning `Option<(usize, String, PaneState)>`.
pub fn jump_to_prompt_in_scrollback(
    tmux_name: &str,
    runtime: &str,
    prompt_text: &str,
    pane_height: u16,
) -> Option<(usize, String, PaneState)> {
    let cancel = AtomicBool::new(false);
    let req = PromptJumpRequest {
        tmux_name,
        runtime,
        prompt_text,
        pane_height,
        occurrence: 0,
        total: 1,
        prompt_ordinal: None,
        prompt_count: None,
        prompt_texts: None,
        allow_escape: true,
    };
    match jump_to_prompt(&req, &cancel) {
        PromptJumpResult::Found {
            history_offset,
            raw_ansi,
            state,
        } => Some((history_offset, raw_ansi, state)),
        PromptJumpResult::NotInTerminal | PromptJumpResult::Failed(_) => None,
    }
}

/// Returns a live hosted session's viewport to the latest output (handling both
/// tmux scrollback and fullscreen alternate-screen Agent TUIs like Antigravity/Claude/Codex).
pub fn return_to_latest(
    tmux_name: &str,
    runtime: &str,
    pane_height: u16,
) -> Option<(String, PaneState)> {
    return_to_latest_cancellable(tmux_name, runtime, pane_height, &AtomicBool::new(false))
}

pub fn send_literal(tmux_name: &str, text: &str) {
    use std::fmt::Write as _;
    if text.is_empty() {
        return;
    }
    let _lock = acquire_pane_input_lock(tmux_name);
    if let Some(ch) = get_or_open_channel(tmux_name) {
        let target = tmux_quote(tmux_name);
        let mut ok = true;
        for chunk in text.as_bytes().chunks(256) {
            let mut cmd = String::with_capacity(20 + target.len() + chunk.len() * 3);
            let _ = write!(cmd, "send-keys -t {target} -H");
            for b in chunk {
                let _ = write!(cmd, " {b:02x}");
            }
            if !ch.command(&cmd) {
                ok = false;
                break;
            }
        }
        if ok {
            return;
        }
    }
    let _ = tmux_cmd()
        .args(["send-keys", "-t", tmux_name, "-l", "--", text])
        .output();
}

pub fn send_key_name(tmux_name: &str, key_name: &str) {
    let _lock = acquire_pane_input_lock(tmux_name);
    if let Some(ch) = get_or_open_channel(tmux_name) {
        if ch.command(&format!(
            "send-keys -t {} {key_name}",
            tmux_quote(tmux_name)
        )) {
            return;
        }
    }
    let _ = tmux_cmd()
        .args(["send-keys", "-t", tmux_name, key_name])
        .output();
}

pub fn send_paste(tmux_name: &str, text: &str) {
    if text.is_empty() {
        return;
    }
    let _lock = acquire_pane_input_lock(tmux_name);
    let buf_name = format!("corral-rs-paste-{}", std::process::id());
    if let Ok(mut child) = tmux_cmd()
        .args(["load-buffer", "-b", &buf_name, "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        if let Ok(status) = child.wait() {
            if status.success() {
                let _ = tmux_cmd()
                    .args(["paste-buffer", "-t", tmux_name, "-b", &buf_name, "-p", "-d"])
                    .output();
            }
        }
    }
}

const X10_MAX_COORD: u16 = 127 - 32;

/// Encodes a mouse event into SGR (1006) or classic X10 (`\x1b[M...`) escape sequence.
/// `col` and `row` are 0-based pane coordinates. Returns `None` if X10 overflows 95 or `kind` is unsupported.
pub fn encode_mouse_sequence(
    button: MouseButton,
    kind: MouseEventKind,
    mods: KeyModifiers,
    col: u16,
    row: u16,
    sgr: bool,
) -> Option<String> {
    let x = col.saturating_add(1);
    let y = row.saturating_add(1);
    let mod_bits: u8 = (if mods.contains(KeyModifiers::SHIFT) {
        4
    } else {
        0
    }) | (if mods.contains(KeyModifiers::ALT) {
        8
    } else {
        0
    }) | (if mods.contains(KeyModifiers::CONTROL) {
        16
    } else {
        0
    });
    let btn_bits: u8 = match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    };
    let base_code = btn_bits | mod_bits;

    match kind {
        MouseEventKind::Down(_) => {
            if sgr {
                Some(format!("\x1b[<{base_code};{x};{y}M"))
            } else if (1..=X10_MAX_COORD).contains(&x) && (1..=X10_MAX_COORD).contains(&y) {
                Some(format!(
                    "\x1b[M{}{}{}",
                    char::from(32 + base_code),
                    char::from(32 + x as u8),
                    char::from(32 + y as u8)
                ))
            } else {
                None
            }
        }
        MouseEventKind::Up(_) => {
            if sgr {
                Some(format!("\x1b[<{base_code};{x};{y}m"))
            } else if (1..=X10_MAX_COORD).contains(&x) && (1..=X10_MAX_COORD).contains(&y) {
                let release = (base_code & !0b11) | 3;
                Some(format!(
                    "\x1b[M{}{}{}",
                    char::from(32 + release),
                    char::from(32 + x as u8),
                    char::from(32 + y as u8)
                ))
            } else {
                None
            }
        }
        MouseEventKind::Drag(_) => {
            let drag_code = base_code | 32;
            if sgr {
                Some(format!("\x1b[<{drag_code};{x};{y}M"))
            } else if (1..=X10_MAX_COORD).contains(&x) && (1..=X10_MAX_COORD).contains(&y) {
                Some(format!(
                    "\x1b[M{}{}{}",
                    char::from(32 + drag_code),
                    char::from(32 + x as u8),
                    char::from(32 + y as u8)
                ))
            } else {
                None
            }
        }
        MouseEventKind::ScrollUp => {
            let code = 64 | mod_bits;
            if sgr {
                Some(format!("\x1b[<{code};{x};{y}M"))
            } else if (1..=X10_MAX_COORD).contains(&x) && (1..=X10_MAX_COORD).contains(&y) {
                Some(format!(
                    "\x1b[M{}{}{}",
                    char::from(32 + code),
                    char::from(32 + x as u8),
                    char::from(32 + y as u8)
                ))
            } else {
                None
            }
        }
        MouseEventKind::ScrollDown => {
            let code = 65 | mod_bits;
            if sgr {
                Some(format!("\x1b[<{code};{x};{y}M"))
            } else if (1..=X10_MAX_COORD).contains(&x) && (1..=X10_MAX_COORD).contains(&y) {
                Some(format!(
                    "\x1b[M{}{}{}",
                    char::from(32 + code),
                    char::from(32 + x as u8),
                    char::from(32 + y as u8)
                ))
            } else {
                None
            }
        }
        _ => None,
    }
}

type MouseFlagsCache = Mutex<HashMap<String, (bool, bool, Instant)>>;

fn parse_mouse_flags_line(text: &str, windows_alt_fallback: bool) -> (bool, bool) {
    let mut parts = text.trim().split('\t');
    let sgr = parts.next() == Some("1");
    let any = parts.next() == Some("1");
    let alt = parts.next() == Some("1");
    if windows_alt_fallback && alt {
        // psmux 3.4.0 reports 0 for mouse_sgr_flag & mouse_any_flag even in alternate-screen TUIs.
        (true, true)
    } else {
        (sgr, any)
    }
}

/// Queries `(mouse_sgr_flag, mouse_any_flag)` with a 400ms TTL cache so drag streams avoid
/// repeated tmux roundtrips. Defaults to `(true, true)` when the pane cannot be queried.
fn query_pane_mouse_flags(tmux_name: &str) -> (bool, bool) {
    static CACHE: OnceLock<MouseFlagsCache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let map = cache.lock().unwrap();
        if let Some(&(sgr, any, ts)) = map.get(tmux_name) {
            if ts.elapsed() < Duration::from_millis(400) {
                return (sgr, any);
            }
        }
    }

    let fmt = "#{mouse_sgr_flag}\t#{mouse_any_flag}\t#{alternate_on}";
    let raw = if let Some(ch) = get_or_open_channel(tmux_name) {
        ch.request(
            &format!("display-message -t {} -p \"{fmt}\"", tmux_quote(tmux_name)),
            Duration::from_millis(200),
        )
        .ok()
    } else {
        None
    }
    .or_else(|| {
        let out = tmux_cmd()
            .args(["display-message", "-t", tmux_name, "-p", fmt])
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    });

    let flags = if let Some(text) = raw {
        parse_mouse_flags_line(&text, cfg!(windows))
    } else {
        (true, true)
    };

    let mut map = cache.lock().unwrap();
    map.insert(tmux_name.to_string(), (flags.0, flags.1, Instant::now()));
    flags
}

pub fn send_mouse_wheel(tmux_name: &str, up: bool, col: u16, row: u16) {
    let (sgr, _) = query_pane_mouse_flags(tmux_name);
    let kind = if up {
        MouseEventKind::ScrollUp
    } else {
        MouseEventKind::ScrollDown
    };
    if let Some(seq) =
        encode_mouse_sequence(MouseButton::Left, kind, KeyModifiers::NONE, col, row, sgr)
    {
        enqueue_mouse_seq(tmux_name.to_string(), seq, true);
    }
}

/// Forwards a mouse press, release, or drag with modifiers to `tmux_name`, using SGR 1006
/// when `#{mouse_sgr_flag}` is set and falling back to X10 otherwise.
pub fn send_mouse_button(
    tmux_name: &str,
    button: MouseButton,
    kind: MouseEventKind,
    mods: KeyModifiers,
    col: u16,
    row: u16,
) {
    let (sgr, any) = query_pane_mouse_flags(tmux_name);
    if !any {
        return;
    }
    if let Some(seq) = encode_mouse_sequence(button, kind, mods, col, row, sgr) {
        let droppable = matches!(kind, MouseEventKind::Drag(_));
        enqueue_mouse_seq(tmux_name.to_string(), seq, droppable);
    }
}

pub fn send_mouse_click(tmux_name: &str, col: u16, row: u16) {
    let (sgr, _) = query_pane_mouse_flags(tmux_name);
    if let (Some(press), Some(release)) = (
        encode_mouse_sequence(
            MouseButton::Left,
            MouseEventKind::Down(MouseButton::Left),
            KeyModifiers::NONE,
            col,
            row,
            sgr,
        ),
        encode_mouse_sequence(
            MouseButton::Left,
            MouseEventKind::Up(MouseButton::Left),
            KeyModifiers::NONE,
            col,
            row,
            sgr,
        ),
    ) {
        enqueue_mouse_seq(tmux_name.to_string(), format!("{press}{release}"), false);
    }
}

struct MouseQueue {
    items: VecDeque<(String, String, bool)>,
    worker_started: bool,
}

fn enqueue_mouse_seq(tmux_name: String, seq: String, droppable: bool) {
    static MQ: OnceLock<(Mutex<MouseQueue>, Condvar)> = OnceLock::new();
    let (lock, cv) = MQ.get_or_init(|| {
        (
            Mutex::new(MouseQueue {
                items: VecDeque::new(),
                worker_started: false,
            }),
            Condvar::new(),
        )
    });
    let mut q = lock.lock().unwrap();
    q.items.push_back((tmux_name, seq, droppable));
    while q.items.len() > 64 {
        if let Some(pos) = q.items.iter().position(|(_, _, d)| *d) {
            q.items.remove(pos);
        } else {
            break;
        }
    }
    if !q.worker_started {
        q.worker_started = true;
        thread::spawn(move || loop {
            let batch = {
                let mut q = lock.lock().unwrap();
                while q.items.is_empty() {
                    q = cv.wait(q).unwrap();
                }
                // Coalesce all consecutive queued mouse sequences for the same pane
                // into one combined `send-keys -H` burst with zero artificial sleep.
                let (tname, mut combined, _) = q.items.pop_front().unwrap();
                while let Some((next_tname, _, _)) = q.items.front() {
                    if next_tname != &tname || combined.len() >= 240 {
                        break;
                    }
                    if let Some((_, next_seq, _)) = q.items.pop_front() {
                        combined.push_str(&next_seq);
                    }
                }
                (tname, combined)
            };
            send_literal(&batch.0, &batch.1);
        });
    }
    cv.notify_one();
}

fn runtime_executable(runtime: &str) -> Option<String> {
    if runtime != "shell" {
        let registry = seshctl_core::runtime::default_registry();
        let profile = registry.get(runtime).ok()?;
        return Some(
            std::iter::once(&profile.executable)
                .chain(&profile.executable_aliases)
                .find(|name| command_exists(name))
                .unwrap_or(&profile.executable)
                .clone(),
        );
    }
    #[cfg(windows)]
    {
        if command_exists("pwsh") {
            Some("pwsh".to_string())
        } else if command_exists("powershell") {
            Some("powershell".to_string())
        } else {
            Some(std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string()))
        }
    }
    #[cfg(not(windows))]
    {
        Some(std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string()))
    }
}

#[cfg(windows)]
fn normalize_windows_spawn_argv(mut argv: Vec<String>) -> Vec<String> {
    if argv.is_empty() {
        return argv;
    }
    let resolved: PathBuf = {
        let first = PathBuf::from(&argv[0]);
        let ext = first
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        if matches!(ext.as_deref(), Some("exe" | "com" | "cmd" | "bat" | "ps1")) && first.is_file()
        {
            first
        } else if first.components().count() > 1 {
            // npm / volta / scoop shims often sit next to an extensionless POSIX script;
            // resolve sibling .exe / .cmd / .bat / .ps1 so CreateProcessW never hits error 193.
            let mut found = None;
            for suffix in ["exe", "cmd", "bat", "ps1"] {
                let cand = PathBuf::from(format!("{}.{suffix}", argv[0]));
                if cand.is_file() {
                    found = Some(cand);
                    break;
                }
            }
            found.unwrap_or(first)
        } else {
            corral_core::shell_env::which(&argv[0]).unwrap_or(first)
        }
    };
    let ext = resolved
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    let resolved_str = resolved.display().to_string();
    match ext.as_deref() {
        Some("cmd" | "bat") => {
            let mut wrapped = Vec::with_capacity(argv.len() + 2);
            wrapped.push("cmd.exe".to_string());
            wrapped.push("/C".to_string());
            wrapped.push(resolved_str);
            wrapped.extend(argv.into_iter().skip(1));
            wrapped
        }
        Some("ps1") => {
            let mut wrapped = Vec::with_capacity(argv.len() + 3);
            wrapped.push(if command_exists("pwsh") {
                "pwsh".to_string()
            } else {
                "powershell.exe".to_string()
            });
            wrapped.push("-NoProfile".to_string());
            wrapped.push("-File".to_string());
            wrapped.push(resolved_str);
            wrapped.extend(argv.into_iter().skip(1));
            wrapped
        }
        _ => {
            argv[0] = resolved_str;
            argv
        }
    }
}

fn spawn_tmux_argv(
    runtime: &str,
    ident: &str,
    cwd: &str,
    width: u16,
    height: u16,
    argv: &[String],
) -> Option<(String, String)> {
    if argv.is_empty() {
        return None;
    }
    let tmux_name = format!("corral-{runtime}-{ident}");
    let w = width.max(40).to_string();
    let h = height.max(10).to_string();
    let effective_cwd = if Path::new(cwd).is_dir() { cwd } else { "." };
    let socket = corral_tmux::tmux_socket_name();
    let conf = corral_tmux::prepare_keepalive_server(&socket);
    let (bound_argv, identity_env) =
        corral_core::identity::hosted_identity_bindings(runtime, argv, effective_cwd, ident);
    #[cfg(windows)]
    let bound_argv = normalize_windows_spawn_argv(bound_argv);
    let mut cmd = tmux_cmd();
    cmd.arg("-f").arg(&conf);
    cmd.args([
        "new-session",
        "-d",
        "-s",
        &tmux_name,
        "-x",
        &w,
        "-y",
        &h,
        "-c",
        effective_cwd,
        "-e",
        &format!("CORRAL_RUNTIME={runtime}"),
        "-e",
        &format!("CORRAL_SESSION_ID={ident}"),
        "-e",
        "COLORTERM=truecolor",
    ]);
    cmd.args(&identity_env);
    cmd.arg("--");
    cmd.args(&bound_argv);
    let out = cmd.output().ok()?;
    if out.status.success() {
        let _ = corral_tmux::ensure_truecolor_on_socket(&socket);
        Some((format!("{runtime}:{ident}"), tmux_name))
    } else {
        None
    }
}

fn gen_short_ident() -> String {
    format!(
        "{:08x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() ^ (d.as_secs() as u32))
            .unwrap_or(1)
    )
}

/// Build launch argv for a fresh hosted session via SeshCtl.
pub fn build_create_argv(runtime: &str, cwd: &str) -> Option<Vec<String>> {
    if runtime == "shell" {
        return Some(vec![runtime_executable(runtime)?]);
    }
    seshctl_core::runtime::build_create_plan(
        runtime,
        Path::new(cwd).is_absolute().then_some(cwd),
        &seshctl_core::runtime::CreatePlanOptions {
            auto_approve: true,
            ..Default::default()
        },
    )
    .ok()
    .map(|plan| plan.argv)
}

/// Build resume argv for an existing session via SeshCtl.
pub fn build_resume_argv(
    runtime: &str,
    session_id: &str,
    session_path: &str,
    cwd: &str,
) -> Option<Vec<String>> {
    seshctl_core::runtime::build_resume_plan(
        runtime,
        &seshctl_core::runtime::ResumeSessionMapping {
            id: Some(session_id),
            path: Some(session_path),
            cwd: Path::new(cwd).is_absolute().then_some(cwd),
        },
        &seshctl_core::runtime::ResumePlanOptions {
            auto_approve: true,
            ..Default::default()
        },
    )
    .ok()
    .map(|plan| plan.argv)
}

pub fn host_new_session(
    runtime: &str,
    cwd: &str,
    width: u16,
    height: u16,
) -> Option<(String, String)> {
    host_new_session_with_base(runtime, cwd, width, height).map(|(k, t, _)| (k, t))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TuiNewSessionPlan {
    pub base_runtime: String,
    pub argv: Vec<String>,
    pub launched_model: Option<String>,
    pub launched_effort: Option<String>,
}

/// Plans argv for a new interactive TUI session. Custom runtime presets keep
/// their configured model/effort; plain built-in runtimes fall back to Corral's
/// remembered per-runtime default (`model-runtime-defaults.json`), matching
/// `corral-remote`'s `session.new` while leaving CLI direct launch untouched.
pub(crate) fn plan_tui_new_session_from(
    custom_cfg: Option<&Path>,
    defaults_path: Option<&Path>,
    runtime: &str,
    cwd: &str,
) -> Option<TuiNewSessionPlan> {
    let planned = corral_core::custom_runtimes::plan_runtime_create(
        custom_cfg,
        runtime,
        cwd,
        None,
        None,
        &[],
    )
    .ok()?;
    let mut argv = planned.argv;
    let mut launched_model = planned.model;
    let mut launched_effort = planned.effort;
    if planned.custom_runtime.is_none() && launched_model.is_none() && launched_effort.is_none() {
        let (extra, saved_m, saved_e) = match defaults_path {
            Some(path) => corral_core::model_switch::resolve_remembered_launch_flags_from(
                path,
                &planned.base_runtime,
            ),
            None => {
                corral_core::model_switch::resolve_remembered_launch_flags(&planned.base_runtime)
            }
        };
        if !extra.is_empty() {
            argv = corral_core::model_switch::apply_switch_argv_to_plan(
                &planned.base_runtime,
                argv,
                &extra,
            );
            launched_model = saved_m;
            launched_effort = saved_e;
        }
    }
    Some(TuiNewSessionPlan {
        base_runtime: planned.base_runtime,
        argv,
        launched_model,
        launched_effort,
    })
}

pub fn host_new_session_with_base(
    runtime: &str,
    cwd: &str,
    width: u16,
    height: u16,
) -> Option<(String, String, String)> {
    if runtime == "shell" {
        let argv = build_create_argv(runtime, cwd)?;
        let ident = gen_short_ident();
        let (key, tmux_name) = spawn_tmux_argv(runtime, &ident, cwd, width, height, &argv)?;
        return Some((key, tmux_name, "shell".to_string()));
    }
    let plan = plan_tui_new_session_from(None, None, runtime, cwd)?;
    let ident = gen_short_ident();
    let (key, tmux_name) =
        spawn_tmux_argv(&plan.base_runtime, &ident, cwd, width, height, &plan.argv)?;
    if plan.launched_model.is_some() || plan.launched_effort.is_some() {
        corral_core::model_switch::record_switch_override(
            &plan.base_runtime,
            &ident,
            plan.launched_model.as_deref(),
            plan.launched_effort.as_deref(),
        );
    }
    Some((key, tmux_name, plan.base_runtime))
}

/// Resumes an existing historical session inside a Corral-hosted tmux session using
/// each runtime's native resume flag + Corral's default auto-approve arguments.
/// Carries forward any pending switch or switch override fresher than the transcript.
pub fn host_resume_session(
    runtime: &str,
    session_id: &str,
    session_path: &str,
    cwd: &str,
    width: u16,
    height: u16,
) -> Option<(String, String)> {
    seshctl_core::history::verify_resume_source(runtime, Some(session_id), Some(session_path), cwd)
        .ok()?;
    let mut argv = build_resume_argv(runtime, session_id, session_path, cwd)?;
    let (extra, sw_model, sw_effort, from_pending) =
        corral_core::model_switch::resolve_resume_switch_flags(runtime, session_id, session_path);
    if !extra.is_empty() {
        argv = corral_core::model_switch::apply_switch_argv_to_plan(runtime, argv, &extra);
    }
    let short_ident: String = session_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    let ident = if short_ident.is_empty() {
        gen_short_ident()
    } else {
        short_ident
    };
    let (_, tmux_name) = spawn_tmux_argv(runtime, &ident, cwd, width, height, &argv)?;
    if from_pending {
        corral_core::model_switch::clear_pending_switch(runtime, session_id);
        corral_core::model_switch::record_switch_override(
            runtime,
            session_id,
            sw_model.as_deref(),
            sw_effort.as_deref(),
        );
    }
    Some((format!("{runtime}:{session_id}"), tmux_name))
}

use corral_core::control::fork::opencode_supports_fork;
pub use corral_core::control::fork::{clone_cursor_session, clone_opencode_session};

/// Native fork / disk-clone copy of an existing session on the same runtime.
#[allow(clippy::too_many_arguments)]
pub fn host_copy_session(
    source_runtime: &str,
    source_id: &str,
    source_path: &str,
    source_title: &str,
    cwd: &str,
    width: u16,
    height: u16,
) -> Result<(String, String), String> {
    let exe = runtime_executable(source_runtime)
        .ok_or_else(|| format!("unsupported runtime '{source_runtime}'"))?;
    let native_fork = || {
        if source_runtime == "pi" && !Path::new(source_path).is_file() {
            return Err("pi session has no history file to fork".to_string());
        }
        seshctl_core::history::verify_resume_source(
            source_runtime,
            Some(source_id),
            Some(source_path),
            cwd,
        )
        .map_err(|error| error.message)?;
        let plan = seshctl_core::runtime::build_fork_plan(
            source_runtime,
            &seshctl_core::runtime::ResumeSessionMapping {
                id: Some(source_id),
                path: Some(source_path),
                cwd: Some(cwd),
            },
            true,
        )
        .map_err(|error| error.message)?;
        let ident = gen_short_ident();
        spawn_tmux_argv(source_runtime, &ident, cwd, width, height, &plan.argv)
            .ok_or_else(|| format!("failed to fork {source_runtime} session"))
    };
    match source_runtime {
        "claude" | "codex" | "pi" => native_fork(),
        "opencode" if opencode_supports_fork(&exe) => native_fork(),
        "opencode" => {
            let new_id = clone_opencode_session(source_path, source_id, source_title)?;
            host_resume_session("opencode", &new_id, source_path, cwd, width, height)
                .ok_or_else(|| "failed to resume cloned opencode session".to_string())
        }
        "cursor" => {
            let (new_id, new_path) = clone_cursor_session(source_path, source_title)?;
            host_resume_session(
                "cursor",
                &new_id,
                &new_path.to_string_lossy(),
                cwd,
                width,
                height,
            )
            .ok_or_else(|| "failed to resume cloned cursor session".to_string())
        }
        "antigravity" => Err(
            "Antigravity does not support native fork — use 'New session from this history'"
                .to_string(),
        ),
        other => Err(format!("fork is not supported for runtime '{other}'")),
    }
}

/// Starts a fresh session on `target_runtime` using a structured `corral-core`
/// Markdown handoff package (`package_path`) and `inline_prompt`.
#[allow(clippy::too_many_arguments)]
pub fn host_handoff_session(
    target_runtime: &str,
    package_path: &Path,
    inline_prompt: &str,
    cwd: &str,
    width: u16,
    height: u16,
) -> Option<(String, String)> {
    let pkg_dir = package_path.parent().and_then(Path::to_str);
    let mut argv = seshctl_core::runtime::build_initial_prompt_plan(
        target_runtime,
        Some(cwd),
        inline_prompt,
        pkg_dir,
        true,
    )
    .ok()?
    .argv;
    argv[0] = runtime_executable(target_runtime)?;
    let ident = gen_short_ident();
    spawn_tmux_argv(target_runtime, &ident, cwd, width, height, &argv)
}

pub fn kill_session(tmux_name: &str) {
    close_channel(tmux_name);
    let socket = corral_tmux::tmux_socket_name();
    let _ = corral_core::scanner::kill_tmux_session_and_reap(&socket, tmux_name);
}

/// Non-blocking variant of [`kill_session`] for interactive model-switch
/// respawns: immediately kills the tmux pane and reaps stubborn descendants
/// asynchronously on a background thread.
pub fn kill_session_fast(tmux_name: &str) {
    close_channel(tmux_name);
    let socket = corral_tmux::tmux_socket_name();
    let _ = corral_core::scanner::kill_tmux_session_and_reap_fast(&socket, tmux_name);
}

/// Kills a hosted tmux session quickly and waits briefly until `has-session`
/// reports it gone so an immediate respawn never collides on the same name.
pub fn kill_session_fast_and_wait(tmux_name: &str, max_wait: Duration) {
    kill_session_fast(tmux_name);
    let deadline = Instant::now() + max_wait;
    while Instant::now() < deadline {
        let alive = tmux_cmd()
            .args(["has-session", "-t", tmux_name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !alive {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// Kills a hosted tmux session and waits until `has-session` reports it gone
/// (preventing restart races against the dying tmux pane).
pub fn kill_session_and_wait(tmux_name: &str, max_wait: Duration) {
    kill_session(tmux_name);
    let deadline = Instant::now() + max_wait;
    while Instant::now() < deadline {
        let alive = tmux_cmd()
            .args(["has-session", "-t", tmux_name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !alive {
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }
}

fn resolve_restart_ident(pane_name: &str, session_id: &str) -> String {
    corral_core::scanner::parse_hosted_session_name(pane_name)
        .map(|(_, id)| id)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| (!session_id.trim().is_empty()).then(|| session_id.to_string()))
        .unwrap_or_else(|| {
            pane_name
                .rsplit('-')
                .next()
                .unwrap_or(pane_name)
                .to_string()
        })
}

/// Restarts a hosted tmux session in-place with model/effort switch extra argv,
/// using the full Corral tmux environment (resolved binary, keepalive config,
/// truecolor, identity bindings, and proper pane dimensions).
#[allow(clippy::too_many_arguments)]
pub fn restart_hosted_session_with_extra_argv(
    runtime: &str,
    session_id: &str,
    session_path: &str,
    cwd: &str,
    pane_name: &str,
    width: u16,
    height: u16,
    extra_argv: &[String],
) -> Result<(), String> {
    let effective_cwd = if Path::new(cwd).is_dir() { cwd } else { "." };
    let base_argv = if !session_path.trim().is_empty() {
        corral_core::control::prepare_resume_argv(runtime, session_id, session_path, effective_cwd)
            .ok()
            .or_else(|| build_resume_argv(runtime, session_id, session_path, effective_cwd))
            .ok_or_else(|| format!("unable to build resume command for {runtime}"))?
    } else {
        build_create_argv(runtime, effective_cwd)
            .ok_or_else(|| format!("unable to build create command for {runtime}"))?
    };
    let argv = corral_core::model_switch::apply_switch_argv_to_plan(runtime, base_argv, extra_argv);
    kill_session_fast_and_wait(pane_name, Duration::from_millis(800));

    let ident = resolve_restart_ident(pane_name, session_id);
    let socket = corral_tmux::tmux_socket_name();
    let conf = corral_tmux::prepare_keepalive_server(&socket);
    let (bound_argv, identity_env) =
        corral_core::identity::hosted_identity_bindings(runtime, &argv, effective_cwd, &ident);
    #[cfg(windows)]
    let bound_argv = normalize_windows_spawn_argv(bound_argv);
    let w = width.max(40).to_string();
    let h = height.max(12).to_string();
    let mut cmd = tmux_cmd();
    cmd.arg("-f").arg(&conf);
    cmd.args([
        "new-session",
        "-d",
        "-s",
        pane_name,
        "-x",
        &w,
        "-y",
        &h,
        "-c",
        effective_cwd,
        "-e",
        &format!("CORRAL_RUNTIME={runtime}"),
        "-e",
        &format!("CORRAL_SESSION_ID={ident}"),
        "-e",
        "COLORTERM=truecolor",
    ]);
    cmd.args(&identity_env);
    cmd.arg("--");
    cmd.args(&bound_argv);
    let out = cmd
        .output()
        .map_err(|e| format!("failed to spawn tmux: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("tmux new-session exited with {}", out.status)
        } else {
            format!("tmux new-session failed: {stderr}")
        });
    }
    corral_tmux::ensure_truecolor_on_socket(&socket);
    Ok(())
}

fn tmux_modifier_prefix(ctrl: bool, alt: bool, shift: bool) -> String {
    let mut prefix = String::new();
    if ctrl {
        prefix.push_str("C-");
    }
    if alt {
        prefix.push_str("M-");
    }
    if shift {
        prefix.push_str("S-");
    }
    prefix
}

/// Maps a crossterm `KeyEvent` to a tmux key name (`None` means send literal char).
pub fn map_key_to_tmux_name(key: KeyEvent) -> Option<String> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    match key.code {
        KeyCode::Char(c) => {
            if ctrl && alt {
                let lower = c.to_ascii_lowercase();
                Some(match lower {
                    '/' | '_' => "C-M-_".to_string(),
                    ' ' => "C-M-Space".to_string(),
                    other => format!("C-M-{other}"),
                })
            } else if ctrl {
                let lower = c.to_ascii_lowercase();
                Some(match lower {
                    '/' | '_' => "C-_".to_string(),
                    ' ' => "C-Space".to_string(),
                    other => format!("C-{other}"),
                })
            } else if alt {
                Some(if c == ' ' {
                    "M-Space".to_string()
                } else {
                    format!("M-{c}")
                })
            } else {
                None
            }
        }
        KeyCode::Enter => Some(format!("{}Enter", tmux_modifier_prefix(ctrl, alt, shift))),
        KeyCode::Backspace => Some(format!("{}BSpace", tmux_modifier_prefix(ctrl, alt, shift))),
        KeyCode::Tab => Some(if shift {
            format!("{}BTab", tmux_modifier_prefix(ctrl, alt, false))
        } else {
            format!("{}Tab", tmux_modifier_prefix(ctrl, alt, false))
        }),
        KeyCode::BackTab => Some("BTab".to_string()),
        KeyCode::Esc => Some("Escape".to_string()),
        KeyCode::Up => Some(format!("{}Up", tmux_modifier_prefix(ctrl, alt, shift))),
        KeyCode::Down => Some(format!("{}Down", tmux_modifier_prefix(ctrl, alt, shift))),
        KeyCode::Left => Some(format!("{}Left", tmux_modifier_prefix(ctrl, alt, shift))),
        KeyCode::Right => Some(format!("{}Right", tmux_modifier_prefix(ctrl, alt, shift))),
        KeyCode::Home => Some(format!("{}Home", tmux_modifier_prefix(ctrl, alt, shift))),
        KeyCode::End => Some(format!("{}End", tmux_modifier_prefix(ctrl, alt, shift))),
        KeyCode::PageUp => Some(format!("{}PPage", tmux_modifier_prefix(ctrl, alt, shift))),
        KeyCode::PageDown => Some(format!("{}NPage", tmux_modifier_prefix(ctrl, alt, shift))),
        KeyCode::Delete => Some(format!("{}DC", tmux_modifier_prefix(ctrl, alt, shift))),
        KeyCode::Insert => Some(format!("{}IC", tmux_modifier_prefix(ctrl, alt, shift))),
        KeyCode::F(n) => Some(format!("{}F{n}", tmux_modifier_prefix(ctrl, alt, shift))),
        _ => Some(String::new()),
    }
}

pub fn forward_key_event(tmux_name: &str, key: KeyEvent) {
    match map_key_to_tmux_name(key) {
        None => {
            if let KeyCode::Char(c) = key.code {
                let mut s = [0u8; 4];
                send_literal(tmux_name, c.encode_utf8(&mut s));
            }
        }
        Some(name) if !name.is_empty() => send_key_name(tmux_name, &name),
        Some(_) => {}
    }
}

/// Sends a chat message to an existing hosted tmux pane using Corral's shared
/// `corral_core::control::steering::deliver_chat_text` policy (matching `corral-remote`'s
/// `input.text` steering semantics across all 6 active runtimes).
pub fn send_chat_message_to_pane(
    tmux_name: &str,
    runtime: &str,
    session_id: &str,
    text: &str,
    attention: Option<&str>,
) -> Result<(), String> {
    let backend = corral_core::control::bound_asc_backend(tmux_name);
    corral_core::control::steering::deliver_chat_text(
        &backend,
        tmux_name,
        runtime,
        session_id,
        text,
        true,
        || attention.map(str::to_string),
    )
    .map_err(|e| e.message)
}

fn per_pane_switch_lock(pane_name: &str) -> std::sync::Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, std::sync::Arc<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(pane_name.to_string())
        .or_insert_with(|| std::sync::Arc::new(Mutex::new(())))
        .clone()
}

/// Serializes model switches and outgoing chat sends on the same canonical
/// session key so pressing Enter mid-switch transparently waits for the respawn
/// to finish before delivering the prompt to the newly chosen model.
pub fn per_session_switch_lock(session_key: &str) -> std::sync::Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, std::sync::Arc<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() > 256 {
        guard.retain(|_, v| std::sync::Arc::strong_count(v) > 1);
    }
    guard
        .entry(session_key.to_string())
        .or_insert_with(|| std::sync::Arc::new(Mutex::new(())))
        .clone()
}

/// Waits briefly for a freshly spawned or restarted tmux pane to render visible
/// output before injecting a chat message.
pub fn wait_for_pane_visible(tmux_name: &str, height: u16, max_wait: Duration) {
    let deadline = Instant::now() + max_wait;
    let min_settle = Instant::now() + Duration::from_millis(600);
    while Instant::now() < deadline {
        if Instant::now() >= min_settle {
            if let Some((cap, _)) = capture_pane(tmux_name, 0, height) {
                if cap.lines().any(|l| !l.trim().is_empty()) {
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(120));
    }
}

/// Converges a deferred model/effort switch for a hosted session once it is no
/// longer `working`. Safe to invoke from both periodic idle ticks and
/// just-in-time before sending a chat message (serialized per tmux pane).
#[allow(clippy::too_many_arguments)]
pub fn flush_pending_model_switch_for_session(
    runtime: &str,
    session_id: &str,
    session_path: &str,
    cwd: &str,
    pane_name: &str,
    is_working: bool,
    width: u16,
    height: u16,
) -> Option<(Option<String>, Option<String>, serde_json::Value)> {
    if is_working || pane_name.trim().is_empty() || pane_name == "__demo_live__" {
        return None;
    }
    if !corral_core::model_switch::has_any_pending_switches() {
        return None;
    }
    corral_core::model_switch::find_pending_switch_id(runtime, session_id, Some(pane_name))?;
    let pane_lock = per_pane_switch_lock(pane_name);
    let _guard = pane_lock.lock().unwrap_or_else(|e| e.into_inner());
    let (matched_id, pending_model, pending_effort) =
        corral_core::model_switch::find_pending_switch_id(runtime, session_id, Some(pane_name))?;
    let sw_sess = corral_core::model_switch::SwitchSession {
        key: format!("{runtime}:{session_id}"),
        runtime: runtime.to_string(),
        id: session_id.to_string(),
        path: session_path.to_string(),
        pane: Some(pane_name.to_string()),
        attention: "idle".to_string(),
    };
    let effective_cwd = if cwd.trim().is_empty() { "." } else { cwd };
    let restart_fn = |extra_argv: &[String]| -> Result<(), String> {
        restart_hosted_session_with_extra_argv(
            &sw_sess.runtime,
            &sw_sess.id,
            &sw_sess.path,
            effective_cwd,
            pane_name,
            width,
            height,
            extra_argv,
        )
    };
    match corral_core::model_switch::set_session_model(
        &sw_sess,
        pending_model.as_deref(),
        pending_effort.as_deref(),
        &restart_fn,
    ) {
        Ok(res) => {
            if matched_id != session_id {
                corral_core::model_switch::clear_pending_switch(runtime, &matched_id);
            }
            let (cur_m, cur_e, cat) = corral_core::model_switch::resolve_session_model_state(
                runtime,
                session_id,
                session_path,
                false,
            );
            let final_m = res
                .get("model")
                .and_then(serde_json::Value::as_str)
                .map(String::from)
                .or(cur_m)
                .or(pending_model);
            let final_e = res
                .get("reasoning_level")
                .and_then(serde_json::Value::as_str)
                .map(String::from)
                .or(cur_e)
                .or(pending_effort);
            Some((final_m, final_e, cat))
        }
        Err(("usage_error" | "not_found", _)) => {
            corral_core::model_switch::clear_pending_switch(runtime, &matched_id);
            None
        }
        Err(_) => None,
    }
}

/// Resumes an ended session into a hosted tmux pane, waits briefly for its TUI
/// prompt to settle, and delivers the chat message.
#[allow(clippy::too_many_arguments)]
pub fn resume_and_send_chat_message(
    runtime: &str,
    session_id: &str,
    path: &str,
    cwd: &str,
    text: &str,
    width: u16,
    height: u16,
) -> Result<(String, String), String> {
    let (key, tmux_name) = host_resume_session(runtime, session_id, path, cwd, width, height)
        .ok_or_else(|| format!("Failed to resume {runtime}"))?;
    wait_for_pane_visible(&tmux_name, height, Duration::from_secs(6));
    send_chat_message_to_pane(&tmux_name, runtime, session_id, text, None)?;
    Ok((key, tmux_name))
}

/// Sends the runtime-appropriate interrupt sequence (`Escape` / `Escape Escape` / `C-c`)
/// to a hosted tmux pane.
pub fn interrupt_hosted_session(tmux_name: &str, runtime: &str) -> Result<(), String> {
    corral_core::control::steering::interrupt_hosted_session(tmux_name, runtime)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_corral_and_legacy_hosted_names() {
        assert_eq!(
            parse_hosted_session_name("corral-claude-abc12345"),
            Some(("claude".into(), "abc12345".into()))
        );
        assert_eq!(
            parse_hosted_session_name("sc-codex-99ff"),
            Some(("codex".into(), "99ff".into()))
        );
        assert_eq!(parse_hosted_session_name("other-session"), None);
    }

    #[test]
    fn parses_tmux_output_payload_bytes() {
        assert_eq!(
            parse_control_line("%output %0 hello\\015\\012"),
            ControlLine::Output(b"hello\r\n".to_vec())
        );
        assert_eq!(
            parse_control_line("%extended-output %0 12 : hi\\012"),
            ControlLine::Output(b"hi\n".to_vec())
        );
    }

    #[test]
    fn parses_pane_state_response() {
        let st = parse_pane_state_line("12\t5\t1\t340\n").unwrap();
        assert_eq!(st.cursor_x, 12);
        assert_eq!(st.cursor_y, 5);
        assert!(st.mouse_any_flag);
        assert_eq!(st.history_size, 340);
    }

    #[test]
    fn create_and_resume_argv_delegate_to_seshctl_core_without_codex_no_daemon() {
        let codex = build_create_argv("codex", "/tmp/proj").expect("codex create");
        assert_eq!(codex[0], "codex");
        assert!(!codex.iter().any(|a| a == "--no-daemon"));
        assert!(codex
            .iter()
            .any(|a| a == "--dangerously-bypass-approvals-and-sandbox"));

        let codex_resume =
            build_resume_argv("codex", "sess-99", "", "/tmp/proj").expect("codex resume");
        assert_eq!(codex_resume[0], "codex");
        assert_eq!(codex_resume[1], "resume");
        assert!(!codex_resume.iter().any(|a| a == "--no-daemon"));
        assert_eq!(codex_resume.last().map(String::as_str), Some("sess-99"));

        let pi_resume =
            build_resume_argv("pi", "short", "/tmp/h.jsonl", "/tmp/proj").expect("pi resume");
        assert!(pi_resume.contains(&"--session".to_string()));
        assert!(pi_resume.contains(&"/tmp/h.jsonl".to_string()));
    }

    #[cfg(feature = "embedded-seshctl")]
    #[test]
    fn pane_lock_path_matches_python_corral_sha256_contract() {
        let pane = "corral-codex-12345678";
        let path = pane_lock_path(pane);
        assert_eq!(
            path.file_name().and_then(|s| s.to_str()),
            Some("b94cd696c0d38e16127a462d847169622da3474641dcf97ca1f38bc3fb288a8f.lock")
        );
        let backend = bound_asc_backend(pane);
        assert!(backend.binding.is_some());
        assert_eq!(backend.socket, KEEPALIVE_SOCKET);
        assert_eq!(backend.lock_path(pane), path);
    }

    #[test]
    fn map_key_to_tmux_name_table_covers_all_modifiers() {
        let cases: &[(KeyCode, KeyModifiers, Option<&str>)] = &[
            (KeyCode::Char('a'), KeyModifiers::NONE, None),
            (KeyCode::Char('c'), KeyModifiers::CONTROL, Some("C-c")),
            (KeyCode::Char('/'), KeyModifiers::CONTROL, Some("C-_")),
            (KeyCode::Char('_'), KeyModifiers::CONTROL, Some("C-_")),
            (KeyCode::Char(' '), KeyModifiers::CONTROL, Some("C-Space")),
            (KeyCode::Char('x'), KeyModifiers::ALT, Some("M-x")),
            (KeyCode::Char(' '), KeyModifiers::ALT, Some("M-Space")),
            (
                KeyCode::Char('g'),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
                Some("C-M-g"),
            ),
            (
                KeyCode::Char(' '),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
                Some("C-M-Space"),
            ),
            (KeyCode::Up, KeyModifiers::ALT, Some("M-Up")),
            (KeyCode::Down, KeyModifiers::ALT, Some("M-Down")),
            (KeyCode::Left, KeyModifiers::SHIFT, Some("S-Left")),
            (KeyCode::Right, KeyModifiers::SHIFT, Some("S-Right")),
            (KeyCode::Backspace, KeyModifiers::ALT, Some("M-BSpace")),
            (KeyCode::Enter, KeyModifiers::ALT, Some("M-Enter")),
            (KeyCode::Enter, KeyModifiers::SHIFT, Some("S-Enter")),
            (
                KeyCode::Home,
                KeyModifiers::CONTROL | KeyModifiers::ALT,
                Some("C-M-Home"),
            ),
            (KeyCode::End, KeyModifiers::SHIFT, Some("S-End")),
            (KeyCode::PageUp, KeyModifiers::ALT, Some("M-PPage")),
            (KeyCode::PageDown, KeyModifiers::CONTROL, Some("C-NPage")),
            (KeyCode::Delete, KeyModifiers::ALT, Some("M-DC")),
            (KeyCode::Insert, KeyModifiers::SHIFT, Some("S-IC")),
            (KeyCode::Tab, KeyModifiers::SHIFT, Some("BTab")),
            (
                KeyCode::Tab,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                Some("C-BTab"),
            ),
            (KeyCode::BackTab, KeyModifiers::NONE, Some("BTab")),
            (KeyCode::F(5), KeyModifiers::ALT, Some("M-F5")),
            (
                KeyCode::F(12),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                Some("C-S-F12"),
            ),
        ];

        for (code, mods, expected) in cases {
            let ev = KeyEvent::new(*code, *mods);
            assert_eq!(
                map_key_to_tmux_name(ev).as_deref(),
                *expected,
                "key={code:?} mods={mods:?}"
            );
        }
    }

    #[test]
    fn prompt_matching_joins_soft_wraps_collapses_whitespace_and_handles_occurrences() {
        let lines = [
            TerminalTextLine {
                text: "›   请帮我检查",
                wrapped: false,
            },
            TerminalTextLine {
                text: "一下auth   模块",
                wrapped: true,
            },
            TerminalTextLine {
                text: "• Checked auth.",
                wrapped: false,
            },
            TerminalTextLine {
                text: "› 继续",
                wrapped: false,
            },
            TerminalTextLine {
                text: "• Quoted: 继续",
                wrapped: false,
            },
            TerminalTextLine {
                text: "› 继续",
                wrapped: false,
            },
        ];

        let cands = find_prompt_candidates(&lines, "请帮我检查一下auth 模块");
        assert_eq!(cands.len(), 1);
        assert_eq!(
            cands[0],
            PromptTextMatch {
                start_line: 0,
                start_column: 4,
                end_line: 1,
                end_column: 11,
            }
        );

        // Repeated prompt "继续" appears 3 times in text (lines 3, 4, 5), only twice as user markers (3, 5).
        assert_eq!(
            select_prompt_line_with_occurrence(&lines, "继续", 0, 2),
            Some(3)
        );
        assert_eq!(
            select_prompt_line_with_occurrence(&lines, "继续", 1, 2),
            Some(5)
        );
        assert_eq!(
            select_prompt_line_with_occurrence(&lines, "继续", 2, 2),
            None
        );
        assert_eq!(
            select_prompt_line_with_occurrence(&lines, "不存在", 0, 1),
            None
        );

        // Reconcile soft-wrapped lines against joined lines.
        let raw = ["abcd", "ef", "next"];
        let joined = ["abcdef", "next"];
        let reconciled = reconcile_wrapped_lines(&raw, &joined, 4);
        assert!(!reconciled[0].wrapped);
        assert!(reconciled[1].wrapped);
        assert!(!reconciled[2].wrapped);
    }

    #[test]
    fn runtime_navigation_guards_and_cancel_flag() {
        // Codex backtrack ready: dim placeholder + blank row below + historical interrupted notice above.
        let ready = "Conversation interrupted\n\x1b[1m› \x1b[0m\x1b[2mWrite tests...\x1b[0m\n\n  gpt-5 · 100% context";
        assert!(codex_backtrack_ready(ready));

        // Non-dim text in composer (draft) -> not ready.
        let draft = "› hello world\n\n  gpt-5";
        assert!(!codex_backtrack_ready(draft));

        // Active braille spinner -> not ready.
        let working = "⠋ Working (3s • esc to interrupt)\n› \x1b[2mWrite tests...\x1b[0m\n\n";
        assert!(!codex_backtrack_ready(working));

        // OpenCode Timeline guard.
        assert!(opencode_ready_for_timeline("┃ hello\n╹▀▀▀▀▀▀▀▀▀▀▀▀\n"));
        assert!(!opencode_ready_for_timeline(
            "Commands  esc\n╹▀▀▀▀▀▀▀▀▀▀▀▀\n"
        ));

        // Top banner recognition ignores quoted banners in later rows.
        assert!(at_conversation_top(
            "claude",
            "╭── Claude Code v2.1.300\n❯ hi"
        ));
        assert!(!at_conversation_top(
            "claude",
            "❯ hi\n• output\n• saw Claude Code v2.1.300\n"
        ));

        // Cancel flag aborts immediately without invoking tmux.
        let cancel = AtomicBool::new(true);
        let req = PromptJumpRequest {
            tmux_name: "corral-codex-nonexistent",
            runtime: "codex",
            prompt_text: "hello",
            pane_height: 24,
            occurrence: 0,
            total: 1,
            prompt_ordinal: None,
            prompt_count: None,
            prompt_texts: None,
            allow_escape: true,
        };
        assert_eq!(
            jump_to_prompt(&req, &cancel),
            PromptJumpResult::Failed("cancelled".into())
        );
    }

    #[test]
    fn mouse_encoding_covers_sgr_x10_buttons_drag_and_modifiers() {
        assert_eq!(
            encode_mouse_sequence(
                MouseButton::Left,
                MouseEventKind::Down(MouseButton::Left),
                KeyModifiers::NONE,
                4,
                9,
                true,
            ),
            Some("\x1b[<0;5;10M".to_string())
        );
        assert_eq!(
            encode_mouse_sequence(
                MouseButton::Right,
                MouseEventKind::Up(MouseButton::Right),
                KeyModifiers::SHIFT | KeyModifiers::CONTROL,
                0,
                0,
                true,
            ),
            Some("\x1b[<22;1;1m".to_string())
        );
        assert_eq!(
            encode_mouse_sequence(
                MouseButton::Middle,
                MouseEventKind::Drag(MouseButton::Middle),
                KeyModifiers::ALT,
                2,
                3,
                true,
            ),
            Some("\x1b[<41;3;4M".to_string())
        );
        // X10 fallback: button 0, (1, 1) -> 32+0, 32+1, 32+1 -> ' ', '!', '!'
        assert_eq!(
            encode_mouse_sequence(
                MouseButton::Left,
                MouseEventKind::Down(MouseButton::Left),
                KeyModifiers::NONE,
                0,
                0,
                false,
            ),
            Some("\x1b[M !!".to_string())
        );
        // X10 release uses button 3 -> 32+3 = '#'
        assert_eq!(
            encode_mouse_sequence(
                MouseButton::Right,
                MouseEventKind::Up(MouseButton::Right),
                KeyModifiers::NONE,
                0,
                0,
                false,
            ),
            Some("\x1b[M#!!".to_string())
        );
        // X10 coordinate > 95 is rejected safely.
        assert_eq!(
            encode_mouse_sequence(
                MouseButton::Left,
                MouseEventKind::Down(MouseButton::Left),
                KeyModifiers::NONE,
                95,
                0,
                false,
            ),
            None
        );
    }

    #[test]
    fn resolves_bare_and_annotated_paths_against_cwd() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-path-links-{nanos}"));
        let sub = root.join("src");
        std::fs::create_dir_all(&sub).unwrap();
        let bare = root.join("Cargo.toml");
        let nested = sub.join("main.rs");
        std::fs::write(&bare, "[package]\n").unwrap();
        std::fs::write(&nested, "fn main() {}\n").unwrap();

        assert_eq!(
            resolve_token_against_cwd("Cargo.toml", Some(&root)),
            Some(bare.clone())
        );
        assert_eq!(
            resolve_token_against_cwd("src/main.rs:42:5,", Some(&root)),
            Some(nested.clone())
        );
        assert_eq!(
            resolve_token_against_cwd("src/main.rs#L10-L20)", Some(&root)),
            Some(nested.clone())
        );
        // Non-existent bare token must not resolve.
        assert_eq!(resolve_token_against_cwd("v1.2", Some(&root)), None);
        // Deleted slash-containing path falls back to existing parent directory.
        assert_eq!(
            resolve_token_against_cwd("src/deleted.rs", Some(&root)),
            Some(sub.clone())
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_tmux_versions_and_formats_osc_color_reports() {
        assert_eq!(parse_tmux_version("tmux 3.5a"), Some((3, 5)));
        assert_eq!(parse_tmux_version("tmux next-3.7"), Some((3, 7)));
        assert_eq!(parse_tmux_version("tmux 3.4"), Some((3, 4)));
        assert_eq!(parse_tmux_version("unknown"), None);

        assert_eq!(
            format_osc_color_report(11, "#1a1b26"),
            Some("\x1b]11;rgb:1a1a/1b1b/2626\x07".to_string())
        );
        assert_eq!(
            format_osc_color_report(10, "rgb:ffff/ffff/ffff"),
            Some("\x1b]10;rgb:ffff/ffff/ffff\x07".to_string())
        );
        assert_eq!(
            format_osc_color_report(11, "\x1b]11;rgb:0000/0000/0000\x07"),
            Some("\x1b]11;rgb:0000/0000/0000\x07".to_string())
        );
        assert_eq!(format_osc_color_report(11, "bad\nline"), None);
    }

    #[test]
    fn map_key_to_tmux_name_covers_modifier_combos() {
        let mk = |code, mods| KeyEvent::new(code, mods);
        assert_eq!(
            map_key_to_tmux_name(mk(
                KeyCode::Char('x'),
                KeyModifiers::CONTROL | KeyModifiers::ALT
            )),
            Some("C-M-x".into())
        );
        assert_eq!(
            map_key_to_tmux_name(mk(KeyCode::Backspace, KeyModifiers::ALT)),
            Some("M-BSpace".into())
        );
        assert_eq!(
            map_key_to_tmux_name(mk(KeyCode::Enter, KeyModifiers::ALT)),
            Some("M-Enter".into())
        );
        assert_eq!(
            map_key_to_tmux_name(mk(KeyCode::Up, KeyModifiers::SHIFT)),
            Some("S-Up".into())
        );
        assert_eq!(
            map_key_to_tmux_name(mk(KeyCode::Left, KeyModifiers::ALT)),
            Some("M-Left".into())
        );
        assert_eq!(
            map_key_to_tmux_name(mk(
                KeyCode::Right,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )),
            Some("C-S-Right".into())
        );
        assert_eq!(
            map_key_to_tmux_name(mk(KeyCode::Tab, KeyModifiers::SHIFT)),
            Some("BTab".into())
        );
        assert_eq!(
            map_key_to_tmux_name(mk(KeyCode::F(5), KeyModifiers::CONTROL)),
            Some("C-F5".into())
        );
        assert_eq!(
            map_key_to_tmux_name(mk(KeyCode::Char('a'), KeyModifiers::NONE)),
            None
        );
    }

    #[test]
    fn parse_mouse_flags_line_enables_sgr_mouse_on_windows_alt_screen() {
        assert_eq!(parse_mouse_flags_line("0\t0\t1\n", true), (true, true));
        assert_eq!(parse_mouse_flags_line("0\t0\t0\n", true), (false, false));
        assert_eq!(parse_mouse_flags_line("0\t0\t1\n", false), (false, false));
        assert_eq!(parse_mouse_flags_line("1\t1\t1\n", false), (true, true));
    }

    #[test]
    fn deliver_chat_text_steers_busy_antigravity_and_uses_enter_when_waiting() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("corral_tui_agy_steer_{nanos}"));
        std::fs::create_dir_all(&root).expect("temp dir");
        let backend = seshctl_core::terminal::TmuxBackend::new(root.clone(), "tuiagysteer", None);
        if !backend.available() {
            let _ = std::fs::remove_dir_all(root);
            return;
        }
        let mode = if seshctl_core::runtime::steering_submit_key("antigravity") == "M-m" {
            "queue"
        } else {
            "send-immediately"
        };
        let script = r#"
import sys, tty, termios, os
out, mode = sys.argv[1], sys.argv[2]
rule = "─" * 60
def render(buf):
    sys.stdout.write("\x1b[2J\x1b[H")
    sys.stdout.write("Fake Antigravity\r\n⣾  Running command... 3s\r\n")
    sys.stdout.write(f"{rule}\r\n> {buf}\r\n{rule}\r\nfake │ Gemini 4 Neon │ Medium\r\n")
    sys.stdout.flush()
def submit(buf, alternate):
    steer = alternate if mode == "queue" else not alternate
    kind = "STEERED" if steer else "ENTER"
    with open(out, "a") as fh:
        fh.write(f"{kind}:{buf}\n")
fd = sys.stdin.fileno()
old = termios.tcgetattr(fd)
tty.setraw(fd)
buf, pending = "", ""
render(buf)
try:
    while True:
        data = os.read(fd, 4096).decode("utf-8", "ignore")
        if not data:
            break
        data = (pending + data).replace("\x1b[200~", "").replace("\x1b[201~", "")
        pending = ""
        i = 0
        while i < len(data):
            c = data[i]
            if c == "\x1b":
                if i + 1 >= len(data):
                    pending = c
                    break
                if data[i + 1] == "m" and buf:
                    submit(buf, True)
                    buf = ""
                i += 2
                continue
            if c in ("\r", "\n"):
                if buf:
                    submit(buf, False)
                    buf = ""
            else:
                buf += c
            i += 1
        render(buf)
finally:
    termios.tcsetattr(fd, termios.TCSADRAIN, old)
"#;
        let out = root.join("agy-out.txt");
        let (pane, _) = backend
            .host(
                "antigravity",
                &[
                    "python3".into(),
                    "-u".into(),
                    "-c".into(),
                    script.into(),
                    out.to_string_lossy().into_owned(),
                    mode.into(),
                ],
                Some("/tmp"),
                &std::collections::BTreeMap::new(),
                Some("aaaa1111"),
            )
            .expect("host fake busy antigravity");

        corral_core::control::steering::deliver_chat_text(
            &backend,
            &pane,
            "antigravity",
            "aaaa1111",
            "steer-now",
            true,
            || Some("working".into()),
        )
        .expect("steer delivery");

        let mut recorded = String::new();
        for _ in 0..40 {
            recorded = std::fs::read_to_string(&out).unwrap_or_default();
            if !recorded.trim().is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(recorded.trim(), "STEERED:steer-now");

        // When waiting (answering a question), deliver_chat_text uses Enter.
        std::fs::write(&out, "").unwrap();
        corral_core::control::steering::deliver_chat_text(
            &backend,
            &pane,
            "antigravity",
            "aaaa1111",
            "answer-q",
            true,
            || Some("waiting".into()),
        )
        .expect("waiting delivery");
        recorded.clear();
        for _ in 0..40 {
            recorded = std::fs::read_to_string(&out).unwrap_or_default();
            if !recorded.trim().is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let _ = backend.close(&pane);
        backend.kill_server();
        let _ = std::fs::remove_dir_all(root);
        let expected_waiting = if mode == "queue" {
            "ENTER:answer-q"
        } else {
            "STEERED:answer-q"
        };
        assert_eq!(recorded.trim(), expected_waiting);
    }

    #[test]
    fn resolve_restart_ident_prefers_pane_name_ident_over_full_session_uuid() {
        assert_eq!(
            resolve_restart_ident("corral-pi-54113c27", "01a2470f-0de3-7720-9ea6-709500b523ab"),
            "54113c27"
        );
        assert_eq!(
            resolve_restart_ident(
                "corral-codex-abcdef01",
                "01a20000-0000-7000-8000-000000000001"
            ),
            "abcdef01"
        );
        assert_eq!(
            resolve_restart_ident("custom-pane", "fallback-id"),
            "fallback-id"
        );
    }

    #[test]
    fn plan_tui_new_session_applies_remembered_default_for_builtin_runtimes() {
        let dir = std::env::temp_dir().join(format!(
            "corral-tui-plan-default-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let custom_cfg = dir.join("custom-runtimes.json");
        let defaults = dir.join("model-runtime-defaults.json");
        std::fs::write(&custom_cfg, "{\"version\": 1, \"runtimes\": []}").unwrap();
        corral_core::model_switch::record_runtime_default_to(
            &defaults,
            "antigravity",
            Some("gemini-4-neon"),
            Some("high"),
        );
        corral_core::model_switch::record_runtime_default_to(
            &defaults,
            "claude",
            Some("claude-sonnet-5-5"),
            Some("high"),
        );
        corral_core::model_switch::record_runtime_default_to(
            &defaults,
            "codex",
            Some("gpt-6.2-sol"),
            Some("xhigh"),
        );
        corral_core::model_switch::record_runtime_default_to(
            &defaults,
            "pi",
            Some("openai/gpt-5"),
            Some("max"),
        );
        corral_core::model_switch::record_runtime_default_to(
            &defaults,
            "cursor",
            Some("claude-4-sonnet"),
            None,
        );
        corral_core::model_switch::record_runtime_default_to(
            &defaults,
            "opencode",
            Some("any-model"),
            None,
        );

        let agy = plan_tui_new_session_from(Some(&custom_cfg), Some(&defaults), "antigravity", ".")
            .expect("antigravity plan");
        assert_eq!(agy.base_runtime, "antigravity");
        assert!(
            agy.argv.iter().any(|a| a == "--model"),
            "argv={:?}",
            agy.argv
        );
        assert_eq!(agy.launched_model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(agy.launched_effort.as_deref(), Some("high"));

        let claude = plan_tui_new_session_from(Some(&custom_cfg), Some(&defaults), "claude", ".")
            .expect("claude plan");
        assert!(claude
            .argv
            .windows(2)
            .any(|w| w == ["--model", "claude-sonnet-5-5"]));
        assert!(claude.argv.windows(2).any(|w| w == ["--effort", "high"]));
        assert_eq!(claude.launched_model.as_deref(), Some("claude-sonnet-5-5"));

        let codex = plan_tui_new_session_from(Some(&custom_cfg), Some(&defaults), "codex", ".")
            .expect("codex plan");
        assert!(codex.argv.windows(2).any(|w| w == ["-m", "gpt-6.2-sol"]));
        assert!(codex
            .argv
            .windows(2)
            .any(|w| w == ["-c", "model_reasoning_effort=\"xhigh\""]));

        let pi = plan_tui_new_session_from(Some(&custom_cfg), Some(&defaults), "pi", ".")
            .expect("pi plan");
        assert!(pi.argv.windows(2).any(|w| w == ["--model", "openai/gpt-5"]));
        assert!(pi.argv.windows(2).any(|w| w == ["--thinking", "max"]));

        let cursor = plan_tui_new_session_from(Some(&custom_cfg), Some(&defaults), "cursor", ".")
            .expect("cursor plan");
        assert!(cursor
            .argv
            .windows(2)
            .any(|w| w == ["--model", "claude-4-sonnet"]));

        let oc = plan_tui_new_session_from(Some(&custom_cfg), Some(&defaults), "opencode", ".")
            .expect("opencode plan");
        assert_eq!(oc.launched_model, None);
        assert_eq!(oc.launched_effort, None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_tui_new_session_custom_runtime_preset_overrides_remembered_default() {
        let dir = std::env::temp_dir().join(format!(
            "corral-tui-plan-custom-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let custom_cfg = dir.join("custom-runtimes.json");
        let defaults = dir.join("model-runtime-defaults.json");
        std::fs::write(
            &custom_cfg,
            r#"{
                "version": 1,
                "runtimes": [
                    {
                        "id": "claude-opus",
                        "label": "Claude Opus",
                        "base_runtime": "claude",
                        "model": "claude-opus-4-6",
                        "effort": "low"
                    }
                ]
            }"#,
        )
        .unwrap();
        corral_core::model_switch::record_runtime_default_to(
            &defaults,
            "claude",
            Some("claude-sonnet-5-5"),
            Some("high"),
        );

        let plan =
            plan_tui_new_session_from(Some(&custom_cfg), Some(&defaults), "claude-opus", ".")
                .expect("custom plan");
        assert_eq!(plan.base_runtime, "claude");
        assert!(plan
            .argv
            .windows(2)
            .any(|w| w == ["--model", "claude-opus-4-6"]));
        assert!(plan.argv.windows(2).any(|w| w == ["--effort", "low"]));
        assert!(!plan.argv.iter().any(|a| a == "claude-sonnet-5-5"));
        assert_eq!(plan.launched_model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(plan.launched_effort.as_deref(), Some("low"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
