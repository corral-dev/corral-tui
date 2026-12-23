//! Durable content-addressed host archive for local images cited in session history.
//!
//! Agents frequently write screenshots, design previews, and plots to ephemeral
//! locations such as `/tmp` or `$TMPDIR`. After a reboot or cleanup those files
//! vanish even though the session transcript and client caches still reference
//! them. `MediaArchive` stores content-addressed raw image blobs under
//! `~/.cache/corral/media-archive/` (`blobs/<sha256>` + `refs/<key>.json`) with
//! bounded LRU eviction so `corral-remote`'s `media.image` and `media.file` RPCs
//! can keep serving historical images across reboots and across devices.
//!
//! Security invariant: callers MUST verify message containment (that the target
//! message actually references `raw_ref`) before calling `load`.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::paths::{corral_env, corral_env_disabled, home_dir, media_archive_dir};

pub const MAX_ARCHIVE_FILE_BYTES: usize = 20 * 1024 * 1024;
pub const DEFAULT_ARCHIVE_MAX_MB: u64 = 512;
const MAX_ENTRY_AGE_SECS: u64 = 90 * 24 * 60 * 60;
const ACCESS_TOUCH_INTERVAL_SECS: u64 = 60 * 60;
const PRUNE_EVERY_WRITES: u64 = 32;
const PRUNE_INTERVAL_SECS: u64 = 5 * 60;
const MAX_EXTRACTED_REFS_PER_MESSAGE: usize = 32;

const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "heic", "heif", "bmp", "tif", "tiff",
];

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Retrieved image bytes and metadata from the host archive.
#[derive(Debug, Clone)]
pub struct ArchivedMedia {
    pub bytes: Vec<u8>,
    pub sha256: String,
    pub mime: String,
    pub source_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RefRecord {
    blob_sha256: String,
    bytes: u64,
    source_path: String,
    mime: String,
    archived_at: u64,
    last_accessed_at: u64,
    ephemeral: bool,
}

#[derive(Default)]
struct ArchiveState {
    writes_since_prune: u64,
    last_prune_at: Option<Instant>,
}

/// Content-addressed LRU archive for local images cited in session messages.
pub struct MediaArchive {
    root: PathBuf,
    max_bytes: u64,
    enabled: bool,
    state: Mutex<ArchiveState>,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn configured_max_bytes() -> u64 {
    let mb = corral_env("MEDIA_ARCHIVE_MAX_MB")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_ARCHIVE_MAX_MB);
    mb.saturating_mul(1024 * 1024)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_http_url(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn strip_file_url(raw: &str) -> &str {
    let lower = raw.to_ascii_lowercase();
    if !lower.starts_with("file://") {
        return raw;
    }
    let after = &raw[7..];
    if after.starts_with('/') {
        after
    } else if let Some(rest) = after
        .strip_prefix("localhost/")
        .or_else(|| after.strip_prefix("LOCALHOST/"))
    {
        &after[after.len() - rest.len() - 1..]
    } else if let Some(idx) = after.find('/') {
        &after[idx..]
    } else {
        after
    }
}

fn normalize_ephemeral_prefix(path_str: &str) -> String {
    if let Some(rest) = path_str.strip_prefix("/private/tmp/") {
        format!("/tmp/{rest}")
    } else if let Some(rest) = path_str.strip_prefix("/private/var/folders/") {
        format!("/var/folders/{rest}")
    } else {
        path_str.to_string()
    }
}

/// Normalizes a local image reference (stripping whitespace, `<...>`, `file://`,
/// percent-encoding, `#fragment`, `?query`, expanding `~/`, and collapsing
/// macOS `/private/tmp` & `/private/var/folders` aliases).
pub fn normalize_local_ref(raw_ref: &str) -> String {
    let mut text = raw_ref.trim();
    if text.starts_with('<') && text.ends_with('>') && text.len() >= 2 {
        text = text[1..text.len() - 1].trim();
    }
    let without_scheme = strip_file_url(text);
    let without_hash = without_scheme.split('#').next().unwrap_or(without_scheme);
    let without_query = without_hash.split('?').next().unwrap_or(without_hash);
    let decoded = percent_decode(without_query);
    let trimmed = decoded.trim();
    let expanded = if trimmed == "~" {
        home_dir().display().to_string()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        format!("{}/{rest}", home_dir().display())
    } else {
        trimmed.to_string()
    };
    normalize_ephemeral_prefix(&expanded)
}

/// Computes the canonical archive lookup key for `(session_key, raw_ref)`.
pub fn canonical_ref_key(session_key: &str, raw_ref: &str) -> String {
    let normalized = normalize_local_ref(raw_ref);
    let input = format!("{session_key}\x1f{normalized}");
    sha256_hex(input.as_bytes())
}

/// True when `path` resides under an OS temporary location likely to be wiped on reboot.
pub fn is_ephemeral_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    if raw.starts_with("/tmp/")
        || raw.starts_with("/private/tmp/")
        || raw.starts_with("/var/folders/")
        || raw.starts_with("/private/var/folders/")
    {
        return true;
    }
    let temp = std::env::temp_dir();
    if path.starts_with(&temp) {
        return true;
    }
    if let Ok(canon_temp) = fs::canonicalize(&temp) {
        if path.starts_with(&canon_temp) {
            return true;
        }
    }
    false
}

/// Sniffs supported raster image magic bytes and returns the MIME type.
pub fn sniff_image_mime(raw: &[u8]) -> Option<&'static str> {
    if raw.len() >= 8 && raw.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if raw.len() >= 3 && raw.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if raw.len() >= 6 && (raw.starts_with(b"GIF87a") || raw.starts_with(b"GIF89a")) {
        return Some("image/gif");
    }
    if raw.len() >= 12 && &raw[0..4] == b"RIFF" && &raw[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if raw.len() >= 12
        && &raw[4..8] == b"ftyp"
        && matches!(
            &raw[8..12],
            b"heic" | b"heix" | b"heif" | b"mif1" | b"msf1" | b"hevc"
        )
    {
        return Some("image/heic");
    }
    if raw.len() >= 2 && raw.starts_with(b"BM") {
        return Some("image/bmp");
    }
    if raw.len() >= 4 && (&raw[0..4] == b"II*\x00" || &raw[0..4] == b"MM\x00*") {
        return Some("image/tiff");
    }
    None
}

fn has_image_extension(raw: &str) -> bool {
    let cleaned = normalize_local_ref(raw);
    Path::new(&cleaned)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| IMAGE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

fn might_contain_image(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    IMAGE_EXTENSIONS
        .iter()
        .any(|ext| lower.contains(&format!(".{ext}")))
}

fn trim_trailing_prose_punct(raw: &str) -> &str {
    raw.trim_end_matches(|c: char| {
        matches!(
            c,
            '.' | ','
                | ';'
                | ':'
                | '!'
                | '?'
                | ')'
                | ']'
                | '}'
                | '\''
                | '"'
                | '`'
                | '。'
                | '，'
                | '；'
                | '：'
                | '！'
                | '？'
                | '）'
                | '】'
        )
    })
}

fn parse_markdown_target(rest: &str) -> Option<(&str, usize)> {
    // `rest` starts immediately after `(`.
    let trimmed_start = rest.len() - rest.trim_start().len();
    let body = &rest[trimmed_start..];
    if let Some(after_lt) = body.strip_prefix('<') {
        let close_lt = after_lt.find('>')?;
        if after_lt[..close_lt].contains('\n') {
            return None;
        }
        let target = after_lt[..close_lt].trim();
        let after = &after_lt[close_lt + 1..];
        let close_paren = after.find(')')?;
        if after[..close_paren].contains('\n') {
            return None;
        }
        return Some((target, trimmed_start + 1 + close_lt + 1 + close_paren + 1));
    }
    let bytes = body.as_bytes();
    let mut i = 0;
    let mut target_end = None;
    let mut close_paren = None;
    let mut paren_depth = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            return None;
        }
        if b == b'(' {
            paren_depth += 1;
            i += 1;
            continue;
        }
        if b == b')' {
            if paren_depth == 0 {
                if target_end.is_none() {
                    target_end = Some(i);
                }
                close_paren = Some(i);
                break;
            }
            paren_depth -= 1;
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() && target_end.is_none() {
            target_end = Some(i);
        }
        i += 1;
    }
    let te = target_end?;
    let cp = close_paren?;
    let target = body[..te].trim();
    if target.is_empty() {
        return None;
    }
    // Verify optional trailing portion between target and `)` is whitespace or quoted title.
    let trailing = body[te..cp].trim();
    if !(trailing.is_empty() || trailing.starts_with('"') && trailing.ends_with('"')) {
        return None;
    }
    Some((target, trimmed_start + cp + 1))
}

fn fenced_line_mask(lines: &[&str]) -> Vec<bool> {
    let mut mask = Vec::with_capacity(lines.len());
    let mut open_char: Option<char> = None;
    let mut open_count = 0usize;
    for &line in lines {
        let trimmed = line.trim_start_matches(' ');
        let lead_spaces = line.len() - trimmed.len();
        let fence = if lead_spaces <= 3 {
            let mut chars = trimmed.chars();
            match chars.next() {
                Some(ch @ ('`' | '~')) => {
                    let count = 1 + chars.take_while(|&c| c == ch).count();
                    if count >= 3 {
                        let rest = &trimmed[count..];
                        Some((ch, count, rest))
                    } else {
                        None
                    }
                }
                _ => None,
            }
        } else {
            None
        };
        if let Some((ch, count, rest)) = fence {
            if let Some(oc) = open_char {
                if ch == oc
                    && count >= open_count
                    && rest.chars().all(|c| c == ' ' || c == '\t' || c == '\r')
                {
                    open_char = None;
                    open_count = 0;
                }
                mask.push(true);
                continue;
            } else if !(ch == '`' && rest.contains('`')) {
                open_char = Some(ch);
                open_count = count;
                mask.push(true);
                continue;
            }
        }
        mask.push(open_char.is_some());
    }
    mask
}

/// Extracts deduplicated local image references cited in a chat message in reading order.
/// Covers Markdown images (including space-padded `![alt]( /path.png )` and `<path>`),
/// HTML `<img src="...">`, non-fenced Markdown image links, and bare local paths.
/// Skips `http://` and `https://` URLs.
pub fn extract_local_image_refs(text: &str) -> Vec<String> {
    if text.is_empty() || !might_contain_image(text) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |raw: &str| {
        if out.len() >= MAX_EXTRACTED_REFS_PER_MESSAGE {
            return;
        }
        let cleaned = trim_trailing_prose_punct(raw.trim());
        let cleaned = if cleaned.starts_with('<') && cleaned.ends_with('>') && cleaned.len() >= 2 {
            cleaned[1..cleaned.len() - 1].trim()
        } else {
            cleaned
        };
        if cleaned.is_empty() || is_http_url(cleaned) || !has_image_extension(cleaned) {
            return;
        }
        if seen.insert(cleaned.to_string()) {
            out.push(cleaned.to_string());
        }
    };

    // 1. Markdown images `![alt](target)` (even inside prose; matches Apple parser behavior).
    let mut search = text;
    while let Some(bang_idx) = search.find("![") {
        let after_bang = &search[bang_idx + 2..];
        let Some(bracket_idx) = after_bang.find("](") else {
            search = &search[bang_idx + 2..];
            continue;
        };
        if after_bang[..bracket_idx].contains('\n') {
            search = &search[bang_idx + 2..];
            continue;
        }
        let target_rest = &after_bang[bracket_idx + 2..];
        if let Some((target, consumed)) = parse_markdown_target(target_rest) {
            push(target);
            search = &target_rest[consumed..];
        } else {
            search = &after_bang[bracket_idx + 2..];
        }
    }

    // 2. HTML `<img ... src="...">`.
    let lower = text.to_ascii_lowercase();
    let mut html_pos = 0usize;
    while let Some(rel) = lower[html_pos..].find("<img") {
        let start = html_pos + rel;
        let after_tag = start + 4;
        if let Some(gt_rel) = lower[after_tag..].find('>') {
            let tag_slice = &text[after_tag..after_tag + gt_rel];
            let tag_lower = &lower[after_tag..after_tag + gt_rel];
            if let Some(src_rel) = tag_lower.find("src") {
                let after_src = tag_slice[src_rel + 3..].trim_start();
                if let Some(after_eq) = after_src.strip_prefix('=') {
                    let after_eq = after_eq.trim_start();
                    let quote = after_eq.chars().next();
                    if let Some(q @ ('"' | '\'')) = quote {
                        let rest = &after_eq[1..];
                        if let Some(end_q) = rest.find(q) {
                            push(&rest[..end_q]);
                        }
                    }
                }
            }
            html_pos = after_tag + gt_rel + 1;
        } else {
            break;
        }
    }

    // 3. Non-fenced Markdown links `[label](target)` and 4. bare local paths.
    let lines: Vec<&str> = text.split('\n').collect();
    let fenced = fenced_line_mask(&lines);
    for (line, is_fenced) in lines.into_iter().zip(fenced) {
        if is_fenced || !might_contain_image(line) {
            continue;
        }
        // Markdown links `[label](target)`
        let mut lsearch = line;
        while let Some(open_idx) = lsearch.find('[') {
            let is_image = open_idx > 0 && lsearch.as_bytes()[open_idx - 1] == b'!';
            let after_open = &lsearch[open_idx + 1..];
            let Some(mid_idx) = after_open.find("](") else {
                break;
            };
            let target_rest = &after_open[mid_idx + 2..];
            if let Some((target, consumed)) = parse_markdown_target(target_rest) {
                if !is_image {
                    push(target);
                }
                lsearch = &target_rest[consumed..];
            } else {
                lsearch = &after_open[mid_idx + 2..];
            }
        }

        // Bare local paths and `file://` URLs
        for token in line.split(|c: char| {
            c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | '`')
        }) {
            let trimmed = trim_trailing_prose_punct(token);
            if trimmed.is_empty() || is_http_url(trimmed) {
                continue;
            }
            let lower_tok = trimmed.to_ascii_lowercase();
            let looks_local = lower_tok.starts_with("file://")
                || trimmed.starts_with('/')
                || trimmed.starts_with("~/")
                || trimmed.starts_with("./")
                || trimmed.starts_with("../");
            if looks_local && has_image_extension(trimmed) {
                push(trimmed);
            }
        }
    }

    out
}

fn write_atomic_0600(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent"))?;
    fs::create_dir_all(parent)?;
    let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{}.tmp-{}-{}",
        target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("entry"),
        std::process::id(),
        id
    ));
    let result = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&tmp, target)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

impl MediaArchive {
    pub fn default_instance() -> Self {
        Self {
            root: media_archive_dir(),
            max_bytes: configured_max_bytes(),
            enabled: !corral_env_disabled("CACHE"),
            state: Mutex::new(ArchiveState::default()),
        }
    }

    pub fn with_root_and_limit(root: PathBuf, max_bytes: u64) -> Self {
        Self {
            root,
            max_bytes,
            enabled: true,
            state: Mutex::new(ArchiveState::default()),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    fn blobs_dir(&self) -> PathBuf {
        self.root.join("blobs")
    }

    fn refs_dir(&self) -> PathBuf {
        self.root.join("refs")
    }

    fn blob_path(&self, sha256: &str) -> PathBuf {
        self.blobs_dir().join(sha256)
    }

    fn ref_path(&self, key: &str) -> PathBuf {
        self.refs_dir().join(format!("{key}.json"))
    }

    /// Returns true if a valid archived blob already exists for `(session_key, raw_ref)`.
    pub fn contains(&self, session_key: &str, raw_ref: &str) -> bool {
        if !self.enabled || raw_ref.trim().is_empty() {
            return false;
        }
        let key = canonical_ref_key(session_key, raw_ref);
        let Ok(raw) = fs::read(self.ref_path(&key)) else {
            return false;
        };
        let Ok(rec) = serde_json::from_slice::<RefRecord>(&raw) else {
            return false;
        };
        self.blob_path(&rec.blob_sha256).is_file()
    }

    /// Stores validated image bytes under `(session_key, raw_ref)` (and, when different,
    /// under `resolved_path` as well so relative-path lookups stay consistent).
    pub fn store(
        &self,
        session_key: &str,
        raw_ref: &str,
        resolved_path: &Path,
        bytes: &[u8],
    ) -> bool {
        if !self.enabled || bytes.is_empty() || bytes.len() > MAX_ARCHIVE_FILE_BYTES {
            return false;
        }
        let Some(mime) = sniff_image_mime(bytes) else {
            return false;
        };
        let sha = sha256_hex(bytes);
        let blob_target = self.blob_path(&sha);
        if !blob_target.is_file() && write_atomic_0600(&blob_target, bytes).is_err() {
            return false;
        }
        let now = now_unix_secs();
        let source_path = normalize_ephemeral_prefix(&resolved_path.to_string_lossy());
        let record = RefRecord {
            blob_sha256: sha,
            bytes: bytes.len() as u64,
            source_path: source_path.clone(),
            mime: mime.to_string(),
            archived_at: now,
            last_accessed_at: now,
            ephemeral: is_ephemeral_path(resolved_path),
        };
        let Ok(payload) = serde_json::to_vec(&record) else {
            return false;
        };

        let primary_key = canonical_ref_key(session_key, raw_ref);
        let mut stored = write_atomic_0600(&self.ref_path(&primary_key), &payload).is_ok();
        let resolved_key = canonical_ref_key(session_key, &source_path);
        if resolved_key != primary_key {
            let _ = write_atomic_0600(&self.ref_path(&resolved_key), &payload);
            stored = stored || self.ref_path(&resolved_key).is_file();
        }
        if stored {
            self.maybe_prune();
        }
        stored
    }

    /// Loads archived bytes for `(session_key, raw_ref)`.
    /// Callers MUST enforce message containment before invoking this method.
    pub fn load(&self, session_key: &str, raw_ref: &str) -> Option<ArchivedMedia> {
        if !self.enabled || raw_ref.trim().is_empty() {
            return None;
        }
        let key = canonical_ref_key(session_key, raw_ref);
        let ref_file = self.ref_path(&key);
        let raw_rec = fs::read(&ref_file).ok()?;
        let mut rec: RefRecord = serde_json::from_slice(&raw_rec).ok()?;
        let blob_file = self.blob_path(&rec.blob_sha256);
        let bytes = fs::read(&blob_file).ok()?;
        if bytes.is_empty() || bytes.len() > MAX_ARCHIVE_FILE_BYTES {
            return None;
        }
        let now = now_unix_secs();
        if now.saturating_sub(rec.last_accessed_at) >= ACCESS_TOUCH_INTERVAL_SECS {
            rec.last_accessed_at = now;
            if let Ok(updated) = serde_json::to_vec(&rec) {
                let _ = write_atomic_0600(&ref_file, &updated);
            }
        }
        Some(ArchivedMedia {
            bytes,
            sha256: rec.blob_sha256,
            mime: rec.mime,
            source_path: rec.source_path,
        })
    }

    fn maybe_prune(&self) {
        let should_prune = {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            guard.writes_since_prune += 1;
            let time_due = guard
                .last_prune_at
                .is_none_or(|t| t.elapsed().as_secs() >= PRUNE_INTERVAL_SECS);
            let small_budget = self.max_bytes < 16 * 1024 * 1024;
            if small_budget || guard.writes_since_prune >= PRUNE_EVERY_WRITES || time_due {
                guard.writes_since_prune = 0;
                guard.last_prune_at = Some(Instant::now());
                true
            } else {
                false
            }
        };
        if should_prune {
            self.prune_now();
        }
    }

    /// Evicts expired (>90 days) and least-recently-accessed ref entries until
    /// unique surviving blob bytes fit within `max_bytes`, then removes orphan blobs.
    pub fn prune_now(&self) {
        let refs_dir = self.refs_dir();
        let Ok(entries) = fs::read_dir(&refs_dir) else {
            return;
        };
        let now = now_unix_secs();
        struct LoadedRef {
            path: PathBuf,
            rec: RefRecord,
        }
        let mut refs = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(raw) = fs::read(&path) else {
                let _ = fs::remove_file(&path);
                continue;
            };
            let Ok(rec) = serde_json::from_slice::<RefRecord>(&raw) else {
                let _ = fs::remove_file(&path);
                continue;
            };
            if now.saturating_sub(rec.last_accessed_at.max(rec.archived_at)) > MAX_ENTRY_AGE_SECS {
                let _ = fs::remove_file(&path);
                continue;
            }
            refs.push(LoadedRef { path, rec });
        }

        // Count unique blob usage and sizes across surviving refs.
        let mut blob_refcount: HashMap<String, usize> = HashMap::new();
        let mut blob_size: HashMap<String, u64> = HashMap::new();
        for item in &refs {
            *blob_refcount
                .entry(item.rec.blob_sha256.clone())
                .or_insert(0) += 1;
            blob_size
                .entry(item.rec.blob_sha256.clone())
                .or_insert(item.rec.bytes);
        }
        let mut total_bytes: u64 = blob_size.values().sum();

        // Sort oldest-first by (last_accessed_at, archived_at).
        refs.sort_by_key(|r| (r.rec.last_accessed_at, r.rec.archived_at));
        let mut survivors = HashSet::new();
        let mut evicted_any = false;
        for item in refs {
            if total_bytes > self.max_bytes {
                let _ = fs::remove_file(&item.path);
                evicted_any = true;
                if let Some(cnt) = blob_refcount.get_mut(&item.rec.blob_sha256) {
                    *cnt = cnt.saturating_sub(1);
                    if *cnt == 0 {
                        if let Some(sz) = blob_size.get(&item.rec.blob_sha256) {
                            total_bytes = total_bytes.saturating_sub(*sz);
                        }
                    }
                }
            } else {
                survivors.insert(item.rec.blob_sha256);
            }
        }

        if evicted_any || total_bytes == 0 {
            if let Ok(blobs) = fs::read_dir(self.blobs_dir()) {
                for entry in blobs.flatten() {
                    let path = entry.path();
                    let name = match path.file_name().and_then(|n| n.to_str()) {
                        Some(n) => n,
                        None => continue,
                    };
                    if name.starts_with('.') {
                        continue;
                    }
                    if !survivors.contains(name) {
                        let _ = fs::remove_file(&path);
                    }
                }
            }
        }
    }
}

/// Process-wide durable media archive under `~/.cache/corral/media-archive/`.
pub fn global_media_archive() -> &'static MediaArchive {
    static ARCHIVE: OnceLock<MediaArchive> = OnceLock::new();
    ARCHIVE.get_or_init(MediaArchive::default_instance)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_png(seed: u8) -> Vec<u8> {
        // Minimal valid 1x1 PNG with a unique trailing ancillary chunk byte so
        // different seeds produce distinct SHA-256 digests.
        let mut png = vec![
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, // sig
            0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R', // IHDR
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
            0x15, 0xc4, 0x89, //
            0x00, 0x00, 0x00, 0x0a, b'I', b'D', b'A', b'T', // IDAT
            0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4,
            0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', // IEND
            0xae, 0x42, 0x60, 0x82,
        ];
        png.push(seed);
        png
    }

    fn temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn extract_local_image_refs_handles_markdown_spaces_html_links_bare_and_skips_fences_and_http()
    {
        let text = r#"
直接看图。

![Coco 新版](/tmp/coco.dFxR9g/coco-studio.png)
![Coco]( /tmp/coco.dFxR9g/coco-whole.png )
![Remote](https://example.com/remote.png)
<img width="300" src="/tmp/coco.dFxR9g/html-shot.webp">
See [preview](<file:///tmp/my%20shots/shot%201.jpg> "Title") and bare /tmp/bare-pic.PNG.
```md
![ignored-in-fence](/tmp/ignored-md.png)
/tmp/ignored-bare.png
[ignored-link](/tmp/ignored-link.png)
```
Relative ./assets/logo.gif and ~/Desktop/cover.heic.
"#;
        let refs = extract_local_image_refs(text);
        assert!(refs.contains(&"/tmp/coco.dFxR9g/coco-studio.png".to_string()));
        assert!(refs.contains(&"/tmp/coco.dFxR9g/coco-whole.png".to_string()));
        assert!(refs.contains(&"/tmp/coco.dFxR9g/html-shot.webp".to_string()));
        assert!(refs.contains(&"file:///tmp/my%20shots/shot%201.jpg".to_string()));
        assert!(refs.contains(&"/tmp/bare-pic.PNG".to_string()));
        assert!(refs.contains(&"./assets/logo.gif".to_string()));
        assert!(refs.contains(&"~/Desktop/cover.heic".to_string()));
        assert!(refs.contains(&"/tmp/ignored-md.png".to_string()));
        assert!(!refs.iter().any(|r| r.contains("remote.png")));
        assert!(!refs.iter().any(|r| r.contains("ignored-bare.png")));
        assert!(!refs.iter().any(|r| r.contains("ignored-link.png")));
    }

    #[test]
    fn store_and_load_survive_source_deletion_and_normalize_private_tmp_and_file_urls() {
        let root = temp_dir("corral-archive-unit");
        let src_dir = temp_dir("corral-archive-src");
        let archive = MediaArchive::with_root_and_limit(root.clone(), 10 * 1024 * 1024);

        let src = src_dir.join("coco studio.png");
        let bytes = tiny_png(1);
        fs::write(&src, &bytes).unwrap();

        let raw_ref = "/private/tmp/coco-test/coco studio.png";
        assert!(archive.store("pi:b6cd8f6f", raw_ref, &src, &bytes));
        // Delete original source completely.
        fs::remove_file(&src).unwrap();

        // Both `/tmp/...`, `/private/tmp/...`, and `file://` URL resolve to the same entry.
        let hit1 = archive
            .load("pi:b6cd8f6f", "/tmp/coco-test/coco studio.png")
            .expect("must survive source deletion");
        assert_eq!(hit1.bytes, bytes);
        assert_eq!(hit1.mime, "image/png");

        let hit2 = archive
            .load("pi:b6cd8f6f", "file:///tmp/coco-test/coco%20studio.png")
            .expect("file:// percent-encoded ref must hit");
        assert_eq!(hit2.bytes, bytes);

        // Session isolation: another session MUST NOT see this ref.
        assert!(archive
            .load("pi:other-session", "/tmp/coco-test/coco studio.png")
            .is_none());

        // Relative path stored with resolved_path is also findable by absolute resolved path.
        let rel_src = src_dir.join("relative.png");
        let rel_bytes = tiny_png(2);
        fs::write(&rel_src, &rel_bytes).unwrap();
        assert!(archive.store("claude:abc", "./relative.png", &rel_src, &rel_bytes));
        fs::remove_file(&rel_src).unwrap();
        assert!(archive.load("claude:abc", "./relative.png").is_some());
        assert!(archive
            .load("claude:abc", &rel_src.display().to_string())
            .is_some());

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&src_dir);
    }

    #[test]
    fn rejects_non_image_bytes_and_enforces_lru_eviction_budget() {
        let root = temp_dir("corral-archive-lru");
        let b1 = tiny_png(10);
        let b2 = tiny_png(20);
        let b3 = tiny_png(30);
        // Budget fits at most 2 blobs.
        let max_bytes = (b1.len() as u64) * 2 + 1;
        let archive = MediaArchive::with_root_and_limit(root.clone(), max_bytes);

        assert!(!archive.store(
            "pi:s1",
            "/tmp/not-img.png",
            Path::new("/tmp/not-img.png"),
            b"plain text"
        ));
        assert!(!archive.store("pi:s1", "/tmp/empty.png", Path::new("/tmp/empty.png"), &[]));

        assert!(archive.store("pi:s1", "/tmp/1.png", Path::new("/tmp/1.png"), &b1));
        assert!(archive.store("pi:s1", "/tmp/2.png", Path::new("/tmp/2.png"), &b2));
        // Touch ref 1 with an older timestamp on ref 2? Instead force distinct archived_at via rewriting ref 1.
        let r1_path = archive.ref_path(&canonical_ref_key("pi:s1", "/tmp/1.png"));
        let mut r1: RefRecord = serde_json::from_slice(&fs::read(&r1_path).unwrap()).unwrap();
        r1.last_accessed_at = r1.last_accessed_at.saturating_sub(1000);
        r1.archived_at = r1.archived_at.saturating_sub(1000);
        write_atomic_0600(&r1_path, &serde_json::to_vec(&r1).unwrap()).unwrap();

        assert!(archive.store("pi:s1", "/tmp/3.png", Path::new("/tmp/3.png"), &b3));
        archive.prune_now();

        assert!(
            archive.load("pi:s1", "/tmp/1.png").is_none(),
            "oldest entry must be evicted"
        );
        assert!(
            archive.load("pi:s1", "/tmp/2.png").is_some(),
            "newer entry 2 must survive"
        );
        assert!(
            archive.load("pi:s1", "/tmp/3.png").is_some(),
            "newest entry 3 must survive"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
