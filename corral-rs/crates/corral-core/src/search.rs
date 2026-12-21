//! Fast in-process pure-Rust session search (metadata + fulltext conversation search).

use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use seshkit_core::models::ConversationMessage;
use seshkit_core::parsers::{parser_by_id, registered_parsers, ScanOptions};

use crate::paths::home_dir;
use crate::scanner::{scan_sidebar_snapshot, ScanConfig};
use crate::snapshot::SnapshotSession;

/// Six active Corral runtimes (dormant `kimi` is excluded from user-facing search).
pub const ACTIVE_SEARCH_RUNTIMES: &[&str] =
    &["claude", "codex", "cursor", "opencode", "pi", "antigravity"];

pub fn is_active_search_runtime(rt: &str) -> bool {
    ACTIVE_SEARCH_RUNTIMES.contains(&rt)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchHit {
    pub key: String,
    pub runtime: String,
    pub id: String,
    pub short_id: String,
    pub title: String,
    pub cwd_display: String,
    pub live: bool,
    pub keepalive_name: Option<String>,
    pub mtime: f64,
    pub score: i32,
    pub matched_fields: Vec<String>,
}

/// One matched message line inside a full-text conversation search result.
/// Aligns with Apple `FulltextLine` (`role`, `text`, `spans`, `ts`, `msg_index`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FulltextLine {
    pub role: String,
    pub text: String,
    /// Highlight ranges as Unicode character offsets `[start, end]` into `text`.
    pub spans: Vec<[usize; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg_index: Option<usize>,
}

/// One session match from full-text conversation search.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FulltextSessionMatch {
    pub key: String,
    pub runtime: String,
    pub id: String,
    pub short_id: String,
    pub title: String,
    pub cwd: String,
    pub cwd_display: String,
    pub mtime: f64,
    pub total_hits: usize,
    pub lines: Vec<FulltextLine>,
    pub score: i32,
}

fn score_session(s: &SnapshotSession, needle: &str) -> Option<(i32, Vec<String>)> {
    let mut score = 0i32;
    let mut fields = Vec::new();
    let title = s
        .native_title
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or(&s.fallback_title);

    let checks: &[(&'static str, &str, i32)] = &[
        ("title", title, 100),
        ("id", &s.id, 90),
        ("cwd", &s.cwd_display, 60),
        ("first_user", &s.first_user_msg, 50),
        ("last_user", &s.last_user_msg, 45),
        ("last_agent", &s.last_agent_msg, 35),
    ];

    for (name, hay, weight) in checks {
        if !hay.is_empty() && hay.to_lowercase().contains(needle) {
            score += weight;
            fields.push((*name).to_string());
        }
    }

    if fields.is_empty() {
        None
    } else {
        if s.live {
            score += 10;
        }
        Some((score, fields))
    }
}

pub fn search_sessions(
    query: &str,
    runtime_filter: Option<Vec<String>>,
    limit: usize,
) -> Vec<SearchHit> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let filtered_rts = runtime_filter.map(|rts| {
        rts.into_iter()
            .filter(|r| is_active_search_runtime(r))
            .collect::<Vec<_>>()
    });
    let cfg = ScanConfig {
        limit_per_runtime: 200,
        include_loop_count: false,
        runtimes_filter: filtered_rts,
        ..Default::default()
    };
    let snap = scan_sidebar_snapshot(&cfg);
    let mut hits = Vec::new();

    for list in snap.sessions.values() {
        for s in list {
            if !is_active_search_runtime(&s.source) {
                continue;
            }
            if let Some((score, matched_fields)) = score_session(s, &needle) {
                let title = s
                    .native_title
                    .as_deref()
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or(&s.fallback_title)
                    .to_string();
                hits.push(SearchHit {
                    key: s.key(),
                    runtime: s.source.clone(),
                    id: s.id.clone(),
                    short_id: s.short_id.clone(),
                    title,
                    cwd_display: s.cwd_display.clone(),
                    live: s.live,
                    keepalive_name: s.keepalive_name.clone(),
                    mtime: s.effective_mtime(),
                    score,
                    matched_fields,
                });
            }
        }
    }

    hits.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.mtime.total_cmp(&a.mtime))
            .then_with(|| a.key.cmp(&b.key))
    });
    hits.truncate(limit);
    hits
}

/// Splits a query into deduplicated lowercased search terms.
pub(crate) fn split_terms(query: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut terms = Vec::new();
    for raw in query.split_whitespace() {
        let t = raw.trim().to_lowercase();
        if !t.is_empty() && seen.insert(t.clone()) {
            terms.push(t);
        }
    }
    terms
}

/// Normalizes multi-line text into a single readable line (collapsing newlines/tabs to spaces).
fn normalize_excerpt_source(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(4096));
    let mut prev_space = false;
    for ch in text.chars() {
        if ch == '\n' || ch == '\r' || ch == '\t' {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = ch == ' ';
        }
    }
    out.trim().to_string()
}

/// Finds all case-insensitive character-offset ranges `[start, end]` for `terms` in `text`.
fn find_char_match_spans(text: &str, terms: &[String]) -> Vec<[usize; 2]> {
    if text.is_empty() || terms.is_empty() {
        return Vec::new();
    }
    // Map each lowercased char back to its original character index so Unicode
    // case folding (even rare 1-to-N expansions) stays exact.
    let mut lower_chars: Vec<char> = Vec::with_capacity(text.len());
    let mut orig_char_idx: Vec<usize> = Vec::with_capacity(text.len());
    for (ci, ch) in text.chars().enumerate() {
        for lc in ch.to_lowercase() {
            lower_chars.push(lc);
            orig_char_idx.push(ci);
        }
    }
    let total_orig_chars = text.chars().count();
    let mut raw_spans: Vec<[usize; 2]> = Vec::new();

    for term in terms {
        let needle: Vec<char> = term.chars().collect();
        let nlen = needle.len();
        if nlen == 0 || nlen > lower_chars.len() {
            continue;
        }
        let mut i = 0usize;
        while i + nlen <= lower_chars.len() {
            if lower_chars[i..i + nlen] == needle[..] {
                let start = orig_char_idx[i];
                let end = (orig_char_idx[i + nlen - 1] + 1).min(total_orig_chars);
                if start < end {
                    raw_spans.push([start, end]);
                }
                i += nlen;
            } else {
                i += 1;
            }
        }
    }

    if raw_spans.is_empty() {
        return raw_spans;
    }
    raw_spans.sort_by_key(|s| (s[0], s[1]));
    let mut merged: Vec<[usize; 2]> = Vec::with_capacity(raw_spans.len());
    for sp in raw_spans {
        if let Some(last) = merged.last_mut() {
            if sp[0] <= last[1] {
                last[1] = last[1].max(sp[1]);
                continue;
            }
        }
        merged.push(sp);
    }
    merged
}

/// Builds a bounded excerpt centered around the first match and returns `(snippet, spans)`
/// where `spans` are exact character offsets `[start, end]` within `snippet`.
pub fn build_fulltext_snippet_and_spans(
    raw_text: &str,
    terms: &[String],
    max_chars: usize,
) -> (String, Vec<[usize; 2]>) {
    let normalized = normalize_excerpt_source(raw_text);
    let chars: Vec<char> = normalized.chars().collect();
    let spans = find_char_match_spans(&normalized, terms);
    let limit = max_chars.max(32);

    if chars.len() <= limit {
        return (normalized, spans);
    }

    let anchor = spans.first().map(|s| s[0]).unwrap_or(0);
    let half = limit / 2;
    let mut win_start = anchor.saturating_sub(half);
    let win_end = (win_start + limit).min(chars.len());
    if win_end - win_start < limit && win_start > 0 {
        win_start = win_end.saturating_sub(limit);
    }

    let prefix_ellipsis = win_start > 0;
    let suffix_ellipsis = win_end < chars.len();
    let mut snippet = String::with_capacity(limit + 8);
    if prefix_ellipsis {
        snippet.push('…');
    }
    for &ch in &chars[win_start..win_end] {
        snippet.push(ch);
    }
    if suffix_ellipsis {
        snippet.push('…');
    }

    let shift = usize::from(prefix_ellipsis);
    let snippet_len = (win_end - win_start) + shift + usize::from(suffix_ellipsis);
    let mut mapped_spans = Vec::new();
    for [s, e] in spans {
        if e <= win_start || s >= win_end {
            continue;
        }
        let ms = s.saturating_sub(win_start) + shift;
        let me = (e.min(win_end) - win_start) + shift;
        if ms < me && me <= snippet_len {
            mapped_spans.push([ms, me]);
        }
    }

    (snippet, mapped_spans)
}

#[inline]
fn slice_contains_ascii_ci(hay: &[u8], needle_lower: &[u8]) -> bool {
    let nlen = needle_lower.len();
    if nlen == 0 {
        return true;
    }
    if nlen > hay.len() {
        return false;
    }
    let first = needle_lower[0];
    let last = needle_lower[nlen - 1];
    let end = hay.len() - nlen + 1;
    let head = &hay[..end];
    let mut pos = 0usize;
    if first.is_ascii_lowercase() {
        while let Some(rel) = head[pos..].iter().position(|&b| (b | 0x20) == first) {
            let i = pos + rel;
            if (nlen == 1 || hay[i + nlen - 1].to_ascii_lowercase() == last)
                && hay[i + 1..i + nlen]
                    .iter()
                    .zip(&needle_lower[1..])
                    .all(|(&hb, &nb)| hb.to_ascii_lowercase() == nb)
            {
                return true;
            }
            pos = i + 1;
        }
    } else {
        while let Some(rel) = head[pos..].iter().position(|&b| b == first) {
            let i = pos + rel;
            if (nlen == 1 || hay[i + nlen - 1].to_ascii_lowercase() == last)
                && hay[i + 1..i + nlen]
                    .iter()
                    .zip(&needle_lower[1..])
                    .all(|(&hb, &nb)| hb.to_ascii_lowercase() == nb)
            {
                return true;
            }
            pos = i + 1;
        }
    }
    false
}

#[inline]
pub(crate) fn text_contains_term(text: &str, term_lower: &str) -> bool {
    if term_lower.is_ascii() {
        slice_contains_ascii_ci(text.as_bytes(), term_lower.as_bytes())
    } else {
        text.to_lowercase().contains(term_lower)
    }
}

/// Picks the first non-empty `(role, text)` candidate containing any search term
/// (case-insensitive), falling back to `("title", default_title)`.
pub(crate) fn choose_matching_meta_fallback<'a>(
    candidates: &[(&'static str, &'a str)],
    terms: &[String],
    default_title: &'a str,
) -> (&'static str, &'a str) {
    for &(role, text) in candidates {
        if !text.is_empty() && terms.iter().any(|t| text_contains_term(text, t)) {
            return (role, text);
        }
    }
    ("title", default_title)
}

#[inline]
pub(crate) fn text_contains_all_terms(text: &str, terms: &[String]) -> bool {
    if terms.iter().all(|t| t.is_ascii()) {
        let bytes = text.as_bytes();
        terms
            .iter()
            .all(|t| slice_contains_ascii_ci(bytes, t.as_bytes()))
    } else {
        let lower = text.to_lowercase();
        terms.iter().all(|t| lower.contains(t.as_str()))
    }
}

#[inline]
fn slice_contains_bytes(hay: &[u8], needle: &[u8]) -> bool {
    let nlen = needle.len();
    if nlen == 0 {
        return true;
    }
    if nlen > hay.len() {
        return false;
    }
    let first = needle[0];
    let end = hay.len() - nlen + 1;
    let head = &hay[..end];
    let mut pos = 0usize;
    while let Some(rel) = head[pos..].iter().position(|&b| b == first) {
        let i = pos + rel;
        if hay[i + 1..i + nlen] == needle[1..] {
            return true;
        }
        pos = i + 1;
    }
    false
}

/// Encodes the first UTF-16 code unit of a non-ASCII character as its lowercase
/// 6-byte JSON escape sequence (`\uXXXX`), so JSONL prefiltering matches escaped
/// non-ASCII text without tripping on unrelated ASCII `\u001b` control escapes.
fn first_non_ascii_json_escape(term: &str) -> Option<[u8; 6]> {
    let ch = term.chars().find(|c| !c.is_ascii())?;
    let mut u16_buf = [0u16; 2];
    let code_unit = ch.encode_utf16(&mut u16_buf)[0];
    let hex = format!("\\u{:04x}", code_unit);
    let bytes = hex.as_bytes();
    if bytes.len() == 6 {
        let mut out = [0u8; 6];
        out.copy_from_slice(bytes);
        Some(out)
    } else {
        None
    }
}

/// Streaming zero-copy prefilter for JSONL files (256 KiB fixed buffer instead of
/// reading and duplicating 60 MB files). Supports both ASCII (case-insensitive) and non-ASCII
/// UTF-8 terms, matching exact `\uXXXX` escapes without false-positive tripping on `\u001b`.
fn raw_file_might_contain_all(path: &str, terms: &[String], cancel: Option<&AtomicBool>) -> bool {
    if path.is_empty() || terms.is_empty() {
        return true;
    }
    // Queries containing JSON-escaped characters (`"`, `\`, or control chars) bypass raw prefilter
    // so escaped representations inside JSON strings are never missed.
    if terms
        .iter()
        .any(|t| t.bytes().any(|b| b == b'\\' || b == b'"' || b < 0x20))
    {
        return true;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return true;
    };
    let max_term_len = terms.iter().map(|t| t.len()).max().unwrap_or(0).max(6);
    let overlap = max_term_len.clamp(8, 256);
    let mut found = vec![false; terms.len()];
    let mut remaining = terms.len();
    let non_ascii_escapes: Vec<Option<[u8; 6]>> = terms
        .iter()
        .map(|t| {
            if t.is_ascii() {
                None
            } else {
                first_non_ascii_json_escape(t)
            }
        })
        .collect();

    const CHUNK: usize = 256 * 1024;
    let mut buf = vec![0u8; CHUNK + overlap];
    let mut carry = 0usize;

    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return false;
        }
        let Ok(n) = file.read(&mut buf[carry..carry + CHUNK]) else {
            return true;
        };
        if n == 0 {
            break;
        }
        let valid = &buf[..carry + n];
        for (idx, term) in terms.iter().enumerate() {
            if found[idx] {
                continue;
            }
            let matched = if term.is_ascii() {
                slice_contains_ascii_ci(valid, term.as_bytes())
            } else {
                slice_contains_bytes(valid, term.as_bytes())
                    || non_ascii_escapes[idx]
                        .as_ref()
                        .is_some_and(|esc| slice_contains_ascii_ci(valid, esc))
            };
            if matched {
                found[idx] = true;
                remaining -= 1;
                if remaining == 0 {
                    return true;
                }
            }
        }
        if carry + n > overlap {
            let tail_start = carry + n - overlap;
            buf.copy_within(tail_start..carry + n, 0);
            carry = overlap;
        } else {
            carry += n;
        }
    }

    remaining == 0
}

/// Lightweight metadata descriptor for searching an already-loaded session catalog
/// without re-running full disk/DB discovery scans.
#[derive(Clone, Debug)]
pub struct FulltextCandidate {
    pub key: String,
    pub runtime: String,
    pub id: String,
    pub path: String,
    pub title: String,
    pub cwd: String,
    pub mtime: f64,
    pub live: bool,
    pub first_user_msg: String,
    pub last_user_msg: String,
    pub last_agent_msg: String,
}

pub(crate) fn search_one_candidate(
    c: &FulltextCandidate,
    terms: &[String],
    max_lines: usize,
    cancel: &AtomicBool,
) -> Option<FulltextSessionMatch> {
    let title_matches = text_contains_all_terms(&c.title, terms);

    let meta_matches = if title_matches {
        false
    } else {
        terms.iter().all(|t| {
            text_contains_term(&c.cwd, t)
                || text_contains_term(&c.first_user_msg, t)
                || text_contains_term(&c.last_user_msg, t)
                || text_contains_term(&c.last_agent_msg, t)
        })
    };

    let should_load_body = if title_matches || meta_matches {
        true
    } else if matches!(c.runtime.as_str(), "claude" | "codex" | "pi")
        || (c.runtime == "antigravity" && c.path.ends_with(".jsonl"))
    {
        raw_file_might_contain_all(&c.path, terms, Some(cancel))
    } else {
        !c.path.is_empty()
    };

    if !should_load_body || cancel.load(Ordering::Relaxed) {
        return None;
    }

    let mut total_hits = 0usize;
    let mut lines: Vec<FulltextLine> = Vec::new();

    if !c.path.is_empty() {
        if let Ok(conv) = seshkit_core::commands::read_history(&c.runtime, &c.id, &c.path, false) {
            let (hits, matched_lines) = match_conversation_lines(&conv, terms, max_lines);
            total_hits = hits;
            lines = matched_lines;
        }
    }

    if total_hits == 0 && (title_matches || meta_matches) {
        let (fallback_role, fallback_src) = choose_matching_meta_fallback(
            &[
                ("title", c.title.as_str()),
                ("user", c.first_user_msg.as_str()),
                ("user", c.last_user_msg.as_str()),
                ("assistant", c.last_agent_msg.as_str()),
                ("title", c.cwd.as_str()),
                ("title", c.id.as_str()),
            ],
            terms,
            c.title.as_str(),
        );
        let (snippet, spans) = build_fulltext_snippet_and_spans(fallback_src, terms, 220);
        total_hits = 1;
        lines.push(FulltextLine {
            role: fallback_role.to_string(),
            text: snippet,
            spans,
            ts: Some(c.mtime),
            msg_index: None,
        });
    }

    if total_hits == 0 {
        return None;
    }

    let mut score = (total_hits.min(20) as i32) * 10;
    if title_matches {
        score += 60;
    }
    if c.live {
        score += 10;
    }

    let short_id: String = c.id.chars().take(8).collect();
    Some(FulltextSessionMatch {
        key: c.key.clone(),
        runtime: c.runtime.clone(),
        id: c.id.clone(),
        short_id,
        title: c.title.clone(),
        cwd: c.cwd.clone(),
        cwd_display: c.cwd.clone(),
        mtime: c.mtime,
        total_hits,
        lines,
        score,
    })
}

/// Parallel, cancellable full-text search over an already-loaded session catalog (e.g. from TUI).
/// Skips redundant 12s+ `scan_sessions()` discovery and aborts promptly when `cancel` is set.
pub fn search_fulltext_candidates(
    candidates: &[FulltextCandidate],
    query: &str,
    top: usize,
    max_lines_per_session: usize,
    cancel: &AtomicBool,
) -> Vec<FulltextSessionMatch> {
    let terms = split_terms(query);
    if terms.is_empty() || top == 0 || candidates.is_empty() || cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let max_lines = max_lines_per_session.clamp(1, 20);
    let workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 6))
        .unwrap_or(4)
        .min(candidates.len());

    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    let mut matches: Vec<FulltextSessionMatch> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let terms_ref = &terms;
            let next_ref = &next_idx;
            handles.push(scope.spawn(move || {
                let mut local = Vec::new();
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let i = next_ref.fetch_add(1, Ordering::Relaxed);
                    if i >= candidates.len() {
                        break;
                    }
                    let c = &candidates[i];
                    if !is_active_search_runtime(&c.runtime) {
                        continue;
                    }
                    if let Some(m) = search_one_candidate(c, terms_ref, max_lines, cancel) {
                        local.push(m);
                    }
                }
                local
            }));
        }
        let mut combined = Vec::new();
        for h in handles {
            if let Ok(part) = h.join() {
                combined.extend(part);
            }
        }
        combined
    });

    if cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }

    matches.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.total_hits.cmp(&a.total_hits))
            .then_with(|| b.mtime.total_cmp(&a.mtime))
            .then_with(|| a.key.cmp(&b.key))
    });
    matches.truncate(top);
    matches
}

/// Extracts matching `FulltextLine` entries from a parsed conversation.
pub fn match_conversation_lines(
    messages: &[ConversationMessage],
    terms: &[String],
    max_lines: usize,
) -> (usize, Vec<FulltextLine>) {
    let mut total_hits = 0usize;
    let mut lines = Vec::new();

    for (idx, msg) in messages.iter().enumerate() {
        if msg.text.trim().is_empty() {
            continue;
        }
        if text_contains_all_terms(&msg.text, terms) {
            total_hits += 1;
            if lines.len() < max_lines {
                let (snippet, spans) = build_fulltext_snippet_and_spans(&msg.text, terms, 220);
                lines.push(FulltextLine {
                    role: msg.role.to_string(),
                    text: snippet,
                    spans,
                    ts: msg.timestamp,
                    msg_index: Some(idx + 1),
                });
            }
        }
    }

    (total_hits, lines)
}

/// Performs real full-text conversation search across active runtimes using `seshkit-core`.
///
/// Enforces the 6-runtime allowlist (excluding dormant `kimi`), parses real conversation
/// histories, and returns matched message excerpts with exact character `spans`, real `role`,
/// and accurate `total_hits`.
pub fn search_fulltext_in_home(
    home: &Path,
    query: &str,
    runtime_filter: Option<Vec<String>>,
    top: usize,
    max_lines_per_session: usize,
) -> Vec<FulltextSessionMatch> {
    let terms = split_terms(query);
    if terms.is_empty() || top == 0 {
        return Vec::new();
    }
    let max_lines = max_lines_per_session.clamp(1, 20);
    let allowed: HashSet<String> = match runtime_filter {
        Some(rts) => rts
            .into_iter()
            .filter(|r| is_active_search_runtime(r))
            .collect(),
        None => ACTIVE_SEARCH_RUNTIMES
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
    };
    if allowed.is_empty() {
        return Vec::new();
    }

    let opts = ScanOptions {
        limit: 200,
        include_missing_cwd: true,
        home: home.to_path_buf(),
    };

    let parsers = registered_parsers();
    let active_parsers: Vec<_> = parsers
        .into_iter()
        .filter(|p| allowed.contains(p.id()))
        .collect();

    let mut matches: Vec<FulltextSessionMatch> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(active_parsers.len());
        for parser in active_parsers {
            let opts_ref = &opts;
            let terms_ref = &terms;
            handles.push(scope.spawn(move || {
                let Ok(sessions) = parser.scan_sessions(opts_ref) else {
                    return Vec::new();
                };
                let mut local = Vec::new();
                for session in sessions {
                    let title = session.resolve_title();
                    let title_lower = title.to_lowercase();
                    let title_matches = terms_ref.iter().all(|t| title_lower.contains(t.as_str()));
                    let meta_hay = format!(
                        "{} {} {} {}",
                        session.cwd_display,
                        session.first_user_msg,
                        session.last_user_msg,
                        session.last_agent_msg
                    )
                    .to_lowercase();
                    let meta_matches = terms_ref.iter().all(|t| meta_hay.contains(t.as_str()));

                    let should_load_body = if title_matches || meta_matches {
                        true
                    } else if matches!(session.source.as_str(), "claude" | "codex" | "pi")
                        || (session.source == "antigravity" && session.path.ends_with(".jsonl"))
                    {
                        raw_file_might_contain_all(&session.path, terms_ref, None)
                    } else {
                        true
                    };

                    if !should_load_body {
                        continue;
                    }

                    let mut total_hits = 0usize;
                    let mut lines: Vec<FulltextLine> = Vec::new();

                    if let Some(p) = parser_by_id(&session.source) {
                        if let Ok(conv) = p.load_conversation(&session, false) {
                            let (hits, matched_lines) =
                                match_conversation_lines(&conv, terms_ref, max_lines);
                            total_hits = hits;
                            lines = matched_lines;
                        }
                    }

                    if total_hits == 0 && (title_matches || meta_matches) {
                        let (fallback_role, fallback_src) = choose_matching_meta_fallback(
                            &[
                                ("title", title.as_str()),
                                ("user", session.first_user_msg.as_str()),
                                ("user", session.last_user_msg.as_str()),
                                ("assistant", session.last_agent_msg.as_str()),
                                ("title", session.cwd.as_str()),
                                ("title", session.id.as_str()),
                            ],
                            terms_ref,
                            title.as_str(),
                        );
                        let (snippet, spans) =
                            build_fulltext_snippet_and_spans(fallback_src, terms_ref, 220);
                        total_hits = 1;
                        lines.push(FulltextLine {
                            role: fallback_role.to_string(),
                            text: snippet,
                            spans,
                            ts: Some(session.mtime),
                            msg_index: None,
                        });
                    }

                    if total_hits == 0 {
                        continue;
                    }

                    let mut score = (total_hits.min(20) as i32) * 10;
                    if title_matches {
                        score += 60;
                    }
                    if session.live {
                        score += 10;
                    }

                    local.push(FulltextSessionMatch {
                        key: session.key(),
                        runtime: session.source.clone(),
                        id: session.id.clone(),
                        short_id: session.short_id.clone(),
                        title,
                        cwd: session.cwd.clone(),
                        cwd_display: session.cwd_display.clone(),
                        mtime: session.mtime,
                        total_hits,
                        lines,
                        score,
                    });
                }
                local
            }));
        }
        let mut combined = Vec::new();
        for h in handles {
            if let Ok(part) = h.join() {
                combined.extend(part);
            }
        }
        combined
    });

    matches.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.total_hits.cmp(&a.total_hits))
            .then_with(|| b.mtime.total_cmp(&a.mtime))
            .then_with(|| a.key.cmp(&b.key))
    });
    matches.truncate(top);
    matches
}

pub fn search_fulltext(
    query: &str,
    runtime_filter: Option<Vec<String>>,
    top: usize,
    max_lines_per_session: usize,
) -> Vec<FulltextSessionMatch> {
    search_fulltext_in_home(
        &home_dir(),
        query,
        runtime_filter,
        top,
        max_lines_per_session,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn scores_title_matches_higher_than_excerpt_matches() {
        let mk = |id: &str, title: &str, agent: &str| SnapshotSession {
            source: "codex".into(),
            id: id.into(),
            short_id: id.into(),
            keepalive_name: None,
            path: String::new(),
            cwd: "/tmp/demo".into(),
            cwd_display: "/tmp/demo".into(),
            mtime: 100.0,
            display_time: "now".into(),
            time_source: "event".into(),
            event_time: Some(100.0),
            file_mtime: 100.0,
            size_bytes: 10,
            size_kb: 0.1,
            native_title: Some(title.into()),
            fallback_title: title.into(),
            status_tag: String::new(),
            completion_id: String::new(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
            live: false,
            pid: None,
            pid_started_at: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: agent.into(),
            last_msg_role: None,
            loop_count: None,
            viewed_at: None,
        };
        let (s1, f1) = score_session(&mk("a", "Fix auth lock", ""), "auth").unwrap();
        let (s2, f2) = score_session(&mk("b", "Other", "Updated auth lock"), "auth").unwrap();
        assert!(s1 > s2);
        assert_eq!(f1, vec!["title"]);
        assert_eq!(f2, vec!["last_agent"]);
    }

    #[test]
    fn fulltext_snippet_and_spans_handle_unicode_and_truncation() {
        let terms = split_terms("插件 bridge");
        let text = "前面有很多无关的中文说明文字用于测试截断逻辑，接着我们实现了 Rust 版本的插件 RPC Bridge 支持事件推送，后面还有更多细节。";
        let (snippet, spans) = build_fulltext_snippet_and_spans(text, &terms, 80);
        assert!(!spans.is_empty());
        let chars: Vec<char> = snippet.chars().collect();
        for [s, e] in &spans {
            let slice: String = chars[*s..*e].iter().collect();
            let low = slice.to_lowercase();
            assert!(
                low == "插件" || low == "bridge",
                "unexpected span slice: {slice}"
            );
        }
    }

    #[test]
    fn match_conversation_lines_returns_real_roles_spans_and_total_hits() {
        let msgs = vec![
            ConversationMessage {
                role: "user",
                text: "Please check the QuantumFlux capacitor config".into(),
                timestamp: Some(1000.0),
            },
            ConversationMessage {
                role: "assistant",
                text: "Unrelated status output".into(),
                timestamp: Some(1001.0),
            },
            ConversationMessage {
                role: "assistant",
                text: "Fixed QuantumFlux capacitor in worker.rs".into(),
                timestamp: Some(1002.0),
            },
        ];
        let terms = split_terms("quantumflux");
        let (total_hits, lines) = match_conversation_lines(&msgs, &terms, 5);
        assert_eq!(total_hits, 2);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].role, "user");
        assert_eq!(lines[0].msg_index, Some(1));
        assert!(!lines[0].spans.is_empty());
        assert_eq!(lines[1].role, "assistant");
        assert_eq!(lines[1].msg_index, Some(3));
        assert!(!lines[1].spans.is_empty());
    }

    #[test]
    fn search_fulltext_in_home_finds_deep_claude_messages_and_excludes_kimi() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fake_home = std::env::temp_dir().join(format!("corral-search-ft-{nanos}"));
        let proj = fake_home.join(".claude/projects/-tmp-demo");
        std::fs::create_dir_all(&proj).unwrap();
        let session_file = proj.join("11111111-2222-3333-4444-555555555555.jsonl");
        let jsonl = [
            r#"{"type":"user","timestamp":"2026-12-05T10:00:00Z","cwd":"/tmp/demo","message":{"role":"user","content":"Hello initial prompt"}}"#,
            r#"{"type":"assistant","timestamp":"2026-12-05T10:00:05Z","cwd":"/tmp/demo","message":{"role":"assistant","content":"Sure, looking into it."}}"#,
            r#"{"type":"user","timestamp":"2026-12-05T10:01:00Z","cwd":"/tmp/demo","message":{"role":"user","content":"Deep body needle: ZephyrProtocolV9 failed handshake"}}"#,
            r#"{"type":"assistant","timestamp":"2026-12-05T10:01:10Z","cwd":"/tmp/demo","message":{"role":"assistant","content":[{"type":"text","text":"Patched ZephyrProtocolV9 handshake framing."}]}}"#,
        ]
        .join("\n") + "\n";
        std::fs::write(&session_file, jsonl).unwrap();

        let hits = search_fulltext_in_home(&fake_home, "ZephyrProtocolV9", None, 10, 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].runtime, "claude");
        assert_eq!(hits[0].total_hits, 2, "lines={:?}", hits[0].lines);
        assert_eq!(hits[0].lines.len(), 2);
        assert_eq!(hits[0].lines[0].role, "user");
        assert_eq!(hits[0].lines[1].role, "assistant");
        assert!(!hits[0].lines[0].spans.is_empty());
        assert!(!hits[0].lines[1].spans.is_empty());

        // Requesting dormant kimi returns empty
        let kimi_hits = search_fulltext_in_home(
            &fake_home,
            "ZephyrProtocolV9",
            Some(vec!["kimi".into()]),
            10,
            5,
        );
        assert!(kimi_hits.is_empty());

        let _ = std::fs::remove_dir_all(&fake_home);
    }

    #[test]
    fn raw_prefilter_rejects_ansi_escape_false_positives_and_matches_unicode_escape() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-prefilter-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        let ansi_file = dir.join("ansi.jsonl");
        std::fs::write(&ansi_file, r#"{"text":"build \u001b[32mgreen\u001b[0m"}"#).unwrap();

        let escaped_cjk_file = dir.join("escaped_cjk.jsonl");
        std::fs::write(&escaped_cjk_file, r#"{"text":"\u7b2c\u4e8c\u884c"}"#).unwrap();

        let utf8_cjk_file = dir.join("utf8_cjk.jsonl");
        std::fs::write(&utf8_cjk_file, r#"{"text":"项目移到第二行"}"#).unwrap();

        let terms = split_terms("第二行");
        assert!(
            !raw_file_might_contain_all(ansi_file.to_str().unwrap(), &terms, None),
            "ASCII \\u001b must not trigger CJK prefilter false positive"
        );
        assert!(
            raw_file_might_contain_all(escaped_cjk_file.to_str().unwrap(), &terms, None),
            "escaped \\u7b2c must pass prefilter"
        );
        assert!(
            raw_file_might_contain_all(utf8_cjk_file.to_str().unwrap(), &terms, None),
            "UTF-8 CJK must pass prefilter"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
