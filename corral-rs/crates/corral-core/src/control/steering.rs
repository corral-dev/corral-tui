//! Delivery policy shared by chat input and explicit run steering.
use seshctl_core::{
    errors::ControlError,
    runtime::{steering_submit_key, SUBMIT_KEY_ENTER},
    terminal::TmuxBackend,
};
use std::{process::Command, time::Duration};

#[derive(Debug, PartialEq)]
enum Route {
    Prompt,
    Promote,
    Terminal,
}

fn route(runtime: &str) -> Route {
    match runtime {
        "opencode" => Route::Prompt,
        "cursor" => Route::Promote,
        _ => Route::Terminal,
    }
}

fn is_valid_opencode_id(id: &str) -> bool {
    id.starts_with("ses_")
        && id.len() > 4
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Submit key for chat-mode text delivery.
///
/// Client chat sends always steer into a running turn, never park as a
/// follow-up (owner ruling 2026-09-11, Antigravity correction 2026-11-18;
/// TUI parity 2026-12-21). Antigravity's default `queuedMessages = "queue"`
/// turns a mid-turn `Enter` into a queued follow-up, so it submits with the
/// runtime's steering key (`M-m`), which also submits normally when idle.
/// Only a `waiting` session (the agent asked a question) keeps `Enter`.
/// `attention` is resolved lazily so Enter-steering runtimes pay nothing.
pub fn input_submit_key(runtime: &str, attention: impl FnOnce() -> Option<String>) -> &'static str {
    choose_input_submit_key(steering_submit_key(runtime), attention)
}

pub fn choose_input_submit_key(
    steering_key: &'static str,
    attention: impl FnOnce() -> Option<String>,
) -> &'static str {
    if steering_key == SUBMIT_KEY_ENTER {
        return steering_key;
    }
    if attention().as_deref() == Some("waiting") {
        return SUBMIT_KEY_ENTER;
    }
    steering_key
}

/// Unified chat-mode text delivery shared by `corral-remote` and `corral-tui`.
///
/// - When `!submit`, inserts text without submitting.
/// - Only queries `attention` lazily for runtimes that need it
///   (`opencode`, `cursor`, `antigravity`, or any runtime whose steering key is not `Enter`).
/// - When `attention == Some("working")`:
///   - `opencode` (with valid `ses_*` ID): sends `/api/session/{id}/prompt` with `delivery: "steer"`.
///   - `cursor`: submits then sends a promote `Enter`.
///   - All other runtimes (and provisional OpenCode sessions): calls `backend.steer_text_verified`.
/// - Otherwise submits with [`choose_input_submit_key`] so Antigravity in default `queue` mode
///   still uses `M-m` even when attention lags behind turn start, while `waiting` keeps `Enter`.
pub fn deliver_chat_text(
    backend: &TmuxBackend,
    pane: &str,
    runtime: &str,
    session_id: &str,
    text: &str,
    submit: bool,
    attention: impl FnOnce() -> Option<String>,
) -> Result<(), ControlError> {
    if !submit {
        return backend.submit_text_verified_with_key(pane, text, runtime, false, SUBMIT_KEY_ENTER);
    }
    let normalized = crate::chat_projection::normalize_chat_line_endings(text);
    let text = normalized.as_ref();
    let steering_key = steering_submit_key(runtime);
    let att = if matches!(runtime, "opencode" | "cursor" | "antigravity")
        || steering_key != SUBMIT_KEY_ENTER
    {
        attention()
    } else {
        None
    };
    if att.as_deref() == Some("working") {
        if runtime == "opencode" && !is_valid_opencode_id(session_id) {
            return backend.steer_text_verified(pane, text, runtime);
        }
        return steer(backend, pane, runtime, session_id, text);
    }
    let submit_key = choose_input_submit_key(steering_key, || att);
    backend.submit_text_verified_with_key(pane, text, runtime, true, submit_key)
}

/// Returns runtime-specific tmux interrupt key sequence from `seshctl-core`.
/// - `opencode`: `["Escape", "Escape"]`
/// - `cursor`: `["C-c"]`
/// - `claude`, `codex`, `pi`, `antigravity`: `["Escape"]`
pub fn interrupt_keys_for_runtime(runtime: &str) -> Vec<String> {
    if let Ok(profile) = seshctl_core::runtime::default_registry().get(runtime) {
        if !profile.interrupt_keys.is_empty() {
            return profile.interrupt_keys.clone();
        }
    }
    match runtime {
        "opencode" => vec!["Escape".to_string(), "Escape".to_string()],
        "cursor" => vec!["C-c".to_string()],
        _ => vec!["Escape".to_string()],
    }
}

/// Sends the runtime-appropriate interrupt sequence to a hosted tmux pane.
pub fn interrupt_hosted_session(tmux_name: &str, runtime: &str) -> Result<(), String> {
    let keys = interrupt_keys_for_runtime(runtime);
    let backend = crate::control::bound_asc_backend(tmux_name);
    backend.interrupt(tmux_name, &keys).map_err(|e| e.message)
}

/// Only for active turns. Never replay a possibly accepted message via another route.
pub fn steer(
    backend: &TmuxBackend,
    pane: &str,
    runtime: &str,
    id: &str,
    text: &str,
) -> Result<(), ControlError> {
    match route(runtime) {
        Route::Prompt => opencode_prompt(id, text),
        Route::Promote => {
            backend.submit_text_verified(pane, text, runtime, true)?;
            std::thread::sleep(Duration::from_millis(50));
            backend.send_keys(pane, &["Enter"]).map_err(|_| {
                ControlError::uncertain_delivery(
                    "Cursor accepted the message but promotion was not confirmed.",
                )
            })
        }
        Route::Terminal => backend.steer_text_verified(pane, text, runtime),
    }
}

fn admitted(raw: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .is_some_and(|v| {
            v.pointer("/data/id")
                .and_then(|x| x.as_str())
                .is_some_and(|id| !id.trim().is_empty())
        })
}

fn opencode_prompt(id: &str, text: &str) -> Result<(), ControlError> {
    if !is_valid_opencode_id(id) {
        return Err(ControlError::unavailable(
            "Missing native OpenCode session ID.",
        ));
    }
    let mut cmd = Command::new("opencode");
    crate::shell_env::apply_to_command(&mut cmd);
    let body = serde_json::json!({"text": text, "delivery": "steer"}).to_string();
    cmd.args([
        "api",
        "POST",
        &format!("/api/session/{id}/prompt"),
        "-d",
        &body,
    ]);
    match crate::shell_env::run_with_timeout(cmd, Duration::from_secs(20)) {
        Some(raw) if admitted(&raw) => Ok(()),
        _ => Err(ControlError::uncertain_delivery(
            "OpenCode did not confirm steering. Check the session before retrying.",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn active_turn_routes() {
        assert_eq!(route("opencode"), Route::Prompt);
        assert_eq!(route("cursor"), Route::Promote);
        for rt in ["claude", "codex", "pi", "antigravity"] {
            assert_eq!(route(rt), Route::Terminal);
        }
    }
    #[test]
    fn requires_prompt_admission() {
        assert!(admitted(r#"{"data":{"id":"msg_1"}}"#));
        for raw in ["", "{}", r#"{"data":{"id":""}}"#, r#"{"error":"offline"}"#] {
            assert!(!admitted(raw));
        }
        assert!(opencode_prompt("ses_a/other", "probe").is_err());
    }
    #[test]
    fn input_submit_key_policy_covers_all_six_runtimes() {
        for attention in [Some("working"), Some("none"), Some("unread"), None] {
            assert_eq!(
                choose_input_submit_key("M-m", || attention.map(str::to_string)),
                "M-m",
                "attention {attention:?}"
            );
        }
        assert_eq!(
            choose_input_submit_key("M-m", || Some("waiting".into())),
            "Enter"
        );
        assert_eq!(
            choose_input_submit_key("Enter", || panic!("attention must stay lazy")),
            "Enter"
        );
        for rt in ["claude", "codex", "opencode", "cursor", "pi"] {
            assert_eq!(
                input_submit_key(rt, || panic!("attention must stay lazy for {rt}")),
                "Enter"
            );
        }
        assert_eq!(
            input_submit_key("antigravity", || Some("working".into())),
            steering_submit_key("antigravity")
        );
    }

    #[test]
    fn interrupt_keys_cover_all_six_active_runtimes() {
        assert_eq!(
            interrupt_keys_for_runtime("opencode"),
            vec!["Escape", "Escape"]
        );
        assert_eq!(interrupt_keys_for_runtime("cursor"), vec!["C-c"]);
        for rt in ["claude", "codex", "pi", "antigravity"] {
            assert_eq!(interrupt_keys_for_runtime(rt), vec!["Escape"], "{rt}");
        }
    }
}
