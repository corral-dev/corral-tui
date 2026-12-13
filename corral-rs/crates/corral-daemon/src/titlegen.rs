//! Background session title generation (`titlegen`) compatible with
//! `~/.cache/corral/titles.json` and `~/.cache/corral/titles.lock`.
//!
//! Uses Corral's configured OpenAI-compatible LLM gateway (`~/.config/corral/llm-gateway.json`
//! or `CORRAL_LLM_GATEWAY_URL`/`CORRAL_LLM_GATEWAY_KEY`/`CORRAL_TITLE_MODEL`),
//! throttles per-tick work, acquires an advisory lock on `titles.lock`, and
//! commits updates atomically without clobbering existing entries.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use corral_core::paths::{cache_dir, config_dir, titles_path};
use corral_core::snapshot::{
    sanitize_title, task_title, without_image_prefix, SidebarSnapshot, SnapshotSession,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const TITLE_CACHE_VERSION: u32 = 4;
pub const INSUFFICIENT_TITLE_TOKEN: &str = "__INSUFFICIENT__";
pub const PROMPT_MARKER: &str = "你将看到一批编程助手会话的摘录";
fn retry_delay(attempt: u64) -> f64 {
    match attempt {
        0 | 1 => 30.0,
        2 => 120.0,
        3 => 300.0,
        _ => 1800.0,
    }
}
const DEFAULT_MAX_PER_TICK: usize = 2;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GatewayConfig {
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub model: String,
}

impl GatewayConfig {
    pub fn load() -> Option<Self> {
        let cfg_path = corral_core::paths::corral_env("LLM_GATEWAY_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|| config_dir().join("llm-gateway.json"));

        let mut cfg = fs::read_to_string(&cfg_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<GatewayConfig>(&raw).ok())
            .unwrap_or_default();

        if let Some(url) = corral_core::paths::corral_env("LLM_GATEWAY_URL") {
            cfg.base_url = url.trim().to_string();
        }
        if let Some(key) = corral_core::paths::corral_env("LLM_GATEWAY_KEY") {
            cfg.api_key = key.trim().to_string();
        }
        if let Some(model) = corral_core::paths::corral_env("TITLE_MODEL") {
            cfg.model = model.trim().to_string();
        }

        cfg.base_url = cfg.base_url.trim_end_matches('/').to_string();
        if cfg.base_url.is_empty() || cfg.api_key.is_empty() {
            return None;
        }
        if cfg.model.is_empty() {
            cfg.model = "budget-chat".to_string();
        }
        Some(cfg)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TitlegenStats {
    pub candidates: usize,
    pub updated: usize,
    pub failed: usize,
    pub insufficient: usize,
}

fn now_unix_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn title_fingerprint(session: &SnapshotSession) -> String {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    for msg in [&session.first_user_msg, &session.last_user_msg] {
        without_image_prefix(msg).hash(&mut hash);
    }
    session.last_agent_msg.trim().is_empty().hash(&mut hash);
    format!("v{}:input:{:016x}", TITLE_CACHE_VERSION, hash.finish())
}

fn session_needs_title(session: &SnapshotSession, cache: &Map<String, Value>, now: f64) -> bool {
    // Need enough conversation content to summarize meaningfully
    let first = session.first_user_msg.trim();
    let last_u = session.last_user_msg.trim();
    let last_a = session.last_agent_msg.trim();
    if first.is_empty() && last_u.is_empty() && last_a.is_empty() {
        return false;
    }

    let key = session.key();
    let fp = title_fingerprint(session);
    let Some(entry) = cache.get(&key) else {
        return true;
    };
    let Some(obj) = entry.as_object() else {
        return entry.as_str().is_none_or(|s| task_title(s).is_empty());
    };
    let cached_fp = obj.get("fp").and_then(|v| v.as_str()).unwrap_or("");
    let state = obj
        .get("generation_state")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let title = obj
        .get("title")
        .and_then(|v| v.as_str())
        .map(task_title)
        .unwrap_or_default();

    if state == "failed" {
        let failed_at = obj.get("failed_at").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let attempts = obj.get("attempts").and_then(Value::as_u64).unwrap_or(1);
        if cached_fp == fp && (now - failed_at) < retry_delay(attempts) {
            return false;
        }
        return true;
    }
    if state == "insufficient" {
        return cached_fp != fp;
    }
    // Already has a valid generated title -> keep unless empty
    title.is_empty()
}

pub fn build_title_prompt(session: &SnapshotSession) -> String {
    let key = session.key();
    let sample = json!({
        key: {
            "runtime": session.source,
            "cwd": session.cwd_display,
            "first_user": without_image_prefix(&session.first_user_msg).chars().take(400).collect::<String>(),
            "last_user": without_image_prefix(&session.last_user_msg).chars().take(300).collect::<String>(),
            "last_agent": session.last_agent_msg.chars().take(300).collect::<String>(),
        }
    });
    let payload = serde_json::to_string_pretty(&sample).unwrap_or_default();
    format!(
        "为下面的编程助手会话生成一个简洁准确的标题（中文不超过 16 字，英文不超过 6 词）。\n\
         概括用户要完成的任务，忽略附件路径和文件名；用户描述简略时参考助手回复。\n\
         使用与用户消息一致的语言。每个标题必须以恰好 1 个 emoji 开头（emoji + 1 个空格 + 正文），\n\
         例如 {{\"id\": \"🔧 修复登录闪退\"}} 或 {{\"id\": \"🚀 Fix checkout crash\"}}。\n\
         若信息不足无法概括，值必须是 {INSUFFICIENT_TITLE_TOKEN}（不要加 emoji）。\n\
         只输出一个 JSON 对象，不要输出其他任何文字。\n\n{payload}"
    )
}

pub fn parse_title_response(raw_text: &str, session_key: &str, session_id: &str) -> Option<String> {
    let mut text = raw_text.trim().to_string();
    if text.starts_with("```") {
        let lines: Vec<&str> = text.lines().collect();
        if lines.len() >= 2 {
            let start = 1;
            let end = if lines.last().is_some_and(|l| l.trim().starts_with("```")) {
                lines.len() - 1
            } else {
                lines.len()
            };
            text = lines[start..end].join("\n").trim().to_string();
        }
    }
    let val: Value = serde_json::from_str(&text).ok()?;
    let obj = val.as_object()?;
    let picked = obj
        .get(session_key)
        .or_else(|| obj.get(session_id))
        .or_else(|| (obj.len() == 1).then(|| obj.values().next()).flatten())?
        .as_str()?;
    let clean = sanitize_title(picked);
    if !is_valid_generated_title(&clean) {
        None
    } else {
        Some(clean)
    }
}

/// Validates title quality (rejects empty, placeholders, and self-prompt leakage).
pub fn is_valid_generated_title(title: &str) -> bool {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed == INSUFFICIENT_TITLE_TOKEN {
        return true;
    }
    if trimmed.contains(PROMPT_MARKER) || task_title(trimmed) != sanitize_title(trimmed) {
        return false;
    }
    let compact: String = trimmed
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    !matches!(compact.as_str(), "待生成标题" | "pendingtitle")
}

/// Calls the configured OpenAI-compatible gateway via `curl` with bounded timeout.
/// (Helper `resolve_gateway_model` probes `/v1/models` when using the default model.)
fn resolve_gateway_model(cfg: &GatewayConfig, timeout_secs: u64) -> String {
    if cfg.model != "budget-chat" && !cfg.model.trim().is_empty() {
        return cfg.model.clone();
    }
    let url = format!("{}/models", cfg.base_url);
    let mut child = match Command::new("/usr/bin/curl")
        .args([
            "-sS",
            "--max-time",
            &timeout_secs.min(5).to_string(),
            "-K",
            "-",
            "-H",
            "Accept: application/json",
            &url,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return cfg.model.clone(),
    };
    if let Some(mut stdin) = child.stdin.take() {
        let escaped_key = cfg.api_key.replace('\\', "\\\\").replace('"', "\\\"");
        let _ = writeln!(stdin, "header = \"Authorization: Bearer {escaped_key}\"");
    }
    if let Ok(out) = child.wait_with_output() {
        if out.status.success() {
            if let Ok(val) = serde_json::from_slice::<Value>(&out.stdout) {
                if let Some(data) = val.get("data").and_then(Value::as_array) {
                    if let Some(id) = data
                        .iter()
                        .filter_map(|m| m.get("id").and_then(Value::as_str))
                        .find(|id| !id.trim().is_empty())
                    {
                        return id.to_string();
                    }
                }
            }
        }
    }
    cfg.model.clone()
}

pub fn call_gateway_chat(cfg: &GatewayConfig, prompt: &str, timeout_secs: u64) -> Option<String> {
    let model = resolve_gateway_model(cfg, timeout_secs);
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "temperature": 0,
        "max_tokens": 2048,
        "stream": false,
    });
    let body_str = serde_json::to_string(&body).ok()?;
    let url = format!("{}/chat/completions", cfg.base_url);
    // Security: pass Authorization header via curl config stdin (`-K -`) so API keys
    // are never exposed in process argv (`ps aux`).
    let mut child = Command::new("/usr/bin/curl")
        .args([
            "-sS",
            "--max-time",
            &timeout_secs.to_string(),
            "-K",
            "-",
            "-H",
            "Accept: application/json",
            "-H",
            "Content-Type: application/json",
            "--write-out",
            "\\n%{http_code}",
            &url,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| eprintln!("[corral-daemon] title gateway spawn: {:?}", e.kind()))
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let escaped_key = cfg.api_key.replace('\\', "\\\\").replace('"', "\\\"");
        writeln!(stdin, "header = \"Authorization: Bearer {escaped_key}\"").ok()?;
        // Keep user excerpts out of process listings as well as the credential.
        writeln!(stdin, "data = {}", serde_json::to_string(&body_str).ok()?).ok()?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| eprintln!("[corral-daemon] title gateway wait: {:?}", e.kind()))
        .ok()?;
    if !out.status.success() {
        eprintln!(
            "[corral-daemon] title gateway curl exit: {:?}",
            out.status.code()
        );
        return None;
    }
    let raw = std::str::from_utf8(&out.stdout).ok()?;
    let (body, status) = raw.rsplit_once('\n')?;
    let status = status.parse::<u16>().ok()?;
    if !(200..300).contains(&status) {
        eprintln!("[corral-daemon] title gateway HTTP {status}");
        return None;
    }
    let resp: Value = serde_json::from_str(body)
        .map_err(|_| eprintln!("[corral-daemon] title gateway invalid JSON"))
        .ok()?;
    let content = resp.pointer("/choices/0/message/content").or_else(|| {
        eprintln!("[corral-daemon] title gateway missing content");
        None
    })?;
    if let Some(s) = content.as_str() {
        return Some(s.to_string());
    }
    if let Some(arr) = content.as_array() {
        let joined: String = arr
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .or_else(|| item.get("text").and_then(|v| v.as_str()))
            })
            .collect();
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    None
}

fn acquire_titles_lock(lock_path: &Path) -> Result<File> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
        .with_context(|| format!("failed opening titles lock {}", lock_path.display()))?;
    file.lock()
        .with_context(|| format!("failed locking {}", lock_path.display()))?;
    Ok(file)
}

fn load_titles_map(path: &Path) -> Map<String, Value> {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save_titles_map_atomic(path: &Path, map: &Map<String, Value>) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = path.with_extension(format!("json.tmp-{}-{nanos}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(&Value::Object(map.clone()))?;
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp)
        .with_context(|| format!("failed creating temp titles file {}", tmp.display()))?;
    f.write_all(&bytes)?;
    let _ = f.sync_all();
    fs::rename(&tmp, path).with_context(|| {
        let _ = fs::remove_file(&tmp);
        format!("failed committing titles file {}", path.display())
    })?;
    Ok(())
}

/// Runs one bounded titlegen pass over `snap`, updating `titles_file` atomically under `lock_file`.
pub fn run_titlegen_pass_with<F>(
    snap: &SidebarSnapshot,
    titles_file: &Path,
    lock_file: &Path,
    max_per_tick: usize,
    mut generate_fn: F,
) -> Result<TitlegenStats>
where
    F: FnMut(&str) -> Option<String>,
{
    let now = now_unix_f64();
    let mut stats = TitlegenStats::default();

    // Select most-recent candidates needing titles (without holding lock during HTTP calls)
    let candidates: Vec<(SnapshotSession, u64)> = {
        let _lock = acquire_titles_lock(lock_file)?;
        let cache = load_titles_map(titles_file);
        let mut all: Vec<&SnapshotSession> = snap.sessions.values().flatten().collect();
        all.sort_by(|a, b| b.effective_mtime().total_cmp(&a.effective_mtime()));
        all.into_iter()
            .filter(|s| session_needs_title(s, &cache, now))
            .take(max_per_tick.max(1))
            .map(|s| {
                let fp = title_fingerprint(s);
                let attempts = cache
                    .get(&s.key())
                    .filter(|v| v["fp"] == fp && v["generation_state"] == "failed")
                    .and_then(|v| v["attempts"].as_u64())
                    .unwrap_or_default();
                (s.clone(), attempts)
            })
            .collect()
    };

    stats.candidates = candidates.len();
    if candidates.is_empty() {
        return Ok(stats);
    }

    let mut updates: Vec<(String, Value)> = Vec::new();
    for (session, attempts) in &candidates {
        let key = session.key();
        let fp = title_fingerprint(session);
        let prompt = build_title_prompt(session);
        let response = generate_fn(&prompt);
        match response
            .as_deref()
            .and_then(|raw| parse_title_response(raw, &key, &session.id))
        {
            Some(ref t) if t == INSUFFICIENT_TITLE_TOKEN => {
                stats.insufficient += 1;
                updates.push((
                    key,
                    json!({
                        "fp": fp,
                        "title": session.display_title(),
                        "generation_state": "insufficient",
                        "generation_version": TITLE_CACHE_VERSION,
                    }),
                ));
            }
            Some(title) => {
                stats.updated += 1;
                updates.push((
                    key,
                    json!({
                        "fp": fp,
                        "title": title,
                    }),
                ));
            }
            None => {
                stats.failed += 1;
                updates.push((
                    key,
                    json!({
                        "fp": fp,
                        "title": session.display_title(),
                        "generation_state": "failed",
                        "generation_version": TITLE_CACHE_VERSION,
                        "failed_at": now_unix_f64(),
                        "attempts": attempts.saturating_add(1),
                        "failure_reason": if response.is_some() { "invalid" } else { "transport" },
                    }),
                ));
            }
        }
    }

    // Re-acquire lock, merge fresh disk map + our updates, write atomically
    let _lock = acquire_titles_lock(lock_file)?;
    let mut cache = load_titles_map(titles_file);
    for (k, v) in updates {
        if cache.get(&k).is_some_and(|prior| {
            prior["generation_state"].is_null()
                && prior
                    .as_str()
                    .or_else(|| prior["title"].as_str())
                    .is_some_and(|t| !task_title(t).is_empty())
        }) {
            continue;
        }
        cache.insert(k, v);
    }
    save_titles_map_atomic(titles_file, &cache)?;
    Ok(stats)
}

/// Local Agent CLI title fallback (`claude -p`, `codex exec`, `pi --print`, `opencode run`, `agent -p`)
/// executed inside an isolated `.seshkit-ignore` working directory when no LLM gateway is configured.
pub fn call_local_agent_cli(prompt: &str, timeout_secs: u64) -> Option<String> {
    let worker_root = config_dir().join("title-worker");
    fs::create_dir_all(&worker_root).ok()?;
    let _ = fs::write(worker_root.join(".seshkit-ignore"), b"");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let job_dir = worker_root.join(format!("job-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&job_dir).ok()?;

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(job_dir.clone());

    let run_cli = |bin: &Path, args: &[&str], extra_env: &[(&str, &str)]| -> Option<String> {
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .current_dir(&job_dir)
            .env("PATH", corral_core::shell_env::resolved_path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().ok()?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(prompt.as_bytes());
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
        loop {
            match child.try_wait() {
                Ok(Some(st)) => {
                    if !st.success() {
                        return None;
                    }
                    let mut out = String::new();
                    use std::io::Read;
                    child.stdout.take()?.read_to_string(&mut out).ok()?;
                    return Some(out);
                }
                Ok(None) if std::time::Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
                Err(_) => return None,
            }
        }
    };

    if let Some(exe) = corral_core::shell_env::which("claude") {
        if let Some(out) = run_cli(
            &exe,
            &[
                "-p",
                "--no-session-persistence",
                "--tools",
                "",
                "--strict-mcp-config",
                "--mcp-config",
                r#"{"mcpServers":{}}"#,
                "--disable-slash-commands",
                "--settings",
                r#"{"disableAllHooks":true}"#,
                "--dangerously-skip-permissions",
            ],
            &[],
        ) {
            return Some(out);
        }
    }
    if let Some(exe) = corral_core::shell_env::which("codex") {
        let ans = job_dir.join("answer.txt");
        let ans_s = ans.display().to_string();
        if run_cli(
            &exe,
            &[
                "-a",
                "never",
                "exec",
                "--skip-git-repo-check",
                "--ephemeral",
                "--sandbox",
                "read-only",
                "--color",
                "never",
                "-o",
                &ans_s,
                "-",
            ],
            &[],
        )
        .is_some()
        {
            if let Ok(text) = fs::read_to_string(&ans) {
                if !text.trim().is_empty() {
                    return Some(text);
                }
            }
        }
    }
    if let Some(exe) = corral_core::shell_env::which("pi") {
        if let Some(out) = run_cli(
            &exe,
            &[
                "--approve",
                "--no-session",
                "--no-tools",
                "--no-skills",
                "--no-prompt-templates",
                "--no-context-files",
                "--print",
            ],
            &[],
        ) {
            return Some(out);
        }
    }
    if let Some(exe) = corral_core::shell_env::which("opencode") {
        let db = job_dir.join("opencode.db").display().to_string();
        let cfg_json = r#"{"permissions":[{"action":"*","resource":"*","effect":"deny"}]}"#;
        if let Some(out) = run_cli(
            &exe,
            &["run", "--standalone", "--auto", "--format", "json"],
            &[("OPENCODE_DB", &db), ("OPENCODE_CONFIG_CONTENT", cfg_json)],
        ) {
            let mut joined = String::new();
            for line in out.lines() {
                if let Ok(ev) = serde_json::from_str::<Value>(line) {
                    if ev.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(t) = ev.pointer("/part/text").and_then(Value::as_str) {
                            joined.push_str(t);
                        }
                    }
                }
            }
            if !joined.is_empty() {
                return Some(joined);
            }
        }
    }
    if let Some(exe) = corral_core::shell_env::which("agent") {
        if let Some(out) = run_cli(
            &exe,
            &[
                "-p",
                "--mode",
                "ask",
                "--output-format",
                "text",
                "--trust",
                "--force",
            ],
            &[],
        ) {
            return Some(out);
        }
    }
    None
}

/// Default production titlegen pass using `~/.config/corral/llm-gateway.json`,
/// falling back to local Agent CLI when no gateway is configured.
pub fn run_titlegen_pass(snap: &SidebarSnapshot, max_per_tick: usize) -> Result<TitlegenStats> {
    let cfg = GatewayConfig::load();
    let tpath = titles_path();
    let lpath = cache_dir().join("titles.lock");
    run_titlegen_pass_with(
        snap,
        &tpath,
        &lpath,
        max_per_tick.clamp(1, DEFAULT_MAX_PER_TICK),
        |prompt| match cfg.as_ref() {
            Some(c) => call_gateway_chat(c, prompt, 45),
            None => call_local_agent_cli(prompt, 45),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn titlegen_updates_titles_json_atomically_and_preserves_existing_entries() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-titlegen-{nanos}"));
        let tpath = dir.join("titles.json");
        let lpath = dir.join("titles.lock");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &tpath,
            r#"{"claude:existing":{"fp":"v4:100","title":"🔧 已有标题"}}"#,
        )
        .unwrap();

        let new_session = SnapshotSession {
            source: "codex".into(),
            id: "new-1".into(),
            short_id: "new-1".into(),
            keepalive_name: None,
            path: "/tmp/new-1.jsonl".into(),
            cwd: "/tmp/app".into(),
            cwd_display: "/tmp/app".into(),
            mtime: 2000.0,
            display_time: "now".into(),
            time_source: "event".into(),
            event_time: Some(2000.0),
            file_mtime: 2000.0,
            size_bytes: 5432,
            size_kb: 5.3,
            native_title: None,
            fallback_title: "Fix APNs push".into(),
            status_tag: "✅已完成".into(),
            completion_id: String::new(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
            live: false,
            pid: None,
            pid_started_at: None,
            first_user_msg: "Fix APNs push notification delivery".into(),
            last_user_msg: "Verify receipts".into(),
            last_agent_msg: "Implemented FRAME_PUSH".into(),
            last_msg_role: Some("assistant".into()),
            loop_count: Some(2),
            viewed_at: None,
        };
        for runtime in ["pi", "codex", "claude", "cursor", "opencode", "antigravity"] {
            let mut row = new_session.clone();
            row.source = runtime.into();
            let clipped = "/Users/example/Library/Application Support/Snapzy/Captu";
            row.native_title = Some(clipped.into());
            row.fallback_title = clipped.into();
            row.first_user_msg = format!("{clipped}res/a.png /tmp/b.JPG 修复输入框");
            row.last_user_msg = row.first_user_msg.clone();
            assert_eq!(row.display_title(), "修复输入框");
            assert!(!build_title_prompt(&row).contains("Snapzy"));
            let fp = title_fingerprint(&row);
            row.size_bytes += 42;
            assert_eq!(title_fingerprint(&row), fp);
            let mut cache = Map::new();
            cache.insert(row.key(), json!({"fp":fp,"title":clipped}));
            assert!(session_needs_title(&row, &cache, 1.0));
            cache.insert(
                row.key(),
                json!({"fp":fp,"title":"修复输入框","generation_state":"failed","failed_at":1.0}),
            );
            assert!(!session_needs_title(&row, &cache, 2.0));
            assert!(session_needs_title(&row, &cache, 31.0));
            for (attempt, after) in [(2, 120.0), (3, 300.0), (4, 1800.0)] {
                cache.get_mut(&row.key()).unwrap()["attempts"] = json!(attempt);
                assert!(!session_needs_title(&row, &cache, after));
                assert!(session_needs_title(&row, &cache, 1.0 + after));
            }
            row.last_user_msg = "修复发送".into();
            assert!(session_needs_title(&row, &cache, 2.0));
            row.first_user_msg = r#""C:\Users\Test User\capture.png""#.into();
            assert_eq!(row.display_title(), "修复发送");
            assert!(!is_valid_generated_title(clipped));
        }
        let mut sessions = BTreeMap::new();
        sessions.insert("codex".into(), vec![new_session]);
        let snap = SidebarSnapshot {
            version: 1,
            order: vec!["codex:new-1".into()],
            sessions,
        };

        let stats = run_titlegen_pass_with(&snap, &tpath, &lpath, 2, |_prompt| {
            Some("```json\n{\"codex:new-1\": \"🔔 恢复推送通知\"}\n```".to_string())
        })
        .unwrap();
        assert_eq!(stats.candidates, 1);
        assert_eq!(stats.updated, 1);

        let saved = load_titles_map(&tpath);
        assert_eq!(saved["claude:existing"]["title"], "🔧 已有标题");
        assert_eq!(saved["codex:new-1"]["title"], "🔔 恢复推送通知");
        assert_eq!(
            saved["codex:new-1"]["fp"],
            title_fingerprint(&snap.sessions["codex"][0])
        );

        // Second pass skips already-titled session
        let stats2 = run_titlegen_pass_with(&snap, &tpath, &lpath, 2, |_| {
            panic!("should not call model again for already-titled session")
        })
        .unwrap();
        assert_eq!(stats2.candidates, 0);

        fs::write(&tpath, r#"{"pi:path":{"title":"/Users/example/Desktop/untitled folder/a"},"pi:failed":{"generation_state":"failed","title":"Old fallback"},"pi:valid":"Fix upload"}"#).unwrap();
        let visible = corral_core::snapshot::load_titles(&tpath);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible["pi:valid"], "Fix upload");
        assert!(!is_valid_generated_title(""));
        assert!(!is_valid_generated_title("待生成标题"));
        assert!(!is_valid_generated_title(&format!("{PROMPT_MARKER} blah")));
        assert!(is_valid_generated_title("🔧 Fix bug"));

        let _ = fs::remove_dir_all(dir);
    }
}
