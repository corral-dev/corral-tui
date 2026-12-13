//! Delivery policy shared by chat input and explicit run steering.
use seshctl_core::{errors::ControlError, terminal::TmuxBackend};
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
    if !id.starts_with("ses_")
        || id.len() <= 4
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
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
}
