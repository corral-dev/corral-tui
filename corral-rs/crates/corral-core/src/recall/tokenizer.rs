//! Dual-stream tokenizer for mixed CJK + English + Code session transcripts.
//!
//! Produces space-separated tokens suitable for SQLite FTS5 (`unicode61`) indexing
//! and querying:
//! - Preserves exact code identifiers, file paths, CLI flags, and error codes.
//! - Splits `snake_case`, `kebab-case`, `camelCase`, `PascalCase`, and path segments.
//! - Emits overlapping CJK bigrams for Han runs (`len >= 2`), and unigrams for single Han chars.
//! - Classifies query intent (`ExactSymbol` vs `Mixed` vs `Conceptual`) to drive
//!   query-adaptive RRF weighting between BM25 and Dense semantic retrieval.

use std::collections::HashSet;

/// Query intent profile used to dynamically balance BM25 vs Dense weights.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryProfile {
    /// Dominated by exact identifiers, file paths, flags, hex hashes, or error codes.
    ExactSymbol,
    /// Natural-language conceptual or cross-lingual query with minimal code syntax.
    Conceptual,
    /// Mixed natural language + technical terms (most common in bilingual agent tasks).
    Mixed,
}

impl QueryProfile {
    /// Returns `(w_bm25, w_dense)` for weighted Reciprocal Rank Fusion.
    pub fn rrf_weights(self) -> (f64, f64) {
        match self {
            Self::ExactSymbol => (1.6, 0.4),
            Self::Mixed => (1.2, 0.8),
            Self::Conceptual => (0.9, 1.1),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ExactSymbol => "exact_symbol",
            Self::Mixed => "mixed",
            Self::Conceptual => "conceptual",
        }
    }
}

#[inline]
pub fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x20000..=0x2A6DF
            | 0x2A700..=0x2B73F
            | 0x2B740..=0x2B81F
            | 0x2B820..=0x2CEAF
    )
}

#[inline]
fn is_code_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | ':')
}

/// Splits an ASCII word into camelCase / PascalCase / numeric sub-tokens.
fn split_camel_and_digits(part: &str, out: &mut Vec<String>) {
    let bytes = part.as_bytes();
    if bytes.is_empty() {
        return;
    }
    let mut start = 0usize;
    for i in 1..bytes.len() {
        let prev = bytes[i - 1];
        let curr = bytes[i];
        let next = bytes.get(i + 1).copied();

        let boundary = (prev.is_ascii_lowercase() && curr.is_ascii_uppercase())
            || (prev.is_ascii_uppercase()
                && curr.is_ascii_uppercase()
                && next.is_some_and(|n| n.is_ascii_lowercase()))
            || (prev.is_ascii_alphabetic() && curr.is_ascii_digit())
            || (prev.is_ascii_digit() && curr.is_ascii_alphabetic());

        if boundary {
            let sub = &part[start..i];
            if sub.len() >= 2 {
                out.push(sub.to_ascii_lowercase());
            }
            start = i;
        }
    }
    let tail = &part[start..];
    if tail.len() >= 2 {
        out.push(tail.to_ascii_lowercase());
    }
}

/// Tokenizes text into a vector of normalized index tokens (CJK bigrams + code/sub-tokens).
pub fn tokenize_cjk_code_vec(text: &str) -> Vec<String> {
    let mut tokens = Vec::with_capacity(text.len() / 3 + 8);
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if is_cjk(ch) {
            let start = i;
            while i < chars.len() && is_cjk(chars[i]) {
                i += 1;
            }
            let run = &chars[start..i];
            if run.len() == 1 {
                tokens.push(run[0].to_string());
            } else {
                for w in run.windows(2) {
                    let mut bg = String::with_capacity(8);
                    bg.push(w[0]);
                    bg.push(w[1]);
                    tokens.push(bg);
                }
            }
        } else if is_code_char(ch) {
            let start = i;
            while i < chars.len() && is_code_char(chars[i]) {
                i += 1;
            }
            let raw: String = chars[start..i].iter().collect();
            let trimmed = raw.trim_matches(['.', '/', ':', '-', '_']);
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            // Keep full identifier/path/flag if meaningful
            if lower.len() >= 2 {
                tokens.push(lower.clone());
            }
            // Split by code delimiters and camelCase
            let mut sub_buf = Vec::new();
            for part in trimmed.split(['_', '-', '.', '/', ':']) {
                if part.is_empty() {
                    continue;
                }
                split_camel_and_digits(part, &mut sub_buf);
            }
            for sub in sub_buf {
                if sub != lower {
                    tokens.push(sub);
                }
            }
        } else {
            i += 1;
        }
    }

    tokens
}

/// Tokenizes text into a space-joined string ready for SQLite FTS5 ingestion.
pub fn tokenize_cjk_code(text: &str) -> String {
    tokenize_cjk_code_vec(text).join(" ")
}

/// Builds a safe SQLite FTS5 `MATCH` expression from a raw user/agent query.
///
/// Uses deduplicated quoted terms combined with `OR` so partial matches still score
/// via BM25 while multi-term matches naturally rank higher.
pub fn build_fts5_query(raw_query: &str, max_terms: usize) -> Option<String> {
    let raw_tokens = tokenize_cjk_code_vec(raw_query);
    if raw_tokens.is_empty() {
        return None;
    }
    let mut seen = HashSet::new();
    let mut parts = Vec::new();
    for tok in raw_tokens {
        if tok.is_empty() || !seen.insert(tok.clone()) {
            continue;
        }
        // Escape any embedded double quotes for FTS5 phrase safety
        let escaped = tok.replace('"', "\"\"");
        parts.push(format!("\"{escaped}\""));
        if parts.len() >= max_terms {
            break;
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" OR "))
    }
}

/// Classifies the query into `ExactSymbol`, `Conceptual`, or `Mixed`.
pub fn classify_query(raw_query: &str) -> QueryProfile {
    let trimmed = raw_query.trim();
    if trimmed.is_empty() {
        return QueryProfile::Mixed;
    }

    let cjk_count = trimmed.chars().filter(|&c| is_cjk(c)).count();
    let total_non_ws = trimmed
        .chars()
        .filter(|c| !c.is_whitespace())
        .count()
        .max(1);
    let cjk_ratio = cjk_count as f64 / total_non_ws as f64;

    let words: Vec<&str> = trimmed.split_whitespace().collect();
    let mut symbol_like_words = 0usize;
    for w in &words {
        let has_code_punct = w.contains('_')
            || w.contains('/')
            || w.contains("::")
            || w.starts_with("--")
            || (w.contains('.') && !w.ends_with('.'))
            || (w.contains('-') && w.chars().any(|c| c.is_ascii_alphanumeric()));
        // Require len >= 6 for camelCase symbols so brand names like "iOS" / "macOS" don't trip ExactSymbol.
        let has_camel = w.len() >= 6
            && w.chars().any(|c| c.is_ascii_lowercase())
            && w.chars().skip(1).any(|c| c.is_ascii_uppercase());
        // Require underscore or len >= 6 for ALL_CAPS error/constant codes so common acronyms
        // ("TUI", "API", "CLI", "VPN", "MCP", "SQL") stay Mixed/Conceptual.
        let is_all_caps_code = (w.contains('_') || w.len() >= 6)
            && w.chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        if has_code_punct || has_camel || is_all_caps_code {
            symbol_like_words += 1;
        }
    }

    let has_ascii_word = words
        .iter()
        .any(|w| w.len() >= 2 && w.chars().all(|c| c.is_ascii_alphanumeric()));

    if symbol_like_words > 0 && (symbol_like_words * 2 >= words.len() || cjk_ratio < 0.25) {
        QueryProfile::ExactSymbol
    } else if symbol_like_words == 0
        && ((cjk_ratio >= 0.45 && !has_ascii_word) || (cjk_count == 0 && words.len() >= 4))
    {
        QueryProfile::Conceptual
    } else {
        QueryProfile::Mixed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizes_cjk_bigrams_and_camel_snake_code() {
        let toks = tokenize_cjk_code_vec("修复 CoreMLExecutionProvider 和 search_index.rs 报错");
        assert!(toks.contains(&"修复".to_string()));
        assert!(toks.contains(&"报错".to_string()));
        assert!(toks.contains(&"coremlexecutionprovider".to_string()));
        assert!(toks.contains(&"core".to_string()));
        assert!(toks.contains(&"ml".to_string()));
        assert!(toks.contains(&"execution".to_string()));
        assert!(toks.contains(&"provider".to_string()));
        assert!(toks.contains(&"search_index.rs".to_string()));
        assert!(toks.contains(&"search".to_string()));
        assert!(toks.contains(&"index".to_string()));
    }

    #[test]
    fn classifies_exact_symbol_vs_conceptual() {
        assert_eq!(
            classify_query("CoreMLExecutionProvider search_index.sqlite3"),
            QueryProfile::ExactSymbol
        );
        assert_eq!(
            classify_query("之前怎么解决终端渲染闪烁和卡顿的问题"),
            QueryProfile::Conceptual
        );
        assert_eq!(
            classify_query("tmux 分屏为什么会丢焦点"),
            QueryProfile::Mixed
        );
        assert_eq!(
            classify_query("iOS 客户端远程中继断连重连卡死"),
            QueryProfile::Mixed
        );
        assert_eq!(
            classify_query("TUI terminal flickering scroll lag"),
            QueryProfile::Conceptual
        );
        assert_eq!(
            classify_query("ENOTEMPTY directory not empty"),
            QueryProfile::ExactSymbol
        );
    }

    #[test]
    fn builds_safe_fts5_or_query() {
        let q = build_fts5_query("App Store 审核 \"sandbox\"", 16).unwrap();
        assert!(q.contains("\"app\""));
        assert!(q.contains("\"审核\""));
        assert!(q.contains("\"sandbox\""));
        assert!(q.contains(" OR "));
    }
}
