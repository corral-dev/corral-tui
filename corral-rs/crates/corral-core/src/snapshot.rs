//! Schema-compatible `sidebar-snapshot.json` model and atomic persistence.
//!
//! Preserves exact JSON field names expected by Corral TUI, Apple clients, and
//! legacy Python readers (`version`, `order`, `sessions`).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use seshkit_core::models::SessionInfo;

pub const SNAPSHOT_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SnapshotSession {
    pub source: String,
    pub id: String,
    pub short_id: String,
    pub keepalive_name: Option<String>,
    pub path: String,
    pub cwd: String,
    pub cwd_display: String,
    pub mtime: f64,
    pub display_time: String,
    pub time_source: String,
    pub event_time: Option<f64>,
    pub file_mtime: f64,
    pub size_bytes: u64,
    pub size_kb: f64,
    pub native_title: Option<String>,
    pub fallback_title: String,
    pub status_tag: String,
    pub live: bool,
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_started_at: Option<u64>,
    pub first_user_msg: String,
    pub last_user_msg: String,
    pub last_agent_msg: String,
    pub last_msg_role: Option<String>,
    pub loop_count: Option<u64>,
    pub viewed_at: Option<f64>,
    #[serde(default)]
    pub completion_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_error_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_error_retryable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
}

impl SnapshotSession {
    pub fn from_seshkit(
        info: SessionInfo,
        keepalive_name: Option<String>,
        viewed_at: Option<f64>,
    ) -> Self {
        let is_live = info.live || keepalive_name.is_some();
        let user_lang = detect_user_prompt_language(&info.first_user_msg, &info.last_user_msg);
        let user_fallback = substantive_user_fallback(&info.first_user_msg, &info.last_user_msg);
        let has_substantive_user = user_fallback
            .as_deref()
            .is_some_and(|s| s.chars().count() >= 4);
        let native_title = info
            .native_title
            .map(|t| task_title(&t))
            .filter(|t| !t.is_empty())
            .filter(|t| !has_substantive_user || title_matches_prompt_language(t, user_lang));
        let fallback = fallback_title(
            &info.fallback_title,
            &info.first_user_msg,
            &info.last_user_msg,
            &info.short_id,
        );
        Self {
            source: info.source,
            id: info.id,
            short_id: info.short_id,
            keepalive_name,
            path: info.path,
            cwd: info.cwd,
            cwd_display: info.cwd_display,
            mtime: info.mtime,
            display_time: info.display_time,
            time_source: info.time_source,
            event_time: info.event_time,
            file_mtime: info.file_mtime,
            size_bytes: info.size_bytes,
            size_kb: info.size_kb,
            native_title,
            fallback_title: fallback,
            status_tag: info.status_tag,
            live: is_live,
            pid: info.pid,
            pid_started_at: info.pid_started_at,
            first_user_msg: info.first_user_msg,
            last_user_msg: info.last_user_msg,
            last_agent_msg: info.last_agent_msg,
            last_msg_role: info.last_msg_role,
            loop_count: info.loop_count,
            viewed_at,
            completion_id: info.completion_id,
            terminal_error_kind: info.terminal_error_kind,
            terminal_error_retryable: info.terminal_error_retryable,
            superseded_by: info.superseded_by,
        }
    }

    pub fn key(&self) -> String {
        format!("{}:{}", self.source, self.id)
    }

    pub fn with_generated_title(mut self, generated: Option<&str>) -> Self {
        if let Some(title) = generated.map(task_title).filter(|t| !t.is_empty()) {
            self.native_title = Some(title);
        }
        self
    }

    pub fn display_title(&self) -> String {
        if let Some(ref t) = self.native_title {
            let clean = task_title(t);
            if !clean.is_empty() {
                return clean;
            }
        }
        fallback_title(
            &self.fallback_title,
            &self.first_user_msg,
            &self.last_user_msg,
            &self.short_id,
        )
    }

    pub fn effective_mtime(&self) -> f64 {
        if self.mtime.is_finite() && self.mtime > 0.0 {
            self.mtime
        } else {
            self.event_time
                .filter(|t| t.is_finite() && *t > 0.0)
                .unwrap_or(self.file_mtime)
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SidebarSnapshot {
    pub version: u32,
    pub order: Vec<String>,
    pub sessions: BTreeMap<String, Vec<SnapshotSession>>,
}

impl SidebarSnapshot {
    pub fn total_sessions(&self) -> usize {
        self.sessions.values().map(Vec::len).sum()
    }

    pub fn read_cached_from(path: &Path) -> Result<Arc<Self>> {
        let sig = file_sig(path);
        let cache = SNAPSHOT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Some(s) = sig {
            let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached_sig, snap)) = guard.get(path) {
                if *cached_sig == s {
                    return Ok(Arc::clone(snap));
                }
            }
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed reading snapshot {}", path.display()))?;
        let parsed: Self = serde_json::from_str(&raw)
            .with_context(|| format!("failed parsing snapshot {}", path.display()))?;
        let arc = Arc::new(parsed);
        if let Some(s) = file_sig(path).or(sig) {
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if guard.len() >= 8 && !guard.contains_key(path) {
                guard.clear();
            }
            guard.insert(path.to_path_buf(), (s, Arc::clone(&arc)));
        }
        Ok(arc)
    }

    pub fn read_from(path: &Path) -> Result<Self> {
        Ok((*Self::read_cached_from(path)?).clone())
    }

    pub fn write_atomic(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed creating dir {}", parent.display()))?;
        }
        let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
        let bytes = serde_json::to_vec(self).context("failed serializing sidebar snapshot")?;
        std::fs::write(&tmp, &bytes)
            .with_context(|| format!("failed writing temp snapshot {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| {
            let _ = std::fs::remove_file(&tmp);
            format!("failed renaming snapshot into {}", path.display())
        })?;
        // Pre-populate the in-process snapshot cache so co-located readers (`corral-remote`)
        // consume the freshly written snapshot without re-reading and re-parsing 1.4MB JSON.
        self.update_in_process_cache(path);
        Ok(())
    }

    /// Updates the in-process snapshot cache keyed by the current on-disk `file_sig(path)` so
    /// co-located readers (`corral-remote`) observe metadata-only updates without rewriting the
    /// 1.4MB JSON file on disk. Any subsequent external disk rewrite changes `file_sig(path)`
    /// and invalidates this entry automatically.
    pub fn update_in_process_cache(&self, path: &Path) {
        if let Some(s) = file_sig(path) {
            let cache = SNAPSHOT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if guard.len() >= 8 && !guard.contains_key(path) {
                guard.clear();
            }
            guard.insert(path.to_path_buf(), (s, Arc::new(self.clone())));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileSig {
    mtime_nanos: u128,
    len: u64,
    ino: u64,
}

fn file_sig(path: &Path) -> Option<FileSig> {
    let m = std::fs::metadata(path).ok()?;
    let mtime_nanos = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt;
        m.ino()
    };
    #[cfg(not(unix))]
    let ino = 0;
    Some(FileSig {
        mtime_nanos,
        len: m.len(),
        ino,
    })
}

fn sqlite_wal_sig(db_path: &Path) -> Option<(Option<FileSig>, Option<FileSig>)> {
    let db_sig = file_sig(db_path)?;
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_sig = file_sig(Path::new(&wal_os));
    Some((Some(db_sig), wal_sig))
}

type WalSig = (Option<FileSig>, Option<FileSig>);
type SnapshotCacheMap = HashMap<PathBuf, (FileSig, Arc<SidebarSnapshot>)>;
type TitlesCacheMap = HashMap<PathBuf, (FileSig, HashMap<String, String>)>;
type ViewedCacheMap = HashMap<PathBuf, (WalSig, HashMap<String, f64>)>;

static SNAPSHOT_CACHE: OnceLock<Mutex<SnapshotCacheMap>> = OnceLock::new();
static TITLES_CACHE: OnceLock<Mutex<TitlesCacheMap>> = OnceLock::new();
static VIEWED_CACHE: OnceLock<Mutex<ViewedCacheMap>> = OnceLock::new();

/// Reads `session_views` timestamps from `session-attention.sqlite3` strictly read-only.
pub fn load_viewed_at(attention_db: &Path) -> HashMap<String, f64> {
    let Some(sig) = sqlite_wal_sig(attention_db) else {
        return HashMap::new();
    };
    let cache = VIEWED_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_sig, map)) = guard.get(attention_db) {
            if *cached_sig == sig {
                return map.clone();
            }
        }
    }
    let mut map = HashMap::new();
    let Ok(conn) = Connection::open_with_flags(attention_db, OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return map;
    };
    let Ok(mut stmt) = conn.prepare("SELECT runtime_id, session_id, viewed_at FROM session_views")
    else {
        return map;
    };
    if let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, f64>(2)?,
        ))
    }) {
        for (rt, sid, ts) in rows.flatten() {
            map.insert(format!("{rt}:{sid}"), ts);
        }
    }
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= 8 && !guard.contains_key(attention_db) {
        guard.clear();
    }
    guard.insert(attention_db.to_path_buf(), (sig, map.clone()));
    map
}

/// Collapses newlines/tabs/repeated whitespace in titles so CLI/TUI output stays single-line.
pub fn sanitize_title(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn local_path(s: &str) -> bool {
    [
        "/Users/",
        "/home/",
        "/tmp/",
        "/private/",
        "/var/",
        "~/",
        "file://",
    ]
    .iter()
    .any(|prefix| s.starts_with(prefix))
        || (s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && matches!(s.as_bytes().get(1..3), Some(b":\\" | b":/")))
}

/// Find the file boundary before splitting on whitespace: directory names can contain spaces.
pub fn without_image_prefix(mut text: &str) -> &str {
    loop {
        let path = text.trim_start().trim_start_matches(['"', '\'', '[', '<']);
        if !local_path(path) {
            return text.trim();
        }
        let end = path.match_indices('.').find_map(|(i, _)| {
            let tail = &path[i + 1..];
            [
                "png", "jpg", "jpeg", "webp", "gif", "heic", "bmp", "tiff", "avif",
            ]
            .into_iter()
            .find_map(|ext| {
                let suffix = tail.get(..ext.len())?;
                let rest = &tail[ext.len()..];
                (suffix.eq_ignore_ascii_case(ext)
                    && !rest.starts_with(|c: char| {
                        c.is_ascii_alphanumeric() || matches!(c, '/' | '\\' | '.' | '_')
                    }))
                .then_some(rest)
            })
        });
        let Some(rest) = end else { return text.trim() };
        text = rest.trim_start_matches(['"', '\'', ']', '>', ',', '，', ':', '：']);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptLanguage {
    Chinese,
    English,
    Japanese,
    Korean,
    Unknown,
}

fn is_han(c: char) -> bool {
    matches!(c, '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}')
}

fn is_kana(c: char) -> bool {
    matches!(c, '\u{3040}'..='\u{30FF}')
}

fn is_hangul(c: char) -> bool {
    matches!(c, '\u{AC00}'..='\u{D7AF}' | '\u{1100}'..='\u{11FF}')
}

/// Removes Corral's English cross-runtime handoff wrapper lines and leading image paths
/// so language detection and placeholder titles reflect the user's real prompt.
pub fn strip_handoff_boilerplate(raw: &str) -> String {
    let cleaned = without_image_prefix(raw);
    let mut kept = Vec::new();
    for line in cleaned.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("Continue the work handed off from ")
            || trimmed.starts_with("Read the handoff package at ")
            || trimmed.starts_with("Handoff package (read this first)")
        {
            continue;
        }
        let body = trimmed
            .strip_prefix("Task:")
            .or_else(|| trimmed.strip_prefix("Task："))
            .map(str::trim)
            .unwrap_or(trimmed);
        if !body.is_empty() {
            kept.push(body);
        }
    }
    kept.join("\n")
}

fn strip_language_noise(raw: &str) -> String {
    let text = strip_handoff_boilerplate(raw);
    let mut no_code = String::with_capacity(text.len());
    let mut in_tick = false;
    for ch in text.chars() {
        if ch == '`' {
            in_tick = !in_tick;
            no_code.push(' ');
        } else if !in_tick {
            no_code.push(ch);
        }
    }

    let mut out = String::with_capacity(no_code.len());
    let bytes = no_code.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &no_code[i..];
        let at_word_start = i == 0
            || bytes[i - 1].is_ascii_whitespace()
            || matches!(
                bytes[i - 1],
                b'(' | b'[' | b'<' | b'"' | b'\'' | b',' | b':'
            );
        let is_url = rest.starts_with("http://")
            || rest.starts_with("https://")
            || rest.starts_with("file://");
        let is_path = at_word_start && local_path(rest);
        let is_slash_cmd = at_word_start
            && rest.starts_with('/')
            && rest.as_bytes().get(1).is_some_and(u8::is_ascii_alphabetic);

        if is_url || is_path || is_slash_cmd {
            // Stop at ASCII whitespace, closing delimiters, or any non-ASCII char
            // so adjacent CJK text (e.g. `/tmp/a.png中文` or `https://x.com吗`) is preserved.
            let mut skip = 1;
            while i + skip < bytes.len() {
                let b = bytes[i + skip];
                if !b.is_ascii()
                    || b.is_ascii_whitespace()
                    || matches!(b, b'"' | b'\'' | b')' | b']' | b'>' | b',')
                {
                    break;
                }
                skip += 1;
            }
            out.push(' ');
            i += skip;
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_prose_latin_token(tok: &str) -> bool {
    let bytes = tok.as_bytes();
    if bytes.len() < 2 || !bytes.iter().all(u8::is_ascii_alphabetic) {
        return false;
    }
    if bytes.iter().all(u8::is_ascii_uppercase) {
        return false;
    }
    !bytes[1..].iter().any(u8::is_ascii_uppercase)
}

pub fn detect_text_language(raw: &str) -> PromptLanguage {
    let cleaned = strip_language_noise(raw);
    let mut han = 0usize;
    let mut kana = 0usize;
    let mut hangul = 0usize;
    for ch in cleaned.chars() {
        if is_han(ch) {
            han += 1;
        } else if is_kana(ch) {
            kana += 1;
        } else if is_hangul(ch) {
            hangul += 1;
        }
    }
    let mut prose_latin = 0usize;
    for tok in cleaned.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))) {
        if is_prose_latin_token(tok) {
            prose_latin += tok.len();
        }
    }
    if kana >= 2 {
        PromptLanguage::Japanese
    } else if hangul >= 2 {
        PromptLanguage::Korean
    } else if (han >= 2 && han * 4 >= prose_latin) || (han >= 1 && prose_latin == 0) {
        PromptLanguage::Chinese
    } else if (prose_latin >= 6 && han == 0 && kana == 0 && hangul == 0)
        || (prose_latin >= 12 && prose_latin > han * 4)
    {
        PromptLanguage::English
    } else {
        PromptLanguage::Unknown
    }
}

pub fn detect_user_prompt_language(first_user: &str, last_user: &str) -> PromptLanguage {
    let f = first_user.trim();
    let l = last_user.trim();
    if f == l || l.is_empty() {
        detect_text_language(f)
    } else if f.is_empty() {
        detect_text_language(l)
    } else {
        let combined = format!("{f}\n{l}");
        detect_text_language(&combined)
    }
}

pub fn detect_session_prompt_language(
    first_user: &str,
    last_user: &str,
    last_agent: &str,
) -> PromptLanguage {
    let user_lang = detect_user_prompt_language(first_user, last_user);
    if user_lang != PromptLanguage::Unknown {
        user_lang
    } else {
        detect_text_language(last_agent)
    }
}

pub fn title_matches_prompt_language(title: &str, lang: PromptLanguage) -> bool {
    match lang {
        PromptLanguage::Chinese => title.chars().any(is_han),
        PromptLanguage::Japanese => title.chars().any(|c| is_kana(c) || is_han(c)),
        PromptLanguage::Korean => title.chars().any(is_hangul),
        PromptLanguage::English => {
            let ascii_letters = title.chars().filter(char::is_ascii_alphabetic).count();
            let cjk = title
                .chars()
                .filter(|&c| is_han(c) || is_kana(c) || is_hangul(c))
                .count();
            ascii_letters >= 2 && ascii_letters >= cjk * 2
        }
        PromptLanguage::Unknown => true,
    }
}

pub fn substantive_user_fallback(first: &str, last: &str) -> Option<String> {
    let cleaned_first = task_title(&strip_handoff_boilerplate(first));
    let cleaned_last = task_title(&strip_handoff_boilerplate(last));
    let pick = if cleaned_first.chars().count() >= 4 {
        cleaned_first
    } else if cleaned_last.chars().count() >= 4 {
        cleaned_last
    } else if !cleaned_first.is_empty() {
        cleaned_first
    } else {
        cleaned_last
    };
    (!pick.is_empty()).then(|| pick.chars().take(60).collect())
}

pub fn task_title(raw: &str) -> String {
    let task = without_image_prefix(raw);
    if local_path(task.trim_start_matches(['"', '\'', '[', '<']))
        || !task.chars().any(char::is_alphanumeric)
    {
        return String::new();
    }
    sanitize_title(task)
}

fn fallback_title(raw: &str, first: &str, last: &str, id: &str) -> String {
    let user_lang = detect_user_prompt_language(first, last);
    let user_fb = substantive_user_fallback(first, last);
    let has_substantive_user = user_fb.as_deref().is_some_and(|s| s.chars().count() >= 4);
    let title = task_title(raw);
    if !title.is_empty()
        && without_image_prefix(raw) == raw.trim()
        && (!has_substantive_user || title_matches_prompt_language(&title, user_lang))
    {
        return title;
    }
    if let Some(fb) = user_fb {
        return fb;
    }
    [first, last, raw]
        .into_iter()
        .map(task_title)
        .find(|s| !s.is_empty())
        .map(|s| s.chars().take(60).collect())
        .unwrap_or_else(|| id.to_owned())
}

/// Reads generated session titles from `~/.cache/corral/titles.json`.
/// Supports both `{"runtime:id": {"title": "...", "fp": "..."}}` and `{"runtime:id": "..."}`.
pub fn load_titles(path: &Path) -> HashMap<String, String> {
    let Some(sig) = file_sig(path) else {
        return HashMap::new();
    };
    let cache = TITLES_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_sig, map)) = guard.get(path) {
            if *cached_sig == sig {
                return map.clone();
            }
        }
    }
    let mut map = HashMap::new();
    let Ok(raw) = std::fs::read_to_string(path) else {
        return map;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return map;
    };
    let Some(obj) = val.as_object() else {
        return map;
    };
    for (key, entry) in obj {
        let title_str = match entry {
            serde_json::Value::String(s) => Some(s.as_str()),
            serde_json::Value::Object(m)
                if !matches!(
                    m.get("generation_state").and_then(|v| v.as_str()),
                    Some("failed" | "insufficient")
                ) =>
            {
                m.get("title").and_then(|v| v.as_str())
            }
            _ => None,
        };
        if let Some(clean) = title_str.map(task_title).filter(|t| !t.is_empty()) {
            map.insert(key.clone(), clean);
        }
    }
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= 8 && !guard.contains_key(path) {
        guard.clear();
    }
    guard.insert(path.to_path_buf(), (sig, map.clone()));
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn snapshot_atomic_write_and_read_roundtrip() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-core-snap-{nanos}"));
        let path = dir.join("sidebar-snapshot.json");

        let mut sessions = BTreeMap::new();
        sessions.insert(
            "codex".to_string(),
            vec![SnapshotSession {
                source: "codex".into(),
                id: "abc12345".into(),
                short_id: "abc12345".into(),
                keepalive_name: Some("corral-codex-abc12345".into()),
                path: "/tmp/s.jsonl".into(),
                cwd: "/tmp".into(),
                cwd_display: "/tmp".into(),
                mtime: 1700000000.0,
                display_time: "just now".into(),
                time_source: "event".into(),
                event_time: Some(1700000000.0),
                file_mtime: 1700000000.0,
                size_bytes: 512,
                size_kb: 0.5,
                native_title: Some("Demo".into()),
                fallback_title: "Demo".into(),
                status_tag: "✅已完成".into(),
                completion_id: String::new(),
                terminal_error_kind: None,
                terminal_error_retryable: None,
                superseded_by: None,
                live: true,
                pid: None,
                pid_started_at: None,
                first_user_msg: "hi".into(),
                last_user_msg: "hi".into(),
                last_agent_msg: "hello".into(),
                last_msg_role: Some("assistant".into()),
                loop_count: Some(2),
                viewed_at: None,
            }],
        );
        let snap = SidebarSnapshot {
            version: SNAPSHOT_SCHEMA_VERSION,
            order: vec!["codex:abc12345".into()],
            sessions,
        };
        snap.write_atomic(&path).unwrap();
        let loaded = SidebarSnapshot::read_from(&path).unwrap();
        assert_eq!(loaded.version, SNAPSHOT_SCHEMA_VERSION);
        assert_eq!(loaded.order, vec!["codex:abc12345"]);
        assert_eq!(loaded.total_sessions(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn prompt_language_detection_and_placeholder_alignment_across_six_runtimes() {
        assert_eq!(
            detect_text_language("关于编排工作流说是要预置一些元认知来着？"),
            PromptLanguage::Chinese
        );
        assert_eq!(
            detect_text_language(
                "/var/folders/vh/abc/pasted-image-20261226.png这怎么生成的英文标题，标题语言应该是和用户的提示词的主要语言一致啊"
            ),
            PromptLanguage::Chinese
        );
        assert_eq!(
            detect_text_language("给 AgentLoop SDK 和 SwiftUI 加 APNs unit test"),
            PromptLanguage::Chinese
        );
        assert_eq!(
            detect_text_language("你可以访问到https://ippure.com/吗？"),
            PromptLanguage::Chinese
        );
        assert_eq!(
            detect_text_language("Fix the \"设置\" button alignment in the macOS sidebar"),
            PromptLanguage::English
        );
        assert_eq!(
            detect_text_language("Explain workflow metacognition presets"),
            PromptLanguage::English
        );
        assert_eq!(
            detect_user_prompt_language(
                "Continue the work handed off from pi session `4a7116dd`.\nRead the handoff package at `/Users/test/.cache/corral/handoff/pi-4a7116dd.md` first.",
                "我不知道 你帮我优化到底"
            ),
            PromptLanguage::Chinese
        );

        assert!(title_matches_prompt_language(
            "🧠 编排工作流预置元认知",
            PromptLanguage::Chinese
        ));
        assert!(!title_matches_prompt_language(
            "Explain workflow metacognition presets",
            PromptLanguage::Chinese
        ));
        assert!(!title_matches_prompt_language(
            "🧩 AgentLoop SDK",
            PromptLanguage::Chinese
        ));
        assert!(title_matches_prompt_language(
            "🚀 Fix checkout crash",
            PromptLanguage::English
        ));
        assert!(!title_matches_prompt_language(
            "🔔 恢复推送通知",
            PromptLanguage::English
        ));

        for runtime in ["claude", "codex", "opencode", "cursor", "pi", "antigravity"] {
            let info = SessionInfo {
                source: runtime.into(),
                id: format!("{runtime}-sess-1"),
                short_id: "sess1".into(),
                path: format!("/tmp/{runtime}.jsonl"),
                cwd: "/tmp/app".into(),
                cwd_display: "/tmp/app".into(),
                mtime: 100.0,
                display_time: "now".into(),
                time_source: "event".into(),
                event_time: Some(100.0),
                file_mtime: 100.0,
                size_bytes: 100,
                size_kb: 0.1,
                native_title: Some("Explain workflow metacognition presets".into()),
                fallback_title: "Explain workflow metacognition presets".into(),
                status_tag: "⏳进行中".into(),
                live: true,
                pid: None,
                pid_started_at: None,
                first_user_msg: "关于编排工作流说是要预置一些元认知来着？".into(),
                last_user_msg: "关于编排工作流说是要预置一些元认知来着？".into(),
                last_agent_msg: String::new(),
                last_msg_role: Some("user".into()),
                loop_count: Some(1),
                completion_id: String::new(),
                terminal_error_kind: None,
                terminal_error_retryable: None,
                superseded_by: None,
            };
            let snap = SnapshotSession::from_seshkit(info, None, None);
            assert_eq!(snap.native_title, None, "runtime={runtime}");
            assert_eq!(
                snap.display_title(),
                "关于编排工作流说是要预置一些元认知来着？",
                "runtime={runtime}"
            );

            // Matching English prompt preserves English native_title
            let en_info = SessionInfo {
                source: runtime.into(),
                id: format!("{runtime}-sess-en"),
                short_id: "sessen".into(),
                path: format!("/tmp/{runtime}-en.jsonl"),
                cwd: "/tmp/app".into(),
                cwd_display: "/tmp/app".into(),
                mtime: 100.0,
                display_time: "now".into(),
                time_source: "event".into(),
                event_time: Some(100.0),
                file_mtime: 100.0,
                size_bytes: 100,
                size_kb: 0.1,
                native_title: Some("Fix APNs push delivery".into()),
                fallback_title: "Fix APNs push delivery".into(),
                status_tag: "⏳进行中".into(),
                live: true,
                pid: None,
                pid_started_at: None,
                first_user_msg: "Fix APNs push notification delivery".into(),
                last_user_msg: "Verify receipts".into(),
                last_agent_msg: String::new(),
                last_msg_role: Some("user".into()),
                loop_count: Some(1),
                completion_id: String::new(),
                terminal_error_kind: None,
                terminal_error_retryable: None,
                superseded_by: None,
            };
            let en_snap = SnapshotSession::from_seshkit(en_info, None, None);
            assert_eq!(
                en_snap.display_title(),
                "Fix APNs push delivery",
                "runtime={runtime}"
            );
        }
    }
}
