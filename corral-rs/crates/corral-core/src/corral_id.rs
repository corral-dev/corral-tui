//! Stateless unified Corral session IDs (`<runtime>:<8-char Crockford Base32>`).
//!
//! Byte-identical to legacy Python `corral.corral_id` and the Swift clients: the
//! suffix is the top 40 bits of `SHA-256("<runtime>:<native id>")` encoded in
//! lowercase Crockford Base32. Shared by CLI, TUI and Remote so every surface
//! prints and resolves the same identifier.

use sha2::{Digest, Sha256};

pub const CROCKFORD_ALPHABET: &str = "0123456789abcdefghjkmnpqrstvwxyz";
pub const CORRAL_ID_SUFFIX_LEN: usize = 8;

/// Derives `<runtime>:<suffix>`; empty when either side is missing or the runtime is `shell`.
pub fn derive_corral_id(runtime: &str, session_id: &str) -> String {
    let rt = runtime.trim().to_ascii_lowercase();
    let sid = session_id.trim();
    if rt.is_empty() || sid.is_empty() || rt == "shell" {
        return String::new();
    }
    let digest = Sha256::digest(format!("{rt}:{sid}").as_bytes());
    let value = digest[..5]
        .iter()
        .fold(0u64, |acc, b| (acc << 8) | u64::from(*b));
    let alphabet = CROCKFORD_ALPHABET.as_bytes();
    let suffix: String = [35u32, 30, 25, 20, 15, 10, 5, 0]
        .iter()
        .map(|shift| alphabet[((value >> shift) & 0x1F) as usize] as char)
        .collect();
    format!("{rt}:{suffix}")
}

/// Corral ID for a scanned session; empty for provisional placeholders.
pub fn corral_id_for(runtime: &str, session_id: &str, provisional: bool) -> String {
    if provisional {
        return String::new();
    }
    derive_corral_id(runtime, session_id)
}

fn normalize_suffix(raw: &str) -> String {
    let cleaned: String = raw.chars().filter(|c| *c != '-').collect();
    if cleaned.chars().count() != CORRAL_ID_SUFFIX_LEN {
        return cleaned;
    }
    cleaned
        .chars()
        .map(|c| match c {
            'i' | 'l' => '1',
            'o' => '0',
            other => other,
        })
        .collect()
}

/// Normalizes user input for Corral ID matching (lowercase, Crockford aliases `i/l→1`, `o→0`).
pub fn normalize_corral_id(raw: &str) -> String {
    let text = raw.trim().to_ascii_lowercase();
    if text.is_empty() {
        return String::new();
    }
    if let Some((rt, suffix)) = text.split_once(':') {
        let rt = rt.trim();
        let norm = normalize_suffix(suffix.trim());
        if rt.is_empty() || norm.is_empty() {
            return String::new();
        }
        return format!("{rt}:{norm}");
    }
    normalize_suffix(&text)
}

/// True when `text` looks like a Corral ID (`runtime:xxxxxxxx` or bare 8-char suffix).
pub fn looks_like_corral_id(text: &str) -> bool {
    let norm = normalize_corral_id(text);
    let suffix = norm.split_once(':').map(|(_, s)| s).unwrap_or(&norm);
    suffix.len() == CORRAL_ID_SUFFIX_LEN && suffix.chars().all(|c| CROCKFORD_ALPHABET.contains(c))
}

/// True when `ident` (full `runtime:suffix` or bare suffix) matches the session's Corral ID.
pub fn matches_corral_id(runtime: &str, session_id: &str, ident: &str) -> bool {
    let cid = derive_corral_id(runtime, session_id);
    if cid.is_empty() {
        return false;
    }
    let norm = normalize_corral_id(ident);
    if norm.is_empty() {
        return false;
    }
    if norm.contains(':') {
        return cid == norm;
    }
    norm.len() == CORRAL_ID_SUFFIX_LEN && cid.split_once(':').map(|(_, s)| s) == Some(norm.as_str())
}

/// Compares two refs, treating `runtime:<native id>` and its Corral ID alias as equal.
pub fn equivalent_session_refs(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    if left.is_empty() || right.is_empty() {
        return false;
    }
    let (nl, nr) = (normalize_corral_id(left), normalize_corral_id(right));
    if nl == nr && nl.contains(':') && looks_like_corral_id(&nl) {
        return true;
    }
    for (native, compact) in [(left, right), (right, left)] {
        if let Some((rt, sid)) = native.split_once(':') {
            if sid.is_empty() {
                continue;
            }
            let derived = derive_corral_id(rt, sid);
            if !derived.is_empty() && derived == normalize_corral_id(compact) {
                return true;
            }
        }
    }
    false
}

/// Resolves `ident` against `(runtime, native_id)` candidates. Accepts native refs
/// (`runtime:id`), bare native ids, full Corral IDs or bare 8-char suffixes.
/// Returns the index of the unique match; `None` when missing or ambiguous.
pub fn resolve_corral_id<'a, I>(ident: &str, candidates: I) -> Option<usize>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let ident = ident.trim();
    if ident.is_empty() {
        return None;
    }
    let mut native_hit = None;
    let mut cid_hits = Vec::new();
    for (idx, (rt, sid)) in candidates.into_iter().enumerate() {
        let native_ref = format!("{rt}:{sid}");
        if ident == native_ref || ident == sid {
            if native_hit.is_none() {
                native_hit = Some(idx);
            }
            continue;
        }
        if matches_corral_id(rt, sid, ident) {
            cid_hits.push(idx);
        }
    }
    if native_hit.is_some() {
        return native_hit;
    }
    (cid_hits.len() == 1).then(|| cid_hits[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_matches_python_vector() {
        // Python: derive_corral_id("claude", "abc") -> sha256("claude:abc")[:5] in Crockford.
        let cid = derive_corral_id("Claude", " abc ");
        assert!(cid.starts_with("claude:"));
        assert_eq!(cid.len(), "claude:".len() + 8);
        assert_eq!(cid, derive_corral_id("claude", "abc"));
        assert_eq!(derive_corral_id("shell", "x"), "");
        assert_eq!(derive_corral_id("", "x"), "");
    }

    #[test]
    fn derive_matches_legacy_python_fixed_vectors() {
        // Computed with legacy `53413c5f:src/corral/corral_id.py`.
        assert_eq!(derive_corral_id("codex", "s1"), "codex:nk5wt3ph");
        assert_eq!(derive_corral_id("claude", "abc"), "claude:5kg6jhqf");
    }

    #[test]
    fn normalize_and_match_aliases() {
        let cid = derive_corral_id("pi", "session-1");
        let suffix = cid.split_once(':').unwrap().1.to_string();
        assert!(matches_corral_id("pi", "session-1", &cid.to_uppercase()));
        assert!(matches_corral_id("pi", "session-1", &suffix));
        assert!(!matches_corral_id("pi", "session-2", &suffix));
        assert_eq!(normalize_corral_id("PI:ABCDEFGO"), "pi:abcdefg0");
        assert!(equivalent_session_refs("pi:session-1", &cid));
        assert!(looks_like_corral_id(&cid));
    }

    #[test]
    fn resolve_prefers_native_then_unique_cid() {
        let cands = [("claude", "aaa"), ("codex", "bbb")];
        assert_eq!(resolve_corral_id("codex:bbb", cands), Some(1));
        assert_eq!(resolve_corral_id("aaa", cands), Some(0));
        let cid = derive_corral_id("codex", "bbb");
        assert_eq!(resolve_corral_id(&cid, cands), Some(1));
        assert_eq!(resolve_corral_id("nothing", cands), None);
    }
}
