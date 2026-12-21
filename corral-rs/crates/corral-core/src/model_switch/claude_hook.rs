//! Claude Code reports the actual selection via session-scoped lifecycle hooks.
use crate::{identity, paths::cache_dir};
use serde_json::{json, Value};
use std::{fs, io::Read, path::PathBuf};

fn path(id: &str) -> Option<PathBuf> {
    if !(identity::is_uuid_like(id) || id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit())) {
        return None;
    }
    Some(cache_dir().join("claude-models").join(format!("{id}.json")))
}

pub(crate) fn bind(mut argv: Vec<String>, ident: &str) -> Vec<String> {
    if !cfg!(unix)
        || path(ident).is_none()
        || argv
            .iter()
            .any(|a| a == "--settings" || a.starts_with("--settings="))
    {
        return argv;
    }
    let Some(id) = argv
        .windows(2)
        .find(|p| matches!(p[0].as_str(), "--session-id" | "--resume" | "-r"))
        .map(|p| p[1].clone())
        .filter(|s| identity::is_uuid_like(s))
    else {
        return argv;
    };
    let Some(bin) = std::env::current_exe()
        .ok()
        .map(|p| p.with_file_name("corral"))
        .filter(|p| p.is_file())
    else {
        return argv;
    };
    let exe = bin.to_string_lossy().replace('\'', "'\\''");
    let command = format!("'{exe}' internal claude-model-event {ident} {id}");
    let hook = json!([{"hooks":[{"type":"command","command":command,"timeout":3}]}]);
    let settings = json!({"hooks":{"SessionStart":hook,"PostModelSwitch":hook,"SessionEnd":hook}});
    argv.splice(1..1, ["--settings".into(), settings.to_string()]);
    argv
}

/// Silent, best effort; no transcript or other hook input is persisted.
pub fn receive(ident: &str, id: &str) {
    let (Some(short), Some(full)) = (path(ident), path(id)) else {
        return;
    };
    let Ok(event) = serde_json::from_reader::<_, Value>(std::io::stdin().lock().take(262144))
    else {
        return;
    };
    if event["session_id"] != id || event.get("agent_id").is_some_and(|a| !a.is_null()) {
        return;
    }
    let raw = match event["hook_event_name"].as_str() {
        Some("SessionStart") => event["model"].as_str(),
        Some("PostModelSwitch") => event["to_model"].as_str(),
        Some("SessionEnd") => None,
        _ => return,
    };
    let model = super::validate_switch_value(raw, "model").ok().flatten();
    let raw_effort = event
        .get("to_effort")
        .or_else(|| event.get("effort"))
        .or_else(|| event.get("effort_level"))
        .or_else(|| event.get("effortLevel"))
        .and_then(Value::as_str);
    let effort = super::validate_switch_value(raw_effort, "effort")
        .ok()
        .flatten()
        .map(|e| e.to_ascii_lowercase());
    let data = json!({"session":id,"instance":ident,"model":model,"effort":effort}).to_string();
    for p in [full, short] {
        let _ = identity::atomic_write_private(&p, data.as_bytes());
    }
}

pub(super) fn selection(id: &str) -> Option<(String, Option<String>)> {
    let p = path(id)?;
    let meta = fs::metadata(&p).ok()?;
    if meta.len() > 2048 || meta.modified().ok()?.elapsed().ok()?.as_secs() > 86400 {
        return None;
    }
    let v: Value = serde_json::from_slice(&fs::read(p).ok()?).ok()?;
    if v["session"] != id && v["instance"] != id {
        return None;
    }
    let effort = super::validate_switch_value(v["effort"].as_str(), "effort")
        .ok()
        .flatten()
        .map(|e| e.to_ascii_lowercase());
    Some((
        super::validate_switch_value(v["model"].as_str(), "model").ok()??,
        effort,
    ))
}
