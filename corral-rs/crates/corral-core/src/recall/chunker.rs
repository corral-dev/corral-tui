//! Turn-Pair semantic chunker and pitfall/gotcha signal detector.
//!
//! Splits cleaned `IndexedLine` session transcripts into coherent User+Assistant
//! turn-pair chunks (~1,200 chars max, 150-char overlap for long assistant replies)
//! so both BM25 and dense embeddings capture problem-to-solution pairs without
//! losing long-session details.

use sha2::{Digest, Sha256};

use crate::search_index::IndexedLine;

/// Maximum target character length per chunk.
pub const MAX_CHUNK_CHARS: usize = 1200;
/// Overlap character window when splitting an oversized turn.
pub const OVERLAP_CHARS: usize = 150;
/// Maximum snippet characters returned in search results.
pub const SNIPPET_CHARS: usize = 260;

/// A single indexable chunk derived from a session transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionChunk {
    pub chunk_index: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub role_summary: String,
    pub snippet: String,
    pub full_text: String,
    pub has_pitfall: bool,
    pub content_hash: String,
}

const PITFALL_SIGNALS: &[&str] = &[
    "根因",
    "踩坑",
    "坑点",
    "注意",
    "不要用",
    "避免",
    "绕过",
    "回退",
    "报错",
    "失败",
    "修复",
    "排查",
    "被打回",
    "死锁",
    "崩溃",
    "root cause",
    "workaround",
    "gotcha",
    "pitfall",
    "caveat",
    "regression",
    "mismatch",
    "deadlock",
    "panic",
    "error:",
    "failed",
    "exit code",
    "permission denied",
    "broken",
    "fix:",
];

/// Returns `true` if the chunk text contains strong troubleshooting, pitfall, or fix signals.
pub fn detect_pitfall(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let mut hits = 0usize;
    for sig in PITFALL_SIGNALS {
        if text.contains(sig) || lower.contains(sig) {
            hits += 1;
            if hits >= 1 {
                return true;
            }
        }
    }
    false
}

/// Computes a short deterministic hex digest (24 hex chars) for chunk content.
pub fn chunk_content_hash(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(24);
    for b in &digest[..12] {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

/// Truncates a string to at most `max_chars` Unicode scalar values, collapsing whitespace.
pub fn compact_snippet(text: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(max_chars.min(text.len()) + 4);
    let mut prev_ws = true;
    let mut count = 0usize;
    let mut truncated = false;

    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                if count >= max_chars {
                    truncated = true;
                    break;
                }
                out.push(' ');
                count += 1;
                prev_ws = true;
            }
        } else {
            if count >= max_chars {
                truncated = true;
                break;
            }
            out.push(ch);
            count += 1;
            prev_ws = false;
        }
    }

    let trimmed = out.trim_end();
    if truncated {
        format!("{trimmed}…")
    } else {
        trimmed.to_string()
    }
}

fn is_user_role(role: &str) -> bool {
    matches!(role.to_ascii_lowercase().as_str(), "user" | "human")
}

fn format_line(line: &IndexedLine) -> String {
    let role = if line.role.is_empty() {
        "msg"
    } else {
        line.role.as_str()
    };
    format!("[{role}] {}", line.text.trim())
}

fn split_oversized_text(text: &str, max_chars: usize, overlap_chars: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return vec![text.to_string()];
    }
    let step = max_chars.saturating_sub(overlap_chars).max(1);
    let mut slices = Vec::new();
    let mut start = 0usize;
    while start < chars.len() {
        let end = (start + max_chars).min(chars.len());
        let piece: String = chars[start..end].iter().collect();
        slices.push(piece);
        if end == chars.len() {
            break;
        }
        start += step;
    }
    slices
}

/// Converts a session's `IndexedLine` list into Turn-Pair `SessionChunk`s.
pub fn chunk_session_lines(lines: &[IndexedLine]) -> Vec<SessionChunk> {
    if lines.is_empty() {
        return Vec::new();
    }

    // Group lines into logical Turn-Pairs: each new `user` line after we've seen
    // an assistant/non-user reply starts a new turn-pair.
    let mut raw_groups: Vec<(usize, usize, Vec<&IndexedLine>)> = Vec::new();
    let mut cur_start = 0usize;
    let mut cur_lines: Vec<&IndexedLine> = Vec::new();
    let mut seen_non_user = false;

    for (idx, line) in lines.iter().enumerate() {
        if line.text.trim().is_empty() {
            continue;
        }
        let user = is_user_role(&line.role);
        if user && seen_non_user && !cur_lines.is_empty() {
            raw_groups.push((
                cur_start,
                idx.saturating_sub(1),
                std::mem::take(&mut cur_lines),
            ));
            cur_start = idx;
            seen_non_user = false;
        }
        if cur_lines.is_empty() {
            cur_start = idx;
        }
        if !user {
            seen_non_user = true;
        }
        cur_lines.push(line);
    }
    if !cur_lines.is_empty() {
        raw_groups.push((cur_start, lines.len().saturating_sub(1), cur_lines));
    }

    // Emit chunks respecting MAX_CHUNK_CHARS
    let mut chunks = Vec::new();
    for (start_line, end_line, group) in raw_groups {
        let mut roles = Vec::new();
        let mut combined = String::new();
        for (i, line) in group.iter().enumerate() {
            if !roles.iter().any(|r: &String| r == &line.role) {
                roles.push(line.role.clone());
            }
            if i > 0 {
                combined.push('\n');
            }
            combined.push_str(&format_line(line));
        }
        let role_summary = if roles.is_empty() {
            "mixed".to_string()
        } else {
            roles.join("+")
        };

        for piece in split_oversized_text(&combined, MAX_CHUNK_CHARS, OVERLAP_CHARS) {
            let trimmed = piece.trim();
            if trimmed.is_empty() {
                continue;
            }
            let has_pitfall = detect_pitfall(trimmed);
            let snippet = compact_snippet(trimmed, SNIPPET_CHARS);
            let content_hash = chunk_content_hash(trimmed);
            let chunk_index = chunks.len();
            chunks.push(SessionChunk {
                chunk_index,
                start_line,
                end_line,
                role_summary: role_summary.clone(),
                snippet,
                full_text: trimmed.to_string(),
                has_pitfall,
                content_hash,
            });
        }
    }

    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_line(role: &str, text: &str) -> IndexedLine {
        IndexedLine {
            role: role.to_string(),
            text: text.to_string(),
            ts: None,
            msg_index: None,
        }
    }

    #[test]
    fn groups_turn_pairs_and_detects_pitfalls() {
        let lines = vec![
            mk_line("user", "帮我看下 SQLite 为什么报 database is locked"),
            mk_line(
                "assistant",
                "根因是并发写缺少 BEGIN IMMEDIATE，修复方案是设置 busy_timeout=1500",
            ),
            mk_line("user", "另外怎么改侧栏宽度"),
            mk_line("assistant", "在 sidebar.rs 里调整 layout 约束即可"),
        ];
        let chunks = chunk_session_lines(&lines);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].start_line, 0);
        assert_eq!(chunks[0].end_line, 1);
        assert!(chunks[0].has_pitfall);
        assert_eq!(chunks[1].start_line, 2);
        assert!(!chunks[1].has_pitfall);
    }

    #[test]
    fn splits_long_chunks_with_overlap() {
        let long_text = "a".repeat(2500);
        let lines = vec![mk_line("assistant", &long_text)];
        let chunks = chunk_session_lines(&lines);
        assert!(chunks.len() >= 3);
        assert!(chunks[0].full_text.chars().count() <= MAX_CHUNK_CHARS);
    }
}
