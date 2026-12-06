//! Fast Unicode-aware subsequence fuzzy matcher with Helix/fzf-style scoring
//! and matched character indices for inline highlighting.
//!
//! Includes a pre-parsed `FuzzyQuery` and zero-allocation ASCII fast paths so
//! filtering 1,000+ sessions on every keystroke stays sub-millisecond.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FuzzyMatch {
    pub score: i32,
    /// Character indices (in `text.chars()`) that matched the query.
    pub indices: Vec<usize>,
}

/// Pre-tokenized, pre-lowercased fuzzy query reusable across many candidate strings.
#[derive(Clone, Debug)]
pub struct FuzzyQuery {
    tokens: Vec<QueryToken>,
    all_ascii: bool,
}

#[derive(Clone, Debug)]
struct QueryToken {
    chars: Vec<char>,
    ascii_bytes: Vec<u8>,
}

impl FuzzyQuery {
    pub fn new(query: &str) -> Self {
        let q_trimmed = query.trim();
        let mut tokens = Vec::new();
        let mut all_ascii = true;
        for raw in q_trimmed.split_whitespace() {
            let chars: Vec<char> = raw
                .chars()
                .map(|c| c.to_lowercase().next().unwrap_or(c))
                .collect();
            if chars.is_empty() {
                continue;
            }
            let tok_ascii = raw.is_ascii();
            if !tok_ascii {
                all_ascii = false;
            }
            let ascii_bytes = if tok_ascii {
                raw.bytes().map(|b| b.to_ascii_lowercase()).collect()
            } else {
                Vec::new()
            };
            tokens.push(QueryToken { chars, ascii_bytes });
        }
        Self { tokens, all_ascii }
    }

    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    /// Matches `self` against `text`, returning score + matched char indices.
    pub fn match_text(&self, text: &str) -> Option<FuzzyMatch> {
        if self.is_empty() {
            return Some(FuzzyMatch {
                score: 0,
                indices: Vec::new(),
            });
        }
        if self.all_ascii && text.is_ascii() {
            return self.match_ascii(text.as_bytes(), true);
        }
        self.match_unicode(text, true)
    }

    /// Matches `self` against `text`, returning only the score (zero `indices` allocation).
    pub fn score_only(&self, text: &str) -> Option<i32> {
        if self.tokens.is_empty() {
            return Some(0);
        }
        if self.all_ascii && text.is_ascii() {
            return self.match_ascii(text.as_bytes(), false).map(|m| m.score);
        }
        self.match_unicode(text, false).map(|m| m.score)
    }

    /// Matches `self` across multiple text fields (each token must match at least one field)
    /// without concatenating fields into a temporary `String`.
    pub fn score_fields(&self, fields: &[&str]) -> Option<i32> {
        if self.tokens.is_empty() {
            return Some(0);
        }
        let mut total = 0i32;
        for tok in &self.tokens {
            let mut best: Option<i32> = None;
            for &field in fields {
                if field.is_empty() {
                    continue;
                }
                let s = if !tok.ascii_bytes.is_empty() && field.is_ascii() {
                    match_single_token_ascii(&tok.ascii_bytes, field.as_bytes(), None)
                } else {
                    let orig: Vec<char> = field.chars().collect();
                    let lower: Vec<char> = orig
                        .iter()
                        .map(|c| c.to_lowercase().next().unwrap_or(*c))
                        .collect();
                    match_single_token_chars(&tok.chars, &orig, &lower, None)
                };
                if let Some(sc) = s {
                    best = Some(best.map_or(sc, |b| b.max(sc)));
                }
            }
            total += best?;
        }
        Some(total)
    }

    /// Fast case-insensitive literal substring check across all tokens (used for cached
    /// conversation bodies without allocating a giant concatenated haystack or `Vec<char>`).
    pub fn contains_all_literal(&self, text: &str) -> bool {
        if self.tokens.is_empty() {
            return true;
        }
        if self.all_ascii {
            let hay = text.as_bytes();
            return self
                .tokens
                .iter()
                .all(|t| find_ascii_ci(hay, &t.ascii_bytes).is_some());
        }
        let lower = text.to_lowercase();
        self.tokens.iter().all(|t| {
            let needle: String = t.chars.iter().collect();
            lower.contains(&needle)
        })
    }

    fn match_ascii(&self, bytes: &[u8], collect_indices: bool) -> Option<FuzzyMatch> {
        let mut total_score = 0i32;
        let mut all_indices = if collect_indices {
            Vec::with_capacity(self.tokens.iter().map(|t| t.ascii_bytes.len()).sum())
        } else {
            Vec::new()
        };
        for tok in &self.tokens {
            let idx_slot = collect_indices.then_some(&mut all_indices);
            let sc = match_single_token_ascii(&tok.ascii_bytes, bytes, idx_slot)?;
            total_score += sc;
        }
        if collect_indices && self.tokens.len() > 1 {
            all_indices.sort_unstable();
            all_indices.dedup();
        }
        Some(FuzzyMatch {
            score: total_score,
            indices: all_indices,
        })
    }

    fn match_unicode(&self, text: &str, collect_indices: bool) -> Option<FuzzyMatch> {
        let text_chars: Vec<char> = text.chars().collect();
        let text_lower: Vec<char> = text_chars
            .iter()
            .map(|c| c.to_lowercase().next().unwrap_or(*c))
            .collect();

        let mut total_score = 0i32;
        let mut all_indices = if collect_indices {
            Vec::with_capacity(self.tokens.iter().map(|t| t.chars.len()).sum())
        } else {
            Vec::new()
        };
        for tok in &self.tokens {
            let idx_slot = collect_indices.then_some(&mut all_indices);
            let sc = match_single_token_chars(&tok.chars, &text_chars, &text_lower, idx_slot)?;
            total_score += sc;
        }
        if collect_indices && self.tokens.len() > 1 {
            all_indices.sort_unstable();
            all_indices.dedup();
        }
        Some(FuzzyMatch {
            score: total_score,
            indices: all_indices,
        })
    }
}

/// Matches `query` against `text` using case-insensitive subsequence scoring.
/// Multi-word queries (whitespace-separated tokens) require every token to match.
#[allow(dead_code)]
pub fn fuzzy_match(query: &str, text: &str) -> Option<FuzzyMatch> {
    let q = FuzzyQuery::new(query);
    q.match_text(text)
}

#[inline]
fn find_ascii_ci(hay: &[u8], needle_lower: &[u8]) -> Option<usize> {
    let nlen = needle_lower.len();
    if nlen == 0 {
        return Some(0);
    }
    if nlen > hay.len() {
        return None;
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
                return Some(i);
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
                return Some(i);
            }
            pos = i + 1;
        }
    }
    None
}

#[inline]
fn is_word_boundary_ascii(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    let cur = bytes[idx];
    matches!(prev, b' ' | b'/' | b'-' | b'_' | b':' | b'.' | b'(' | b'[')
        || (prev.is_ascii_lowercase() && cur.is_ascii_uppercase())
}

fn match_single_token_ascii(
    needle: &[u8],
    orig: &[u8],
    mut out_indices: Option<&mut Vec<usize>>,
) -> Option<i32> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > orig.len() {
        return None;
    }

    // Fast path: contiguous case-insensitive substring match
    if let Some(pos) = find_ascii_ci(orig, needle) {
        let mut score = 100 + (needle.len() as i32 * 12);
        if pos == 0 {
            score += 40;
        } else if is_word_boundary_ascii(orig, pos) {
            score += 28;
        }
        score -= (pos as i32).min(40);
        if let Some(indices) = out_indices {
            indices.extend(pos..pos + needle.len());
        }
        return Some(score);
    }

    // Quick existence check avoids partial push if a character is absent
    let mut start_from = 0usize;
    let mut score = 0i32;
    let mut prev_idx: Option<usize> = None;
    let saved_len = out_indices.as_ref().map(|v| v.len()).unwrap_or(0);

    for &nc in needle {
        let mut chosen = None;
        let mut first_hit = None;
        for (i, &hb) in orig.iter().enumerate().skip(start_from) {
            if hb.to_ascii_lowercase() == nc {
                if first_hit.is_none() {
                    first_hit = Some(i);
                }
                if prev_idx.is_some_and(|p| i == p + 1) || is_word_boundary_ascii(orig, i) {
                    chosen = Some(i);
                    break;
                }
            }
        }
        let Some(idx) = chosen.or(first_hit) else {
            if let Some(indices) = out_indices {
                indices.truncate(saved_len);
            }
            return None;
        };
        if let Some(indices) = out_indices.as_deref_mut() {
            indices.push(idx);
        }

        score += 10;
        if let Some(p) = prev_idx {
            if idx == p + 1 {
                score += 16;
            } else {
                score -= ((idx - p - 1) as i32).min(12);
            }
        } else if idx == 0 {
            score += 24;
        }
        if is_word_boundary_ascii(orig, idx) {
            score += 18;
        }
        prev_idx = Some(idx);
        start_from = idx + 1;
    }

    score -= (orig.len() as i32 / 8).min(20);
    Some(score)
}

fn match_single_token_chars(
    needle: &[char],
    orig: &[char],
    lower: &[char],
    mut out_indices: Option<&mut Vec<usize>>,
) -> Option<i32> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > lower.len() {
        return None;
    }

    if let Some(pos) = find_subslice(lower, needle) {
        let mut score = 100 + (needle.len() as i32 * 12);
        if pos == 0 {
            score += 40;
        } else if is_word_boundary(orig, pos) {
            score += 28;
        }
        score -= (pos as i32).min(40);
        if let Some(indices) = out_indices {
            indices.extend(pos..pos + needle.len());
        }
        return Some(score);
    }

    let mut start_from = 0usize;
    let mut score = 0i32;
    let mut prev_idx: Option<usize> = None;
    let saved_len = out_indices.as_ref().map(|v| v.len()).unwrap_or(0);

    for &nc in needle {
        let mut chosen = None;
        let mut first_hit = None;
        for (i, &hc) in lower.iter().enumerate().skip(start_from) {
            if hc == nc {
                if first_hit.is_none() {
                    first_hit = Some(i);
                }
                if prev_idx.is_some_and(|p| i == p + 1) || is_word_boundary(orig, i) {
                    chosen = Some(i);
                    break;
                }
            }
        }
        let Some(idx) = chosen.or(first_hit) else {
            if let Some(indices) = out_indices {
                indices.truncate(saved_len);
            }
            return None;
        };
        if let Some(indices) = out_indices.as_deref_mut() {
            indices.push(idx);
        }

        score += 10;
        if let Some(p) = prev_idx {
            if idx == p + 1 {
                score += 16;
            } else {
                score -= ((idx - p - 1) as i32).min(12);
            }
        } else if idx == 0 {
            score += 24;
        }
        if is_word_boundary(orig, idx) {
            score += 18;
        }

        prev_idx = Some(idx);
        start_from = idx + 1;
    }

    score -= (orig.len() as i32 / 8).min(20);
    Some(score)
}

fn find_subslice(hay: &[char], needle: &[char]) -> Option<usize> {
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

fn is_word_boundary(chars: &[char], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = chars[idx - 1];
    let cur = chars[idx];
    matches!(prev, ' ' | '/' | '-' | '_' | ':' | '.' | '(' | '[')
        || (prev.is_lowercase() && cur.is_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_exact_and_boundary_matches_higher() {
        let exact = fuzzy_match("login", "Fix the login race").unwrap();
        let scattered = fuzzy_match("login", "Load global index now").unwrap();
        assert!(exact.score > scattered.score);
        assert_eq!(exact.indices, vec![8, 9, 10, 11, 12]);
    }

    #[test]
    fn matches_camel_case_and_cjk_subsequences() {
        let cc = fuzzy_match("flr", "fixLoginRace").unwrap();
        assert_eq!(cc.indices, vec![0, 3, 8]);
        let cjk = fuzzy_match("终端", "现代 Rust 终端架构").unwrap();
        assert_eq!(cjk.indices, vec![8, 9]);
        assert!(fuzzy_match("xyz", "hello world").is_none());
    }

    #[test]
    fn pre_parsed_query_matches_fields_and_literal_body() {
        let q = FuzzyQuery::new("corral tui");
        assert!(q
            .score_fields(&["corral", "claude", "/Users/dev/tui"])
            .is_some());
        assert!(q.contains_all_literal("Optimizing Corral TUI rendering"));
        assert!(!q.contains_all_literal("Optimizing Corral remote"));
    }
}
