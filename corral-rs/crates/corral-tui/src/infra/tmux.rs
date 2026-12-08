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
    match runtime {
        "claude" => Some("claude".to_string()),
        "codex" => Some("codex".to_string()),
        "opencode" => Some("opencode".to_string()),
        "cursor" => Some(if command_exists("agent") {
            "agent".to_string()
        } else {
            "cursor-agent".to_string()
        }),
        "pi" => Some("pi".to_string()),
        "antigravity" => Some("agy".to_string()),
        "shell" => {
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
        _ => None,
    }
}

fn claude_allows_auto_approve() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if euid != 0 {
            return true;
        }
        std::env::var("IS_SANDBOX").is_ok_and(|v| !v.is_empty())
            || std::env::var("CLAUDE_CODE_BUBBLEWRAP").is_ok_and(|v| !v.is_empty())
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn auto_approve_args(runtime: &str) -> Vec<&'static str> {
    match runtime {
        "claude" if claude_allows_auto_approve() => vec!["--dangerously-skip-permissions"],
        "codex" => vec!["--dangerously-bypass-approvals-and-sandbox"],
        "opencode" => vec!["--auto"],
        "cursor" => vec!["--force", "--trust"],
        "pi" => vec!["--approve"],
        "antigravity" => vec!["--dangerously-skip-permissions"],
        _ => Vec::new(),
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

/// Build launch argv for a fresh hosted session via `seshctl-core` (single source of truth).
pub fn build_create_argv(runtime: &str, cwd: &str) -> Option<Vec<String>> {
    if runtime == "shell" {
        return Some(vec![runtime_executable("shell")?]);
    }
    #[cfg(feature = "embedded-seshctl")]
    {
        let abs_cwd = Path::new(cwd).is_absolute().then_some(cwd);
        let plan = seshctl_core::runtime::build_create_plan(
            runtime,
            abs_cwd,
            &seshctl_core::runtime::CreatePlanOptions {
                auto_approve: true,
                ..Default::default()
            },
        )
        .ok()?;
        Some(plan.argv)
    }
    #[cfg(not(feature = "embedded-seshctl"))]
    {
        let _ = cwd;
        let exe = runtime_executable(runtime)?;
        let mut argv = vec![exe];
        for flag in auto_approve_args(runtime) {
            argv.push(flag.to_string());
        }
        Some(argv)
    }
}

/// Build resume argv for an existing session via `seshctl-core` (single source of truth).
pub fn build_resume_argv(
    runtime: &str,
    session_id: &str,
    session_path: &str,
    cwd: &str,
) -> Option<Vec<String>> {
    #[cfg(feature = "embedded-seshctl")]
    {
        let abs_cwd = Path::new(cwd).is_absolute().then_some(cwd);
        let plan = seshctl_core::runtime::build_resume_plan(
            runtime,
            &seshctl_core::runtime::ResumeSessionMapping {
                id: (!session_id.is_empty()).then_some(session_id),
                path: (!session_path.is_empty()).then_some(session_path),
                cwd: abs_cwd,
            },
            &seshctl_core::runtime::ResumePlanOptions {
                auto_approve: true,
                ..Default::default()
            },
        )
        .ok()?;
        Some(plan.argv)
    }
    #[cfg(not(feature = "embedded-seshctl"))]
    {
        let _ = cwd;
        let exe = runtime_executable(runtime)?;
        let mut argv = vec![exe];
        match runtime {
            "claude" | "cursor" => {
                for flag in auto_approve_args(runtime) {
                    argv.push(flag.to_string());
                }
                argv.push("--resume".to_string());
                argv.push(session_id.to_string());
            }
            "codex" => {
                argv.push("resume".to_string());
                for flag in auto_approve_args(runtime) {
                    argv.push(flag.to_string());
                }
                argv.push(session_id.to_string());
            }
            "opencode" => {
                for flag in auto_approve_args(runtime) {
                    argv.push(flag.to_string());
                }
                argv.push("-s".to_string());
                argv.push(session_id.to_string());
            }
            "pi" => {
                for flag in auto_approve_args(runtime) {
                    argv.push(flag.to_string());
                }
                if !session_path.is_empty() {
                    argv.push("--session".to_string());
                    argv.push(session_path.to_string());
                }
            }
            "antigravity" => {
                for flag in auto_approve_args(runtime) {
                    argv.push(flag.to_string());
                }
                argv.push("--conversation".to_string());
                argv.push(session_id.to_string());
            }
            _ => return None,
        }
        Some(argv)
    }
}

pub fn host_new_session(
    runtime: &str,
    cwd: &str,
    width: u16,
    height: u16,
) -> Option<(String, String)> {
    let argv = build_create_argv(runtime, cwd)?;
    let ident = gen_short_ident();
    spawn_tmux_argv(runtime, &ident, cwd, width, height, &argv)
}

/// Resumes an existing historical session inside a Corral-hosted tmux session using
/// each runtime's native resume flag + Corral's default auto-approve arguments.
pub fn host_resume_session(
    runtime: &str,
    session_id: &str,
    session_path: &str,
    cwd: &str,
    width: u16,
    height: u16,
) -> Option<(String, String)> {
    let argv = match build_resume_argv(runtime, session_id, session_path, cwd) {
        Some(a) => a,
        None => return host_new_session(runtime, cwd, width, height),
    };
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
    Some((format!("{runtime}:{session_id}"), tmux_name))
}

fn opencode_supports_fork(exe: &str) -> bool {
    static CACHE: OnceLock<bool> = OnceLock::new();
    *CACHE.get_or_init(|| {
        let Ok(out) = std::process::Command::new(exe).arg("--help").output() else {
            return false;
        };
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let head = combined.split("SUBCOMMANDS").next().unwrap_or(&combined);
        head.contains("--fork")
    })
}

fn normalize_fork_title(raw: &str) -> String {
    let mut base = raw.trim().to_string();
    for suffix in [" (fork)", " (copy)", "（分叉）", "（副本）"] {
        if let Some(stripped) = base.strip_suffix(suffix) {
            base = stripped.trim_end().to_string();
        }
    }
    if base.is_empty() {
        "Session (fork)".to_string()
    } else {
        format!("{base} (fork)")
    }
}

fn gen_uuid_like() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let pid = std::process::id() as u128;
    let mix = nanos ^ (pid << 64) ^ 0x9e37_79b9_7f4a_7c15_u128;
    format!(
        "{:08x}-{:04x}-4{:03x}-a{:03x}-{:012x}",
        (mix >> 96) as u32,
        ((mix >> 80) & 0xffff) as u16,
        ((mix >> 68) & 0x0fff) as u16,
        ((mix >> 56) & 0x0fff) as u16,
        (mix & 0x0000_ffff_ffff_ffff) as u64
    )
}

fn copy_dir_files(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_p = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_files(&entry.path(), &dst_p)?;
        } else if ty.is_file() {
            std::fs::copy(entry.path(), &dst_p)?;
        }
    }
    Ok(())
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let hex_val = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = hex_val(pair[0])?;
        let lo = hex_val(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn copy_cursor_aux_files(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(
            name_str.as_ref(),
            "store.db" | "store.db-wal" | "store.db-shm"
        ) {
            continue;
        }
        let ty = entry.file_type()?;
        let dst_p = dst.join(&name);
        if ty.is_dir() {
            copy_dir_files(&entry.path(), &dst_p)?;
        } else if ty.is_file() {
            std::fs::copy(entry.path(), &dst_p)?;
        }
    }
    Ok(())
}

/// Clones a Cursor chat directory (`store.db` + `meta.json` + `prompt_history.json`)
/// into a sibling UUID directory, cleanly snapshotting `store.db` via SQLite Backup API
/// (safely folding any live WAL pages without mutating the source), rewriting `store.db`'s
/// hex-encoded `meta` (`agentId`, `name`, `createdAt`), and atomically updating `meta.json`.
pub fn clone_cursor_session(
    source_path: &str,
    source_title: &str,
) -> Result<(String, std::path::PathBuf), String> {
    let src_p = Path::new(source_path);
    let src_dir = if src_p.is_dir() {
        src_p.to_path_buf()
    } else {
        src_p
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| "cursor session path has no parent directory".to_string())?
    };
    if !src_dir.is_dir() {
        return Err(format!(
            "cursor chat directory not found: {}",
            src_dir.display()
        ));
    }
    let parent = src_dir
        .parent()
        .ok_or_else(|| "cursor chat dir has no parent".to_string())?;
    let new_id = gen_uuid_like();
    let dst_dir = parent.join(&new_id);
    if let Err(e) = copy_cursor_aux_files(&src_dir, &dst_dir) {
        let _ = std::fs::remove_dir_all(&dst_dir);
        return Err(format!("failed copying cursor chat files: {e}"));
    }

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let fork_title = normalize_fork_title(source_title);

    // Snapshot `store.db` via SQLite Backup API (safely captures WAL) and rewrite `meta` row `0`
    let src_db = src_dir.join("store.db");
    let dst_db = dst_dir.join("store.db");
    if src_db.is_file() {
        let db_res = (|| -> Result<(), String> {
            let src_conn = rusqlite::Connection::open_with_flags(
                &src_db,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|e| e.to_string())?;
            let _ = src_conn.busy_timeout(Duration::from_secs(5));
            src_conn
                .execute(
                    "VACUUM INTO ?1",
                    rusqlite::params![dst_db.to_string_lossy().as_ref()],
                )
                .map_err(|e| e.to_string())?;
            drop(src_conn);
            let dst_conn = rusqlite::Connection::open(&dst_db).map_err(|e| e.to_string())?;
            if let Ok(hex_val) =
                dst_conn.query_row("SELECT value FROM meta WHERE key = '0'", [], |r| {
                    r.get::<_, String>(0)
                })
            {
                if let Some(decoded) = decode_hex(&hex_val) {
                    if let Ok(mut meta_val) = serde_json::from_slice::<serde_json::Value>(&decoded)
                    {
                        if let Some(obj) = meta_val.as_object_mut() {
                            obj.insert(
                                "agentId".to_string(),
                                serde_json::Value::String(new_id.clone()),
                            );
                            let base_name = obj
                                .get("name")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or(source_title);
                            obj.insert(
                                "name".to_string(),
                                serde_json::Value::String(normalize_fork_title(base_name)),
                            );
                            obj.insert("createdAt".to_string(), serde_json::json!(now_ms));
                            let new_bytes =
                                serde_json::to_vec(&meta_val).map_err(|e| e.to_string())?;
                            let new_hex = encode_hex(&new_bytes);
                            dst_conn
                                .execute(
                                    "UPDATE meta SET value = ?1 WHERE key = '0'",
                                    rusqlite::params![new_hex],
                                )
                                .map_err(|e| e.to_string())?;
                        }
                    }
                }
            }
            Ok(())
        })();
        if let Err(e) = db_res {
            let _ = std::fs::remove_dir_all(&dst_dir);
            return Err(format!("failed cloning cursor store.db: {e}"));
        }
    }

    let meta_path = dst_dir.join("meta.json");
    if meta_path.is_file() {
        let update_res = (|| -> Result<(), String> {
            let raw = std::fs::read_to_string(&meta_path).map_err(|e| e.to_string())?;
            let mut val: serde_json::Value =
                serde_json::from_str(&raw).map_err(|e| e.to_string())?;
            if let Some(obj) = val.as_object_mut() {
                let cur_title = obj
                    .get("title")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&fork_title);
                obj.insert(
                    "title".to_string(),
                    serde_json::Value::String(normalize_fork_title(cur_title)),
                );
                obj.insert("createdAtMs".to_string(), serde_json::json!(now_ms));
                obj.insert("updatedAtMs".to_string(), serde_json::json!(now_ms));
            }
            let tmp = dst_dir.join("meta.json.fork-tmp");
            std::fs::write(
                &tmp,
                serde_json::to_vec_pretty(&val).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            std::fs::rename(&tmp, &meta_path).map_err(|e| e.to_string())?;
            Ok(())
        })();
        if let Err(e) = update_res {
            let _ = std::fs::remove_dir_all(&dst_dir);
            return Err(format!("failed updating cursor fork meta.json: {e}"));
        }
    }

    let ret_path = if dst_db.is_file() { dst_db } else { dst_dir };
    Ok((new_id, ret_path))
}

/// Clones an OpenCode session inside `opencode.db` (v1 `session`/`message`/`part` and/or
/// v2 `session_v2`/`session_message`) with a fresh session ID, remapped message `parentID`
/// references, and ` (fork)` title.
pub fn clone_opencode_session(
    db_path: &str,
    source_id: &str,
    source_title: &str,
) -> Result<String, String> {
    let p = Path::new(db_path);
    if !p.is_file() {
        return Err(format!("opencode.db not found: {db_path}"));
    }
    let mut conn = rusqlite::Connection::open(p).map_err(|e| e.to_string())?;
    let _ = conn.busy_timeout(Duration::from_secs(5));

    let tables: std::collections::HashSet<String> = {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        rows.flatten().collect()
    };

    let new_id = format!("ses_{}", gen_uuid_like().replace('-', ""));
    let fk_suffix: String = new_id.chars().skip(4).take(8).collect();
    let fork_title = normalize_fork_title(source_title);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let mut cloned_any = false;

    let table_cols = |tx: &rusqlite::Transaction<'_>, tbl: &str| -> Vec<String> {
        let Ok(mut st) = tx.prepare(&format!("PRAGMA table_info({tbl})")) else {
            return Vec::new();
        };
        let Ok(rows) = st.query_map([], |r| r.get::<_, String>(1)) else {
            return Vec::new();
        };
        rows.flatten().collect()
    };

    // Clone session / session_v2 row
    for tbl in ["session", "session_v2"] {
        if !tables.contains(tbl) {
            continue;
        }
        let cols = table_cols(&tx, tbl);
        if cols.is_empty() || !cols.iter().any(|c| c == "id") {
            continue;
        }
        let exists: bool = tx
            .query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {tbl} WHERE id = ?1)"),
                rusqlite::params![source_id],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if !exists {
            continue;
        }
        let col_list = cols.join(", ");
        let select_exprs: Vec<String> = cols
            .iter()
            .map(|c| match c.as_str() {
                "id" => "?2".to_string(),
                "title" => "?3".to_string(),
                "parent_id" => "NULL".to_string(),
                "time_created" | "time_updated" | "created_at" | "updated_at" => "?4".to_string(),
                other => other.to_string(),
            })
            .collect();
        let sql = format!(
            "INSERT INTO {tbl} ({col_list}) SELECT {} FROM {tbl} WHERE id = ?1",
            select_exprs.join(", ")
        );
        if tx
            .execute(
                &sql,
                rusqlite::params![source_id, &new_id, &fork_title, now_ms],
            )
            .is_ok()
        {
            cloned_any = true;
        }
    }

    if !cloned_any {
        return Err(format!(
            "opencode session '{source_id}' not found in database"
        ));
    }

    // Clone v2 `session_message` rows
    if tables.contains("session_message") {
        let cols = table_cols(&tx, "session_message");
        if cols.iter().any(|c| c == "id") && cols.iter().any(|c| c == "session_id") {
            let col_list = cols.join(", ");
            let select_exprs: Vec<String> = cols
                .iter()
                .map(|c| match c.as_str() {
                    "id" => "id || '_fk_' || ?3".to_string(),
                    "session_id" => "?2".to_string(),
                    other => other.to_string(),
                })
                .collect();
            let sql = format!(
                "INSERT INTO session_message ({col_list}) SELECT {} FROM session_message WHERE session_id = ?1",
                select_exprs.join(", ")
            );
            let _ = tx.execute(&sql, rusqlite::params![source_id, &new_id, &fk_suffix]);
        }
    }

    // Clone v1 `message` rows and remap `parentID` inside `message.data` JSON
    if tables.contains("message") {
        let mcols = table_cols(&tx, "message");
        if mcols.iter().any(|c| c == "id") && mcols.iter().any(|c| c == "session_id") {
            let orig_ids: std::collections::HashSet<String> = {
                let mut st = tx
                    .prepare("SELECT id FROM message WHERE session_id = ?1")
                    .map_err(|e| e.to_string())?;
                let rows = st
                    .query_map(rusqlite::params![source_id], |r| r.get::<_, String>(0))
                    .map_err(|e| e.to_string())?;
                rows.flatten().collect()
            };
            let col_list = mcols.join(", ");
            let select_exprs: Vec<String> = mcols
                .iter()
                .map(|c| match c.as_str() {
                    "id" => "id || '_fk_' || ?3".to_string(),
                    "session_id" => "?2".to_string(),
                    other => other.to_string(),
                })
                .collect();
            let sql = format!(
                "INSERT INTO message ({col_list}) SELECT {} FROM message WHERE session_id = ?1",
                select_exprs.join(", ")
            );
            let _ = tx.execute(&sql, rusqlite::params![source_id, &new_id, &fk_suffix]);

            if mcols.iter().any(|c| c == "data") && !orig_ids.is_empty() {
                let mut updates: Vec<(String, String)> = Vec::new();
                {
                    let mut st = tx
                        .prepare("SELECT id, data FROM message WHERE session_id = ?1")
                        .map_err(|e| e.to_string())?;
                    let rows = st
                        .query_map(rusqlite::params![&new_id], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                        })
                        .map_err(|e| e.to_string())?;
                    for (mid, raw_data) in rows.flatten() {
                        if let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&raw_data) {
                            if let Some(obj) = val.as_object_mut() {
                                if let Some(pid) = obj.get("parentID").and_then(|v| v.as_str()) {
                                    if orig_ids.contains(pid) {
                                        let remapped = format!("{pid}_fk_{fk_suffix}");
                                        obj.insert(
                                            "parentID".to_string(),
                                            serde_json::Value::String(remapped),
                                        );
                                        if let Ok(serialized) = serde_json::to_string(&val) {
                                            updates.push((mid, serialized));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                for (mid, new_data) in updates {
                    let _ = tx.execute(
                        "UPDATE message SET data = ?1 WHERE id = ?2",
                        rusqlite::params![new_data, mid],
                    );
                }
            }
        }
    }
    if tables.contains("part") {
        let pcols = table_cols(&tx, "part");
        if pcols.iter().any(|c| c == "id") && pcols.iter().any(|c| c == "session_id") {
            let col_list = pcols.join(", ");
            let select_exprs: Vec<String> = pcols
                .iter()
                .map(|c| match c.as_str() {
                    "id" => "id || '_fk_' || ?3".to_string(),
                    "session_id" => "?2".to_string(),
                    "message_id" => "message_id || '_fk_' || ?3".to_string(),
                    other => other.to_string(),
                })
                .collect();
            let sql = format!(
                "INSERT INTO part ({col_list}) SELECT {} FROM part WHERE session_id = ?1",
                select_exprs.join(", ")
            );
            let _ = tx.execute(&sql, rusqlite::params![source_id, &new_id, &fk_suffix]);
        }
    }

    tx.commit().map_err(|e| e.to_string())?;
    Ok(new_id)
}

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
    match source_runtime {
        "claude" => {
            let mut argv = vec![exe];
            for flag in auto_approve_args("claude") {
                argv.push(flag.to_string());
            }
            argv.push("--resume".to_string());
            argv.push(source_id.to_string());
            argv.push("--fork-session".to_string());
            let ident = gen_short_ident();
            spawn_tmux_argv("claude", &ident, cwd, width, height, &argv)
                .ok_or_else(|| "failed to start claude --fork-session".to_string())
        }
        "codex" => {
            let mut argv = vec![exe, "fork".to_string()];
            for flag in auto_approve_args("codex") {
                argv.push(flag.to_string());
            }
            argv.push(source_id.to_string());
            let ident = gen_short_ident();
            spawn_tmux_argv("codex", &ident, cwd, width, height, &argv)
                .ok_or_else(|| "failed to start codex fork".to_string())
        }
        "pi" => {
            if source_path.trim().is_empty() || !Path::new(source_path).is_file() {
                return Err("pi session has no history file to fork".to_string());
            }
            let mut argv = vec![exe];
            for flag in auto_approve_args("pi") {
                argv.push(flag.to_string());
            }
            argv.push("--fork".to_string());
            argv.push(source_path.to_string());
            let ident = gen_short_ident();
            spawn_tmux_argv("pi", &ident, cwd, width, height, &argv)
                .ok_or_else(|| "failed to start pi --fork".to_string())
        }
        "opencode" => {
            if opencode_supports_fork(&exe) {
                let mut argv = vec![exe];
                for flag in auto_approve_args("opencode") {
                    argv.push(flag.to_string());
                }
                argv.push("-s".to_string());
                argv.push(source_id.to_string());
                argv.push("--fork".to_string());
                let ident = gen_short_ident();
                spawn_tmux_argv("opencode", &ident, cwd, width, height, &argv)
                    .ok_or_else(|| "failed to start opencode --fork".to_string())
            } else {
                let new_id = clone_opencode_session(source_path, source_id, source_title)?;
                host_resume_session("opencode", &new_id, source_path, cwd, width, height)
                    .ok_or_else(|| "failed to resume cloned opencode session".to_string())
            }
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
    let exe = runtime_executable(target_runtime)?;
    let mut argv = vec![exe];
    let pkg_dir = package_path
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    match target_runtime {
        "claude" => {
            if !pkg_dir.is_empty() {
                argv.push("--add-dir".to_string());
                argv.push(pkg_dir);
            }
            for flag in auto_approve_args(target_runtime) {
                argv.push(flag.to_string());
            }
            argv.push(inline_prompt.to_string());
        }
        "codex" | "cursor" => {
            for flag in auto_approve_args(target_runtime) {
                argv.push(flag.to_string());
            }
            if !pkg_dir.is_empty() {
                argv.push("--add-dir".to_string());
                argv.push(pkg_dir);
            }
            argv.push(inline_prompt.to_string());
        }
        "opencode" => {
            for flag in auto_approve_args(target_runtime) {
                argv.push(flag.to_string());
            }
            argv.push("--prompt".to_string());
            argv.push(inline_prompt.to_string());
        }
        "antigravity" => {
            // Antigravity must NOT receive --add-dir (it pollutes workspace_uris)
            for flag in auto_approve_args(target_runtime) {
                argv.push(flag.to_string());
            }
            argv.push("-i".to_string());
            argv.push(inline_prompt.to_string());
        }
        "pi" => {
            for flag in auto_approve_args(target_runtime) {
                argv.push(flag.to_string());
            }
            argv.push(inline_prompt.to_string());
        }
        _ => return None,
    }
    let ident = gen_short_ident();
    spawn_tmux_argv(target_runtime, &ident, cwd, width, height, &argv)
}

pub fn kill_session(tmux_name: &str) {
    close_channel(tmux_name);
    let _ = tmux_cmd().args(["kill-session", "-t", tmux_name]).output();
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
    fn clone_cursor_session_snapshots_store_db_and_rewrites_hex_meta_and_meta_json() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-cursor-clone-{nanos}"));
        let src_dir = root.join("816f7a16-1f74-4973-9b3e-17d0259d846b");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src_db = src_dir.join("store.db");
        {
            let conn = rusqlite::Connection::open(&src_db).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);
                 CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);",
            )
            .unwrap();
            let orig_meta = serde_json::json!({
                "agentId": "816f7a16-1f74-4973-9b3e-17d0259d846b",
                "name": "Fix login bug",
                "createdAt": 1000
            });
            let hex = encode_hex(&serde_json::to_vec(&orig_meta).unwrap());
            conn.execute(
                "INSERT INTO meta (key, value) VALUES ('0', ?1)",
                rusqlite::params![hex],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO blobs (id, data) VALUES ('b1', X'deadbeef')",
                [],
            )
            .unwrap();
        }
        std::fs::write(
            src_dir.join("meta.json"),
            r#"{"schemaVersion":1,"title":"Fix login bug","cwd":"/tmp/demo"}"#,
        )
        .unwrap();

        let (new_id, cloned_db) =
            clone_cursor_session(src_db.to_str().unwrap(), "Fix login bug").unwrap();
        assert_ne!(new_id, "816f7a16-1f74-4973-9b3e-17d0259d846b");
        assert!(cloned_db.is_file());

        // Verify cloned store.db hex meta has new agentId + (fork) name + blobs preserved
        let cconn = rusqlite::Connection::open(&cloned_db).unwrap();
        let new_hex: String = cconn
            .query_row("SELECT value FROM meta WHERE key = '0'", [], |r| r.get(0))
            .unwrap();
        let parsed: serde_json::Value =
            serde_json::from_slice(&decode_hex(&new_hex).unwrap()).unwrap();
        assert_eq!(parsed["agentId"].as_str(), Some(new_id.as_str()));
        assert_eq!(parsed["name"].as_str(), Some("Fix login bug (fork)"));
        let blob_count: i64 = cconn
            .query_row("SELECT COUNT(*) FROM blobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(blob_count, 1);

        // Verify cloned meta.json title updated and source untouched
        let meta_val: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(cloned_db.parent().unwrap().join("meta.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(meta_val["title"].as_str(), Some("Fix login bug (fork)"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clone_opencode_session_clones_rows_and_remaps_message_parent_id() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!("corral-opencode-clone-{nanos}.db"));
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE session (
                    id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT,
                    slug TEXT, directory TEXT, title TEXT,
                    time_created INTEGER, time_updated INTEGER
                 );
                 CREATE TABLE message (
                    id TEXT PRIMARY KEY, session_id TEXT,
                    time_created INTEGER, time_updated INTEGER, data TEXT
                 );
                 CREATE TABLE part (
                    id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT,
                    time_created INTEGER, time_updated INTEGER, data TEXT
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session VALUES ('ses_orig', 'p1', NULL, 'lucky', '/tmp', 'Orig Title', 100, 200)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message VALUES ('msg_1', 'ses_orig', 100, 100, '{\"role\":\"user\"}')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message VALUES ('msg_2', 'ses_orig', 101, 101, '{\"role\":\"assistant\",\"parentID\":\"msg_1\"}')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO part VALUES ('prt_1', 'msg_2', 'ses_orig', 101, 101, '{\"type\":\"text\"}')",
                [],
            )
            .unwrap();
        }

        let new_id =
            clone_opencode_session(db_path.to_str().unwrap(), "ses_orig", "Orig Title").unwrap();
        assert!(new_id.starts_with("ses_"));
        assert_ne!(new_id, "ses_orig");

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let title: String = conn
            .query_row(
                "SELECT title FROM session WHERE id = ?1",
                rusqlite::params![&new_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(title, "Orig Title (fork)");

        let suffix: String = new_id.chars().skip(4).take(8).collect();
        let expected_m1 = format!("msg_1_fk_{suffix}");
        let expected_m2 = format!("msg_2_fk_{suffix}");
        let m2_data: String = conn
            .query_row(
                "SELECT data FROM message WHERE id = ?1",
                rusqlite::params![&expected_m2],
                |r| r.get(0),
            )
            .unwrap();
        let m2_json: serde_json::Value = serde_json::from_str(&m2_data).unwrap();
        assert_eq!(m2_json["parentID"].as_str(), Some(expected_m1.as_str()));

        let part_mid: String = conn
            .query_row(
                "SELECT message_id FROM part WHERE session_id = ?1",
                rusqlite::params![&new_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(part_mid, expected_m2);

        let _ = std::fs::remove_file(&db_path);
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
}
