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
pub use corral_core::llm_gateway::{
    call_gateway_chat, call_gateway_chat_with_budget, LlmGatewayConfig as GatewayConfig,
};
use corral_core::paths::{cache_dir, config_dir, titles_path};
use corral_core::snapshot::{
    detect_session_prompt_language, sanitize_title, strip_handoff_boilerplate, task_title,
    title_matches_prompt_language, without_image_prefix, PromptLanguage, SidebarSnapshot,
    SnapshotSession,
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
    if title.is_empty() {
        return true;
    }
    let lang = detect_session_prompt_language(
        &session.first_user_msg,
        &session.last_user_msg,
        &session.last_agent_msg,
    );
    if !title_matches_prompt_language(&title, lang) {
        let retry_at = obj
            .get("lang_retry_at")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let attempts = obj.get("attempts").and_then(Value::as_u64).unwrap_or(0);
        if retry_at > 0.0 && (now - retry_at) < retry_delay(attempts) {
            return false;
        }
        return true;
    }
    false
}

pub fn build_title_prompt(session: &SnapshotSession) -> String {
    let key = session.key();
    let cleaned_first = strip_handoff_boilerplate(&session.first_user_msg);
    let first_user: String = if cleaned_first.is_empty() {
        without_image_prefix(&session.first_user_msg)
            .chars()
            .take(400)
            .collect()
    } else {
        cleaned_first.chars().take(400).collect()
    };
    let last_user: String = without_image_prefix(&session.last_user_msg)
        .chars()
        .take(300)
        .collect();
    let last_agent: String = session.last_agent_msg.chars().take(300).collect();
    let sample = json!({
        key: {
            "runtime": session.source,
            "cwd": session.cwd_display,
            "first_user": first_user,
            "last_user": last_user,
            "last_agent": last_agent,
        }
    });
    let payload = serde_json::to_string_pretty(&sample).unwrap_or_default();
    let lang = detect_session_prompt_language(
        &session.first_user_msg,
        &session.last_user_msg,
        &session.last_agent_msg,
    );
    let instruction = match lang {
        PromptLanguage::Chinese => format!(
            "为下面会话生成 1 个简体中文标题（≤16字，1个emoji+空格+正文，如 {{\"id\": \"🔧 修复登录闪退\"}}）。概括任务，忽略路径；信息不足返回 {INSUFFICIENT_TITLE_TOKEN}。仅输出 JSON。"
        ),
        PromptLanguage::English => format!(
            "Write 1 concise English title (<=6 words, 1 emoji + space + text, e.g. {{\"id\": \"🚀 Fix checkout crash\"}}). Summarize the task, ignore paths; return {INSUFFICIENT_TITLE_TOKEN} if insufficient. Output JSON only."
        ),
        PromptLanguage::Japanese => format!(
            "以下のセッションに簡潔な日本語タイトルを1つ作成（16文字以内、絵文字1つ+半角スペース+本文）。情報不足なら {INSUFFICIENT_TITLE_TOKEN}。JSONのみ出力。"
        ),
        PromptLanguage::Korean => format!(
            "아래 세션의 간결한 한국어 제목 1개 작성(16자 이내, 이모지 1개+공백+본문). 정보 부족 시 {INSUFFICIENT_TITLE_TOKEN}. JSON만 출력."
        ),
        PromptLanguage::Unknown => format!(
            "为下面会话生成 1 个与用户消息同语言的简洁标题（1个emoji+空格+正文）。概括任务，忽略路径；信息不足返回 {INSUFFICIENT_TITLE_TOKEN}。仅输出 JSON。"
        ),
    };
    format!("{instruction}\n\n{payload}")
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

pub fn parse_title_response_for_session(
    raw_text: &str,
    session: &SnapshotSession,
) -> Option<String> {
    let clean = parse_title_response(raw_text, &session.key(), &session.id)?;
    if clean == INSUFFICIENT_TITLE_TOKEN {
        return Some(clean);
    }
    let lang = detect_session_prompt_language(
        &session.first_user_msg,
        &session.last_user_msg,
        &session.last_agent_msg,
    );
    title_matches_prompt_language(&clean, lang).then_some(clean)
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
                    .filter(|v| {
                        (v["fp"] == fp && v["generation_state"] == "failed")
                            || v["lang_retry_at"].as_f64().is_some()
                    })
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

    let mut updates: Vec<(String, PromptLanguage, Value)> = Vec::new();
    for (session, attempts) in &candidates {
        let key = session.key();
        let fp = title_fingerprint(session);
        let lang = detect_session_prompt_language(
            &session.first_user_msg,
            &session.last_user_msg,
            &session.last_agent_msg,
        );
        let prompt = build_title_prompt(session);
        let response = generate_fn(&prompt);
        match response
            .as_deref()
            .and_then(|raw| parse_title_response_for_session(raw, session))
        {
            Some(ref t) if t == INSUFFICIENT_TITLE_TOKEN => {
                stats.insufficient += 1;
                updates.push((
                    key,
                    lang,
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
                    lang,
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
                    lang,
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
    for (k, lang, v) in updates {
        let is_success = v["generation_state"].is_null();
        if let Some(prior) = cache.get(&k).cloned() {
            let prior_valid = prior["generation_state"].is_null();
            let prior_title = prior
                .as_str()
                .or_else(|| prior["title"].as_str())
                .map(task_title)
                .unwrap_or_default();
            if prior_valid && !prior_title.is_empty() {
                if title_matches_prompt_language(&prior_title, lang) {
                    // Never clobber an existing valid, language-matched title.
                    continue;
                }
                if !is_success {
                    // Preserve the readable prior title on retry failure while recording backoff.
                    let attempts = v["attempts"].as_u64().unwrap_or(1);
                    let mut preserved = prior.as_object().cloned().unwrap_or_default();
                    preserved
                        .entry("title".to_string())
                        .or_insert_with(|| json!(prior_title));
                    preserved.insert("lang_retry_at".to_string(), json!(now_unix_f64()));
                    preserved.insert("attempts".to_string(), json!(attempts));
                    cache.insert(k, Value::Object(preserved));
                    continue;
                }
            }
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
            Some("```json\n{\"codex:new-1\": \"🔔 Fix APNs push delivery\"}\n```".to_string())
        })
        .unwrap();
        assert_eq!(stats.candidates, 1);
        assert_eq!(stats.updated, 1);

        let saved = load_titles_map(&tpath);
        assert_eq!(saved["claude:existing"]["title"], "🔧 已有标题");
        assert_eq!(saved["codex:new-1"]["title"], "🔔 Fix APNs push delivery");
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

        // Language-mismatch rejection and healing regression:
        let zh_session = SnapshotSession {
            source: "antigravity".into(),
            id: "zh-1".into(),
            short_id: "zh-1".into(),
            keepalive_name: None,
            path: "/tmp/zh-1.jsonl".into(),
            cwd: "/tmp/app".into(),
            cwd_display: "/tmp/app".into(),
            mtime: 3000.0,
            display_time: "now".into(),
            time_source: "event".into(),
            event_time: Some(3000.0),
            file_mtime: 3000.0,
            size_bytes: 1234,
            size_kb: 1.2,
            native_title: None,
            fallback_title: "关于编排工作流说是要预置一些元认知来着？".into(),
            status_tag: "⏳进行中".into(),
            completion_id: String::new(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
            live: true,
            pid: None,
            pid_started_at: None,
            first_user_msg: "关于编排工作流说是要预置一些元认知来着？".into(),
            last_user_msg: "关于编排工作流说是要预置一些元认知来着？".into(),
            last_agent_msg: String::new(),
            last_msg_role: Some("user".into()),
            loop_count: Some(1),
            viewed_at: None,
        };
        let zh_prompt = build_title_prompt(&zh_session);
        assert!(zh_prompt.contains("简体中文标题"));
        assert!(zh_prompt.lines().next().unwrap_or("").chars().count() <= 130);
        assert!(parse_title_response_for_session(
            r#"{"antigravity:zh-1": "🧠 Explain workflow metacognition presets"}"#,
            &zh_session
        )
        .is_none());
        assert_eq!(
            parse_title_response_for_session(
                r#"{"antigravity:zh-1": "🧠 编排工作流预置元认知"}"#,
                &zh_session
            )
            .as_deref(),
            Some("🧠 编排工作流预置元认知")
        );

        // Pre-seed a language-mismatched cached English title; first fail preserves prior title
        // with backoff, then after cooldown expires a Chinese generation cleanly heals it.
        let mut zh_sessions = BTreeMap::new();
        zh_sessions.insert("antigravity".into(), vec![zh_session.clone()]);
        let zh_snap = SidebarSnapshot {
            version: 1,
            order: vec!["antigravity:zh-1".into()],
            sessions: zh_sessions,
        };
        fs::write(
            &tpath,
            r#"{"antigravity:zh-1":{"fp":"v4:old","title":"🧩 AgentLoop SDK"}}"#,
        )
        .unwrap();
        let fail_stats = run_titlegen_pass_with(&zh_snap, &tpath, &lpath, 2, |_| None).unwrap();
        assert_eq!(fail_stats.candidates, 1);
        assert_eq!(fail_stats.failed, 1);
        let after_fail = load_titles_map(&tpath);
        assert_eq!(after_fail["antigravity:zh-1"]["title"], "🧩 AgentLoop SDK");
        assert!(after_fail["antigravity:zh-1"]["lang_retry_at"]
            .as_f64()
            .is_some());
        // Within backoff cooldown, does not loop immediately.
        let cool_stats = run_titlegen_pass_with(&zh_snap, &tpath, &lpath, 2, |_| {
            panic!("should respect lang_retry_at cooldown")
        })
        .unwrap();
        assert_eq!(cool_stats.candidates, 0);

        // Once cooldown elapses, valid Chinese title replaces the mismatched English entry.
        fs::write(
            &tpath,
            r#"{"antigravity:zh-1":{"fp":"v4:old","title":"🧩 AgentLoop SDK","lang_retry_at":1.0,"attempts":1}}"#,
        )
        .unwrap();
        let heal_stats = run_titlegen_pass_with(&zh_snap, &tpath, &lpath, 2, |_| {
            Some(r#"{"antigravity:zh-1": "🧠 编排工作流预置元认知"}"#.to_string())
        })
        .unwrap();
        assert_eq!(heal_stats.candidates, 1);
        assert_eq!(heal_stats.updated, 1);
        let healed = load_titles_map(&tpath);
        assert_eq!(
            healed["antigravity:zh-1"]["title"],
            "🧠 编排工作流预置元认知"
        );
        assert!(healed["antigravity:zh-1"]["lang_retry_at"].is_null());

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
