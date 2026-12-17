//! Helper functions for `corral-remote` RPCs:
//! - Active runtime allowlist (filtering dormant `kimi`)
//! - `~/.cache/corral/titles.json` mtime-cached title merging
//! - Rich message assembly (`user_message`, `assistant_message`, `thinking`, `tool_call`, `tool_result`)
//! - Runtime-specific interrupt key resolution via `seshctl-core`
//! - Model catalog, workspace files, skills, media read, upload staging, and export helpers.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

/// Permanent Corral product boundary: only these 6 active runtimes are exposed.
/// Dormant `kimi` is strictly filtered out of user-visible lists and creation entrypoints.
pub const ACTIVE_RUNTIMES: &[&str] =
    &["claude", "codex", "cursor", "opencode", "pi", "antigravity"];

pub fn is_active_runtime(rt: &str) -> bool {
    ACTIVE_RUNTIMES.contains(&rt)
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

// ---------------------------------------------------------------------------
// `~/.cache/corral/titles.json` mtime-cached loader
// ---------------------------------------------------------------------------

#[derive(Default)]
struct TitlesCache {
    mtime_secs: u64,
    len: u64,
    map: HashMap<String, String>,
}

static TITLES_CACHE: OnceLock<Mutex<TitlesCache>> = OnceLock::new();

pub fn titles_json_path() -> PathBuf {
    corral_core::paths::cache_dir().join("titles.json")
}

/// Loads `titles.json` from a specific path (useful for unit tests and production).
pub fn load_titles_from(path: &Path) -> HashMap<String, String> {
    corral_core::snapshot::load_titles(path)
}

/// Returns cached generated titles from `~/.cache/corral/titles.json`, refreshing
/// automatically whenever the file's mtime or size changes.
pub fn load_cached_titles() -> HashMap<String, String> {
    let path = titles_json_path();
    let meta = match fs::metadata(&path) {
        Ok(m) => m,
        Err(_) => return HashMap::new(),
    };
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let len = meta.len();

    let cell = TITLES_CACHE.get_or_init(|| Mutex::new(TitlesCache::default()));
    if let Ok(mut guard) = cell.lock() {
        if guard.mtime_secs == mtime_secs && guard.len == len && !guard.map.is_empty() {
            return guard.map.clone();
        }
        let fresh = load_titles_from(&path);
        guard.mtime_secs = mtime_secs;
        guard.len = len;
        guard.map = fresh.clone();
        return fresh;
    }
    load_titles_from(&path)
}

/// Normalizes a title to a clean single line (no embedded `\n` / `\r`, collapsed whitespace).
pub fn normalize_single_line_title(raw: &str) -> String {
    let joined: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.trim().to_string()
}

/// Picks the best display title for a session:
/// 1. Generated title from `titles.json` (if present)
/// 2. `native_title` (if non-empty)
/// 3. Normalized single-line `fallback_title`
pub fn resolve_session_title(
    key: &str,
    titles_map: &HashMap<String, String>,
    native_title: Option<&str>,
    fallback_title: &str,
) -> String {
    if let Some(gen) = titles_map.get(key) {
        if !gen.is_empty() {
            return gen.clone();
        }
    }
    if let Some(nat) = native_title {
        let clean = normalize_single_line_title(nat);
        if !clean.is_empty() {
            return clean;
        }
    }
    normalize_single_line_title(fallback_title)
}

// ---------------------------------------------------------------------------
// Rich Message Projection (`seshkit.activity/v1` parity with legacy richmsg.py)
// ---------------------------------------------------------------------------

pub use corral_core::chat_projection::extract_question_meta;
use corral_core::chat_projection::{self, ProjectedMessage, ProjectedTool};

trait RichMessageWire {
    fn to_wire(&self, include_bodies: bool) -> Value;
}

impl RichMessageWire for ProjectedTool {
    fn to_wire(&self, include_bodies: bool) -> Value {
        let has_detail = !self.detail.is_empty() || !self.output.is_empty();
        let mut obj = json!({
            "id": self.id,
            "name": self.name,
            "kind": self.kind,
            "summary": self.summary,
            "has_detail": has_detail,
        });
        if self.kind == "question" {
            obj["status"] = json!(self.status);
            if !self.options.is_empty() {
                obj["options"] = json!(self.options);
            }
            if !self.questions.is_empty() {
                obj["questions"] = json!(self.questions);
            }
            if !self.detail.is_empty() {
                obj["detail"] = json!(self.detail);
            }
        }
        if include_bodies {
            if !self.detail.is_empty() {
                obj["detail"] = json!(self.detail);
            }
            if !self.output.is_empty() {
                obj["output"] = json!(self.output);
            }
            if !self.questions_meta.is_empty() {
                obj["questions_meta"] = json!(self.questions_meta);
            }
        }
        obj
    }
}

impl RichMessageWire for ProjectedMessage {
    fn to_wire(&self, include_bodies: bool) -> Value {
        let mut obj = json!({
            "seq": self.seq,
            "role": self.role,
        });
        if !self.text.is_empty() {
            obj["text"] = json!(self.text);
        }
        if let Some(ts) = self.ts {
            obj["ts"] = json!(ts);
        }
        if !self.tools.is_empty() {
            const MAX_WIRE_TOOLS: usize = 32;
            if !include_bodies && self.tools.len() > MAX_WIRE_TOOLS {
                let head = MAX_WIRE_TOOLS - 8;
                let total = self.tools.len();
                let mut tools: Vec<Value> = Vec::with_capacity(MAX_WIRE_TOOLS);
                for t in &self.tools[..head] {
                    tools.push(t.to_wire(false));
                }
                for t in &self.tools[total - 8..] {
                    tools.push(t.to_wire(false));
                }
                obj["tools"] = json!(tools);
                obj["tools_truncated"] = json!(total - MAX_WIRE_TOOLS);
            } else {
                let tools: Vec<Value> = self
                    .tools
                    .iter()
                    .map(|t| t.to_wire(include_bodies))
                    .collect();
                obj["tools"] = json!(tools);
            }
        }
        obj
    }
}

/// Projects `seshkit.activity/v1` JSON events into Apple `RichMessage` wire objects
/// with 1-to-1 parity to legacy `richmsg.py::_feed_typed_event`.
pub fn project_activity_events(
    runtime: &str,
    events: &[Value],
    include_tool_bodies: bool,
) -> Vec<Value> {
    chat_projection::project_activity(runtime, events, chat_projection::MAX_OUTPUT_CHARS)
        .into_iter()
        .map(|m| m.to_wire(include_tool_bodies))
        .collect()
}

/// Loads rich messages for a session via `seshkit_core::activity::read_activity`
/// (with fallback to `seshkit_core::transcript::load_events`).
/// Returns `(messages, revision)`.
pub fn load_session_rich_messages(
    info: &seshkit_core::models::SessionInfo,
    include_tool_bodies: bool,
) -> Result<(Vec<Value>, String), String> {
    if let Ok(snap) =
        seshkit_core::activity::read_activity(&info.source, &info.id, Path::new(&info.path))
    {
        if let Ok(val) = serde_json::to_value(&snap) {
            let revision = val
                .get("revision")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let events = val
                .get("events")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            return Ok((
                project_activity_events(&info.source, events, include_tool_bodies),
                revision,
            ));
        }
    }
    let events = seshkit_core::transcript::load_events(info).map_err(|e| e.message)?;
    Ok((
        assemble_rich_messages(&events, include_tool_bodies),
        String::new(),
    ))
}

/// Fallback converter from `seshkit_core::transcript::TranscriptEvent` to Apple `RichMessage`.
/// Kept for unit tests and non-activity runtimes; never turns `thinking` into fake tool cards
/// and never merges assistant reply text backwards onto a previous message's tools.
pub fn assemble_rich_messages(
    events: &[seshkit_core::transcript::TranscriptEvent],
    include_tool_bodies: bool,
) -> Vec<Value> {
    chat_projection::project_transcript(events)
        .into_iter()
        .map(|m| m.to_wire(include_tool_bodies))
        .collect()
}

// ---------------------------------------------------------------------------
// Model catalog, workspace files, skills, media, uploads
// ---------------------------------------------------------------------------

pub fn load_models_for_runtime(runtime: &str) -> Value {
    let path = corral_core::paths::cache_dir().join("model_catalog.json");
    let Ok(bytes) = fs::read(&path) else {
        return json!({
            "can_switch_model": false,
            "can_switch_effort": false,
            "models": [],
        });
    };
    let Ok(root) = serde_json::from_slice::<Value>(&bytes) else {
        return json!({
            "can_switch_model": false,
            "can_switch_effort": false,
            "models": [],
        });
    };
    let models = root
        .get(runtime)
        .and_then(|r| r.get("models"))
        .cloned()
        .unwrap_or_else(|| json!([]));
    json!({
        "can_switch_model": false,
        "can_switch_effort": false,
        "models": models,
    })
}

pub fn list_workspace_files(cwd: &str, query: &str, limit: usize) -> Vec<Value> {
    let root = Path::new(cwd);
    if !root.is_dir() {
        return Vec::new();
    }
    let q_lower = query.trim().to_lowercase();
    let cap = limit.clamp(1, 200);
    let mut results = Vec::new();
    let skip_dirs = [
        ".git",
        "node_modules",
        "target",
        ".build",
        ".derivedData",
        ".venv",
        "__pycache__",
        "dist",
        "build",
    ];

    fn walk(
        root: &Path,
        dir: &Path,
        depth: usize,
        q_lower: &str,
        skip_dirs: &[&str],
        cap: usize,
        out: &mut Vec<Value>,
    ) {
        if depth > 4 || out.len() >= cap {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if out.len() >= cap {
                break;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') && name != ".env.example" {
                continue;
            }
            if path.is_dir() {
                if skip_dirs
                    .iter()
                    .any(|s| name == *s || name.starts_with(".derivedData"))
                {
                    continue;
                }
                walk(root, &path, depth + 1, q_lower, skip_dirs, cap, out);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .to_string();
                if q_lower.is_empty() || rel.to_lowercase().contains(q_lower) {
                    out.push(json!({
                        "path": rel,
                        "name": name,
                    }));
                }
            }
        }
    }

    walk(root, root, 0, &q_lower, &skip_dirs, cap, &mut results);
    results
}

pub fn list_session_skills(cwd: &str) -> Vec<Value> {
    let home = corral_core::paths::home_dir();
    let dirs = [
        home.join(".config").join("agentsync").join("skills"),
        home.join(".claude").join("skills"),
        PathBuf::from(cwd).join(".claude").join("skills"),
    ];
    let mut seen = std::collections::HashSet::new();
    let mut skills = Vec::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let skill_md = path.join("SKILL.md");
            if !skill_md.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if !seen.insert(name.clone()) {
                continue;
            }
            let desc = fs::read_to_string(&skill_md)
                .ok()
                .and_then(|content| {
                    content.lines().find_map(|l| {
                        l.strip_prefix("description:")
                            .map(|s| s.trim().trim_matches('"').to_string())
                    })
                })
                .unwrap_or_default();
            skills.push(json!({
                "name": name,
                "description": desc,
                "path": skill_md.display().to_string(),
            }));
        }
    }
    skills.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or("")
            .cmp(b["name"].as_str().unwrap_or(""))
    });
    skills
}

pub fn stage_uploaded_file(filename: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    let dir = corral_core::paths::cache_dir()
        .join("remote")
        .join("uploads");
    fs::create_dir_all(&dir).map_err(|e| format!("failed creating upload dir: {e}"))?;
    let safe_name: String = Path::new(filename)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("upload.bin")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    write_unique_upload(&dir, ts, &safe_name, bytes)
}

fn write_unique_upload(
    dir: &std::path::Path,
    ts: u128,
    name: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    use std::io::Write;
    for suffix in 0..1024 {
        let dest = if suffix == 0 {
            dir.join(format!("{ts}-{name}"))
        } else {
            dir.join(format!("{ts}-{suffix}-{name}"))
        };
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("failed creating upload file: {e}")),
        };
        file.write_all(bytes)
            .map_err(|e| format!("failed writing upload file: {e}"))?;
        return Ok(dest);
    }
    Err("too many concurrent uploads".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_uploads_never_replace_an_earlier_path() {
        let dir = std::env::temp_dir().join(format!("corral-upload-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let a = write_unique_upload(&dir, 1, "image.jpg", b"first").unwrap();
        let b = write_unique_upload(&dir, 1, "image.jpg", b"second").unwrap();
        assert_ne!(a, b);
        assert_eq!(fs::read(a).unwrap(), b"first");
        assert_eq!(fs::read(b).unwrap(), b"second");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wire_projection_caps_tools_and_emits_tools_truncated() {
        let tools: Vec<ProjectedTool> = (0..40)
            .map(|i| ProjectedTool {
                id: format!("t-{i}"),
                name: "Bash".into(),
                kind: "command".into(),
                summary: format!("cmd {i}"),
                detail: format!("detail {i}"),
                status: "ok".into(),
                output: format!("out {i}"),
                options: Vec::new(),
                questions: Vec::new(),
                questions_meta: Vec::new(),
            })
            .collect();
        let msg = ProjectedMessage {
            seq: 1,
            role: "assistant",
            text: "done".into(),
            ts: Some(1.0),
            tools,
        };
        let slim = msg.to_wire(false);
        assert_eq!(slim["tools"].as_array().unwrap().len(), 32);
        assert_eq!(slim["tools_truncated"], 8);
        assert_eq!(slim["tools"][0]["id"], "t-0");
        assert_eq!(slim["tools"][23]["id"], "t-23");
        assert_eq!(slim["tools"][24]["id"], "t-32");
        assert_eq!(slim["tools"][31]["id"], "t-39");

        let full = msg.to_wire(true);
        assert_eq!(full["tools"].as_array().unwrap().len(), 40);
        assert!(full.get("tools_truncated").is_none());
    }

    #[test]
    fn active_runtime_filter_excludes_dormant_kimi() {
        for rt in ["claude", "codex", "cursor", "opencode", "pi", "antigravity"] {
            assert!(is_active_runtime(rt));
        }
        assert!(!is_active_runtime("kimi"));
    }

    #[test]
    fn interrupt_keys_match_runtime_contracts() {
        assert_eq!(
            interrupt_keys_for_runtime("opencode"),
            vec!["Escape", "Escape"]
        );
        assert_eq!(interrupt_keys_for_runtime("cursor"), vec!["C-c"]);
        assert_eq!(interrupt_keys_for_runtime("claude"), vec!["Escape"]);
        assert_eq!(interrupt_keys_for_runtime("codex"), vec!["Escape"]);
        assert_eq!(interrupt_keys_for_runtime("pi"), vec!["Escape"]);
    }

    #[test]
    fn titles_json_merges_and_normalizes_multiline_fallback() {
        let mut dir = std::env::temp_dir();
        dir.push(format!("corral-titles-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("titles.json");
        fs::write(
            &path,
            r#"{"claude:abc":{"fp":"v4:1","title":"侧边栏液态玻璃风格改造"}}"#,
        )
        .unwrap();
        let map = load_titles_from(&path);
        assert_eq!(
            resolve_session_title("claude:abc", &map, None, "line1\nline2"),
            "侧边栏液态玻璃风格改造"
        );
        assert_eq!(
            resolve_session_title("claude:other", &map, None, "first line\nsecond   line"),
            "first line second line"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn assemble_rich_messages_preserves_thinking_tool_call_and_tool_result() {
        use seshkit_core::transcript::TranscriptEvent;
        let events = vec![
            TranscriptEvent {
                event_type: "user_message",
                seq: 1,
                ts: Some(100.0),
                text: Some("Fix the bug".into()),
                id: None,
                name: None,
                kind: None,
                input: None,
                call_id: None,
                status: None,
                output: None,
            },
            TranscriptEvent {
                event_type: "thinking",
                seq: 2,
                ts: Some(101.0),
                text: Some("Let me inspect worker.rs".into()),
                id: None,
                name: None,
                kind: None,
                input: None,
                call_id: None,
                status: None,
                output: None,
            },
            TranscriptEvent {
                event_type: "tool_call",
                seq: 3,
                ts: Some(102.0),
                text: None,
                id: Some("call_1".into()),
                name: Some("Bash".into()),
                kind: Some("command".into()),
                input: Some(json!({"command": "cargo test"})),
                call_id: None,
                status: Some("running".into()),
                output: None,
            },
            TranscriptEvent {
                event_type: "tool_result",
                seq: 4,
                ts: Some(103.0),
                text: None,
                id: None,
                name: None,
                kind: None,
                input: None,
                call_id: Some("call_1".into()),
                status: Some("done".into()),
                output: Some(json!("test result: ok.")),
            },
            TranscriptEvent {
                event_type: "assistant_message",
                seq: 5,
                ts: Some(104.0),
                text: Some("All tests pass!".into()),
                id: None,
                name: None,
                kind: None,
                input: None,
                call_id: None,
                status: None,
                output: None,
            },
        ];

        let msgs = assemble_rich_messages(&events, true);
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[0]["seq"], 1);
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["seq"], 2);
        assert!(msgs[1].get("text").is_none());
        let tools = msgs[1]["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["id"], "call_1");
        assert_eq!(tools[0]["name"], "Bash");
        assert_eq!(tools[0]["summary"], "cargo test");
        assert_eq!(tools[0]["output"], "test result: ok.");
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[2]["seq"], 3);
        assert_eq!(msgs[2]["text"], "All tests pass!");
        assert_eq!(msgs[2]["ts"], 104.0);
    }

    #[test]
    fn project_activity_hides_non_claude_thinking_and_preserves_step_order() {
        let events = vec![
            json!({
                "type": "user_message",
                "ts": 100.0,
                "message_id": "step-1",
                "origin": "user",
                "text": "给我根治"
            }),
            json!({
                "type": "thinking",
                "ts": 101.0,
                "message_id": "step-2",
                "text": "internal chain of thought"
            }),
            json!({
                "type": "tool_call",
                "ts": 102.0,
                "message_id": "step-2",
                "call_id": "c1",
                "name": "edit_file",
                "raw_input": { "Path": "/tmp/Makefile" }
            }),
            json!({
                "type": "tool_result",
                "ts": 103.0,
                "call_id": "c1",
                "raw_output": "ok",
                "result": { "status": "ok", "evidence": { "origin": "native" } }
            }),
            json!({
                "type": "thinking",
                "ts": 104.0,
                "message_id": "step-3",
                "text": "second hidden thought"
            }),
            json!({
                "type": "assistant_message",
                "ts": 105.0,
                "message_id": "step-3",
                "text": "已根治"
            }),
        ];

        let summary_msgs = project_activity_events("antigravity", &events, false);
        assert_eq!(summary_msgs.len(), 3);
        assert_eq!(summary_msgs[0]["role"], "user");
        assert_eq!(summary_msgs[0]["seq"], 1);
        assert_eq!(summary_msgs[1]["role"], "assistant");
        assert_eq!(summary_msgs[1]["seq"], 2);
        assert_eq!(summary_msgs[1]["ts"], 102.0);
        let tools = summary_msgs[1]["tools"].as_array().expect("tools");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "edit_file");
        assert_eq!(tools[0]["summary"], "edit_file Makefile");
        assert!(tools[0].get("detail").is_none());
        assert!(tools[0].get("status").is_none());
        assert_eq!(summary_msgs[2]["role"], "assistant");
        assert_eq!(summary_msgs[2]["seq"], 3);
        assert_eq!(summary_msgs[2]["text"], "已根治");
        assert_eq!(summary_msgs[2]["ts"], 105.0);
    }

    #[test]
    fn project_activity_claude_official_thinking_is_inline_and_third_party_hidden() {
        let events = vec![
            json!({
                "type": "thinking",
                "ts": 10.0,
                "evidence": { "record": "line:1" },
                "usage": { "model": "claude-sonnet-4-5" },
                "text": "Official progress note"
            }),
            json!({
                "type": "thinking",
                "ts": 11.0,
                "evidence": { "record": "line:2" },
                "usage": { "model": "deepseek-reasoner" },
                "text": "Third-party hidden CoT"
            }),
        ];
        let msgs = project_activity_events("claude", &events, false);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["text"], "Official progress note");
    }
}
