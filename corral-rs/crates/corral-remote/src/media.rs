//! Host-side `media.image` and `media.file` resolution, containment checks,
//! bounded image preview encoding (`sips` + lossless pass-through), and
//! chunked file slicing for Apple/remote clients.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine as _;
use ring::digest::{Context as DigestContext, SHA256};
use serde_json::{json, Value};

use crate::message_cache::global_message_cache;

const MIN_PX: u32 = 64;
const MAX_PX: u32 = 4096;
const DEFAULT_PX: u32 = 1080;
const MIN_QUALITY: u32 = 30;
const MAX_QUALITY: u32 = 95;
const DEFAULT_QUALITY: u32 = 70;

const MAX_SOURCE_IMAGE_BYTES: u64 = 40 * 1024 * 1024;
const MAX_URL_IMAGE_BYTES: usize = 25 * 1024 * 1024;
const HARD_IMAGE_BUDGET: usize = 2_400_000;
const IMAGE_CACHE_ENTRIES: usize = 48;

const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_CHAIN_HOP_BYTES: u64 = 2 * 1024 * 1024;
const MAX_FILE_CHAIN_DEPTH: usize = 16;
const DEFAULT_FILE_SLICE_BYTES: usize = 1_572_864; // 1.5 MiB
const MAX_FILE_SLICE_BYTES: usize = 2_400_000;

const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "heic", "heif", "bmp", "tif", "tiff",
];

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct MediaError {
    pub code: &'static str,
    pub message: String,
}

impl MediaError {
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self {
            code: "not_found",
            message: msg.into(),
        }
    }

    pub fn unavailable(msg: impl Into<String>) -> Self {
        Self {
            code: "unavailable",
            message: msg.into(),
        }
    }

    pub fn usage(msg: impl Into<String>) -> Self {
        Self {
            code: "usage_error",
            message: msg.into(),
        }
    }
}

#[derive(Debug, Clone)]
struct EncodedPreview {
    mime: String,
    source_mime: String,
    animated: bool,
    data: Vec<u8>,
    width: u32,
    height: u32,
    source_width: u32,
    source_height: u32,
    source_bytes: usize,
}

impl EncodedPreview {
    fn to_wire(&self) -> Value {
        let mut obj = json!({
            "mime": self.mime,
            "data": BASE64_STD.encode(&self.data),
            "width": self.width,
            "height": self.height,
            "source_width": self.source_width,
            "source_height": self.source_height,
            "bytes": self.data.len(),
            "source_bytes": self.source_bytes,
        });
        if self.animated {
            if let Some(map) = obj.as_object_mut() {
                map.insert("animated".to_string(), Value::Bool(true));
                map.insert(
                    "source_mime".to_string(),
                    Value::String(self.source_mime.clone()),
                );
            }
        }
        obj
    }
}

#[derive(Default)]
struct PreviewLru {
    entries: VecDeque<(String, EncodedPreview)>,
}

impl PreviewLru {
    fn get(&mut self, key: &str) -> Option<EncodedPreview> {
        let pos = self.entries.iter().position(|(k, _)| k == key)?;
        let item = self.entries.remove(pos)?;
        let cloned = item.1.clone();
        self.entries.push_back(item);
        Some(cloned)
    }

    fn insert(&mut self, key: String, val: EncodedPreview) {
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == &key) {
            self.entries.remove(pos);
        }
        self.entries.push_back((key, val));
        while self.entries.len() > IMAGE_CACHE_ENTRIES {
            self.entries.pop_front();
        }
    }
}

fn preview_cache() -> &'static Mutex<PreviewLru> {
    static CACHE: OnceLock<Mutex<PreviewLru>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(PreviewLru::default()))
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, MediaError> {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir)
            .map_err(|e| MediaError::unavailable(format!("temp dir failed: {e}")))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn normalize_ref(raw: &str) -> String {
    let mut text = raw.trim();
    if text.starts_with('<') && text.ends_with('>') && text.len() >= 2 {
        text = text[1..text.len() - 1].trim();
    }
    text.to_string()
}

pub fn percent_decode(input: &str) -> String {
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

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_http_url(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn url_scheme(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphabetic() {
        return None;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if b == b':' {
            // Exclude Windows drive letters like C:\ or C:/
            if i == 1 {
                return None;
            }
            return Some(s[..i].to_ascii_lowercase());
        }
        if !(b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.') {
            return None;
        }
    }
    None
}

/// Extracts the local path component from a `file://` URL, stripping `?query` and `#fragment`.
fn extract_file_url_path(raw: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    if !lower.starts_with("file://") {
        return None;
    }
    let after_scheme = &raw[7..];
    let path_and_rest = if after_scheme.starts_with('/') {
        after_scheme
    } else if let Some(rest) = after_scheme
        .strip_prefix("localhost/")
        .or_else(|| after_scheme.strip_prefix("LOCALHOST/"))
    {
        // Keep leading slash
        &after_scheme[after_scheme.len() - rest.len() - 1..]
    } else {
        let idx = after_scheme.find('/')?;
        &after_scheme[idx..]
    };
    let without_frag = path_and_rest.split('#').next().unwrap_or(path_and_rest);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    Some(without_query.to_string())
}

fn strip_hash_fragment(s: &str) -> &str {
    s.split('#').next().unwrap_or(s)
}

/// Strips trailing `:line` or `:line:col` suffix (only digits after colon).
fn strip_colon_line_suffix(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut end = bytes.len();
    for _ in 0..2 {
        let Some(colon) = s[..end].rfind(':') else {
            break;
        };
        let tail = &s[colon + 1..end];
        if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
            end = colon;
        } else {
            break;
        }
    }
    &s[..end]
}

fn expand_tilde(path_str: &str) -> PathBuf {
    let home = corral_core::paths::home_dir();
    if path_str == "~" {
        home
    } else if let Some(rest) = path_str.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(path_str)
    }
}

/// Candidate literal substrings that a message text may hold for `ref`.
pub fn containment_candidates(ref_str: &str) -> Vec<String> {
    let raw = normalize_ref(ref_str);
    if raw.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut add = |val: &str| {
        let trimmed = val.trim();
        if !trimmed.is_empty() && !out.iter().any(|x| x == trimmed) {
            out.push(trimmed.to_string());
        }
    };

    let unquoted = percent_decode(&raw);
    add(&raw);
    add(&unquoted);
    for item in [&raw, &unquoted] {
        let no_hash = strip_hash_fragment(item);
        add(no_hash);
        add(strip_colon_line_suffix(no_hash));
        if let Some(path_part) = extract_file_url_path(item) {
            add(&path_part);
            let dec = percent_decode(&path_part);
            add(&dec);
            add(strip_colon_line_suffix(&dec));
        }
    }
    out
}

fn strip_file_location(text: &str) -> String {
    let cleaned = if let Some(url_path) = extract_file_url_path(text) {
        percent_decode(&url_path)
    } else {
        percent_decode(strip_hash_fragment(text))
    };
    let candidate = expand_tilde(&cleaned);
    if !candidate.exists() {
        let stripped = strip_colon_line_suffix(&cleaned);
        if stripped != cleaned {
            return stripped.to_string();
        }
    }
    cleaned
}

fn resolve_local_image(ref_str: &str, cwd: Option<&str>) -> Result<PathBuf, MediaError> {
    let local = if let Some(url_path) = extract_file_url_path(ref_str) {
        percent_decode(&url_path)
    } else {
        percent_decode(
            strip_hash_fragment(ref_str)
                .split('?')
                .next()
                .unwrap_or(ref_str),
        )
    };
    if local.is_empty() {
        return Err(MediaError::not_found("image not found"));
    }
    let mut path = expand_tilde(&local);
    if !path.is_absolute() {
        let Some(base) = cwd.filter(|c| !c.trim().is_empty()) else {
            return Err(MediaError::not_found("image not found"));
        };
        path = expand_tilde(base).join(path);
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        return Err(MediaError::unavailable("unsupported image extension"));
    }
    let resolved = fs::canonicalize(&path).map_err(|_| MediaError::not_found("image not found"))?;
    if !resolved.is_file() {
        return Err(MediaError::not_found("image not found"));
    }
    Ok(resolved)
}

pub fn resolve_local_file(ref_str: &str, cwd: Option<&str>) -> Result<PathBuf, MediaError> {
    let text = normalize_ref(ref_str);
    if text.is_empty() {
        return Err(MediaError::not_found("file not found"));
    }
    if is_http_url(&text) {
        return Err(MediaError::unavailable("external url not supported"));
    }
    if let Some(scheme) = url_scheme(&text) {
        if scheme != "file" {
            return Err(MediaError::unavailable("unsupported url scheme"));
        }
    }
    let local = strip_file_location(&text);
    if local.is_empty() {
        return Err(MediaError::not_found("file not found"));
    }
    let mut path = expand_tilde(&local);
    if !path.is_absolute() {
        let Some(base) = cwd.filter(|c| !c.trim().is_empty()) else {
            return Err(MediaError::not_found("file not found"));
        };
        path = expand_tilde(base).join(path);
    }
    let resolved = fs::canonicalize(&path).map_err(|_| MediaError::not_found("file not found"))?;
    if resolved.is_dir() {
        return Err(MediaError::unavailable("is_directory"));
    }
    if !resolved.is_file() {
        return Err(MediaError::unavailable("not a regular file"));
    }
    Ok(resolved)
}

fn sniff_image_mime(raw: &[u8]) -> Option<&'static str> {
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

fn is_animated_gif(raw: &[u8]) -> bool {
    if raw.len() < 14 || !(raw.starts_with(b"GIF87a") || raw.starts_with(b"GIF89a")) {
        return false;
    }
    let mut i = 13usize;
    let gct_packed = raw[10];
    if (gct_packed & 0x80) != 0 {
        let table_size = 3usize << ((gct_packed & 0x07) + 1);
        i = i.saturating_add(table_size);
    }

    let mut frames = 0u32;
    while i < raw.len() {
        match raw[i] {
            0x2C => {
                frames += 1;
                if frames >= 2 {
                    return true;
                }
                if i + 10 > raw.len() {
                    break;
                }
                let lct_packed = raw[i + 9];
                i += 10;
                if (lct_packed & 0x80) != 0 {
                    let table_size = 3usize << ((lct_packed & 0x07) + 1);
                    i = i.saturating_add(table_size);
                }
                if i >= raw.len() {
                    break;
                }
                // LZW minimum code size byte
                i += 1;
                // Skip image data sub-blocks
                while i < raw.len() {
                    let sub_len = raw[i] as usize;
                    i += 1;
                    if sub_len == 0 {
                        break;
                    }
                    i = i.saturating_add(sub_len);
                }
            }
            0x21 => {
                if i + 2 > raw.len() {
                    break;
                }
                i += 2;
                while i < raw.len() {
                    let sub_len = raw[i] as usize;
                    i += 1;
                    if sub_len == 0 {
                        break;
                    }
                    i = i.saturating_add(sub_len);
                }
            }
            0x3B => break,
            _ => break,
        }
    }
    false
}

fn sniff_dimensions(raw: &[u8], mime: &str) -> Option<(u32, u32)> {
    match mime {
        "image/png" if raw.len() >= 24 && &raw[12..16] == b"IHDR" => {
            let w = u32::from_be_bytes([raw[16], raw[17], raw[18], raw[19]]);
            let h = u32::from_be_bytes([raw[20], raw[21], raw[22], raw[23]]);
            if w > 0 && h > 0 {
                Some((w, h))
            } else {
                None
            }
        }
        "image/gif" if raw.len() >= 10 => {
            let w = u16::from_le_bytes([raw[6], raw[7]]) as u32;
            let h = u16::from_le_bytes([raw[8], raw[9]]) as u32;
            if w > 0 && h > 0 {
                Some((w, h))
            } else {
                None
            }
        }
        "image/jpeg" => sniff_jpeg_dimensions(raw),
        _ => None,
    }
}

fn sniff_jpeg_dimensions(raw: &[u8]) -> Option<(u32, u32)> {
    let mut i = 2usize;
    while i + 4 < raw.len() {
        if raw[i] != 0xff {
            i += 1;
            continue;
        }
        while i < raw.len() && raw[i] == 0xff {
            i += 1;
        }
        if i >= raw.len() {
            break;
        }
        let marker = raw[i];
        i += 1;
        if marker == 0xd8 || marker == 0xd9 || (0xd0..=0xd7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if i + 2 > raw.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([raw[i], raw[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > raw.len() {
            break;
        }
        let is_sof = matches!(
            marker,
            0xc0 | 0xc1
                | 0xc2
                | 0xc3
                | 0xc5
                | 0xc6
                | 0xc7
                | 0xc9
                | 0xca
                | 0xcb
                | 0xcd
                | 0xce
                | 0xcf
        );
        if is_sof && seg_len >= 7 {
            let h = u16::from_be_bytes([raw[i + 3], raw[i + 4]]) as u32;
            let w = u16::from_be_bytes([raw[i + 5], raw[i + 6]]) as u32;
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        }
        i += seg_len;
    }
    None
}

fn budget_for(max_px: u32) -> usize {
    let area_budget = ((max_px as u64) * (max_px as u64) * 35 / 100) as usize;
    area_budget.clamp(96_000, HARD_IMAGE_BUDGET)
}

fn sips_dimensions(path: &Path) -> Option<(u32, u32)> {
    let out = Command::new("/usr/bin/sips")
        .args(["-g", "pixelWidth", "-g", "pixelHeight"])
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut w = 0u32;
    let mut h = 0u32;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("pixelWidth:") {
            w = val.trim().parse().unwrap_or(0);
        } else if let Some(val) = trimmed.strip_prefix("pixelHeight:") {
            h = val.trim().parse().unwrap_or(0);
        }
    }
    if w > 0 && h > 0 {
        Some((w, h))
    } else {
        None
    }
}

fn encode_with_sips(
    raw: &[u8],
    source_mime: &str,
    max_px: u32,
    quality: u32,
    budget: usize,
) -> Option<EncodedPreview> {
    if !Path::new("/usr/bin/sips").is_file() {
        return None;
    }
    let work = TempDirGuard::new("corral-media").ok()?;
    let src_ext = match source_mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/heic" => "heic",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        _ => "bin",
    };
    let source = work.path().join(format!("source.{src_ext}"));
    fs::write(&source, raw).ok()?;
    let (sw, sh) = sniff_dimensions(raw, source_mime).or_else(|| sips_dimensions(&source))?;

    // Preserve lossless PNG for screenshots when it fits within budget.
    // Never replace a pre-compressed/quantized PNG (e.g. pngquant screenshot)
    // with a larger 32-bit RGBA `sips` re-encode when the original already fits
    // within `budget`.
    if source_mime == "image/png" {
        let png_target = work.path().join("preview.png");
        let mut cmd = Command::new("/usr/bin/sips");
        cmd.args(["-s", "format", "png"]);
        if sw.max(sh) > max_px {
            cmd.args(["-Z", &max_px.to_string()]);
        }
        cmd.arg(&source).arg("--out").arg(&png_target);
        if let Ok(out) = cmd.output() {
            if out.status.success() {
                if let Ok(data) = fs::read(&png_target) {
                    if !data.is_empty() && data.len() <= budget {
                        if raw.len() <= budget && data.len() >= raw.len() {
                            return Some(EncodedPreview {
                                mime: "image/png".to_string(),
                                source_mime: source_mime.to_string(),
                                animated: false,
                                data: raw.to_vec(),
                                width: sw,
                                height: sh,
                                source_width: sw,
                                source_height: sh,
                                source_bytes: raw.len(),
                            });
                        }
                        let (pw, ph) = sniff_dimensions(&data, "image/png").unwrap_or((sw, sh));
                        return Some(EncodedPreview {
                            mime: "image/png".to_string(),
                            source_mime: source_mime.to_string(),
                            animated: false,
                            data,
                            width: pw,
                            height: ph,
                            source_width: sw,
                            source_height: sh,
                            source_bytes: raw.len(),
                        });
                    }
                }
            }
        }
        // If `sips` PNG re-encoding bloated past `budget` while the original PNG
        // already fits within `budget`, pass the original PNG through verbatim.
        if raw.len() <= budget {
            return Some(EncodedPreview {
                mime: "image/png".to_string(),
                source_mime: source_mime.to_string(),
                animated: false,
                data: raw.to_vec(),
                width: sw,
                height: sh,
                source_width: sw,
                source_height: sh,
                source_bytes: raw.len(),
            });
        }
    }

    let jpg_target = work.path().join("preview.jpg");
    let steps = [quality, quality.saturating_sub(20).max(MIN_QUALITY)];
    let mut last_fit: Option<EncodedPreview> = None;
    for (idx, step) in steps.iter().copied().enumerate() {
        if idx > 0 && step == steps[0] {
            continue;
        }
        let mut cmd = Command::new("/usr/bin/sips");
        cmd.args([
            "-s",
            "format",
            "jpeg",
            "-s",
            "formatOptions",
            &step.to_string(),
        ]);
        if sw.max(sh) > max_px {
            cmd.args(["-Z", &max_px.to_string()]);
        }
        cmd.arg(&source).arg("--out").arg(&jpg_target);
        let Ok(out) = cmd.output() else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let Ok(data) = fs::read(&jpg_target) else {
            continue;
        };
        if data.is_empty() || data.len() > HARD_IMAGE_BUDGET {
            continue;
        }
        let (pw, ph) = sniff_dimensions(&data, "image/jpeg")
            .or_else(|| sips_dimensions(&jpg_target))
            .unwrap_or((sw, sh));
        let preview = EncodedPreview {
            mime: "image/jpeg".to_string(),
            source_mime: source_mime.to_string(),
            animated: false,
            data,
            width: pw,
            height: ph,
            source_width: sw,
            source_height: sh,
            source_bytes: raw.len(),
        };
        if preview.data.len() <= budget {
            return Some(preview);
        }
        last_fit = Some(preview);
    }
    last_fit
}

fn encode_image_preview(
    raw: &[u8],
    max_px: u32,
    quality: u32,
) -> Result<EncodedPreview, MediaError> {
    let source_mime =
        sniff_image_mime(raw).ok_or_else(|| MediaError::unavailable("not an image"))?;
    let animated = source_mime == "image/gif" && is_animated_gif(raw);
    let budget = budget_for(max_px);

    // Preserve animated GIFs verbatim whenever they fit within the single-frame
    // wire budget; routing through `sips` would flatten them into a static JPEG.
    if animated && raw.len() <= HARD_IMAGE_BUDGET {
        let (sw, sh) = sniff_dimensions(raw, source_mime).unwrap_or((0, 0));
        return Ok(EncodedPreview {
            mime: source_mime.to_string(),
            source_mime: source_mime.to_string(),
            animated: true,
            data: raw.to_vec(),
            width: sw,
            height: sh,
            source_width: sw,
            source_height: sh,
            source_bytes: raw.len(),
        });
    }

    // Fast zero-subprocess pass-through for web-safe images that already fit bounds and budget.
    if matches!(
        source_mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    ) && raw.len() <= budget
    {
        if let Some((sw, sh)) = sniff_dimensions(raw, source_mime) {
            if sw.max(sh) <= max_px {
                return Ok(EncodedPreview {
                    mime: source_mime.to_string(),
                    source_mime: source_mime.to_string(),
                    animated,
                    data: raw.to_vec(),
                    width: sw,
                    height: sh,
                    source_width: sw,
                    source_height: sh,
                    source_bytes: raw.len(),
                });
            }
        }
    }

    if let Some(mut encoded) = encode_with_sips(raw, source_mime, max_px, quality, budget) {
        encoded.animated = animated;
        encoded.source_mime = source_mime.to_string();
        return Ok(encoded);
    }

    if raw.len() <= budget && source_mime != "image/heic" {
        let (sw, sh) = sniff_dimensions(raw, source_mime).unwrap_or((0, 0));
        return Ok(EncodedPreview {
            mime: source_mime.to_string(),
            source_mime: source_mime.to_string(),
            animated,
            data: raw.to_vec(),
            width: sw,
            height: sh,
            source_width: sw,
            source_height: sh,
            source_bytes: raw.len(),
        });
    }

    Err(MediaError::unavailable("image preview unavailable"))
}

fn fetch_http_image(url: &str) -> Result<Vec<u8>, MediaError> {
    let out = Command::new("/usr/bin/curl")
        .args([
            "-fsSL",
            "--max-time",
            "6",
            "--max-filesize",
            &MAX_URL_IMAGE_BYTES.to_string(),
            "--user-agent",
            "corral-remote",
            "--",
            url,
        ])
        .output()
        .map_err(|_| MediaError::not_found("image fetch failed"))?;
    if !out.status.success() {
        return Err(MediaError::not_found("image fetch failed"));
    }
    if out.stdout.len() > MAX_URL_IMAGE_BYTES {
        return Err(MediaError::unavailable("image too large"));
    }
    Ok(out.stdout)
}

fn message_text_and_cwd(key: &str, seq: u64) -> Result<(String, Option<String>), MediaError> {
    let canonical = crate::rpc::resolve_canonical_session_key(key);
    let cache = global_message_cache();
    let info = cache
        .resolve_session_info(&canonical)
        .map_err(|(_, msg)| MediaError::not_found(msg))?;
    let (all_msgs, _) = cache
        .get_or_load(&info, false)
        .map_err(MediaError::unavailable)?;
    let target = all_msgs
        .iter()
        .find(|m| m.get("seq").and_then(Value::as_u64) == Some(seq))
        .ok_or_else(|| MediaError::not_found("message not found"))?;
    let text = target
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let cwd = if info.cwd.trim().is_empty() {
        None
    } else {
        Some(info.cwd.clone())
    };
    Ok((text, cwd))
}

fn text_contains_any_candidate(text: &str, ref_str: &str) -> bool {
    let candidates = containment_candidates(ref_str);
    !candidates.is_empty() && candidates.iter().any(|cand| text.contains(cand.as_str()))
}

fn handle_media_image_inner(
    params: &Value,
    archive: &corral_core::media_archive::MediaArchive,
) -> Result<Value, MediaError> {
    let key = params
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MediaError::usage("missing required param: key"))?;
    let seq = params
        .get("seq")
        .and_then(Value::as_u64)
        .ok_or_else(|| MediaError::usage("missing required param: seq"))?;
    let raw_ref = params
        .get("ref")
        .or_else(|| params.get("path"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let reference = normalize_ref(raw_ref);
    if reference.is_empty() {
        return Err(MediaError::not_found("image not found"));
    }

    let (msg_text, cwd) = message_text_and_cwd(key, seq)?;
    if !text_contains_any_candidate(&msg_text, &reference) {
        return Err(MediaError::not_found("image reference not in message"));
    }
    let canonical_key = crate::rpc::resolve_canonical_session_key(key);

    let max_px = params
        .get("max_px")
        .and_then(Value::as_u64)
        .map(|v| (v as u32).clamp(MIN_PX, MAX_PX))
        .unwrap_or(DEFAULT_PX);
    let quality = params
        .get("quality")
        .and_then(Value::as_u64)
        .map(|v| (v as u32).clamp(MIN_QUALITY, MAX_QUALITY))
        .unwrap_or(DEFAULT_QUALITY);

    handle_media_image_resolved(
        &canonical_key,
        &reference,
        cwd.as_deref(),
        max_px,
        quality,
        archive,
    )
}

fn load_archive_with_cwd_fallback(
    archive: &corral_core::media_archive::MediaArchive,
    canonical_key: &str,
    reference: &str,
    cwd: Option<&str>,
) -> Option<corral_core::media_archive::ArchivedMedia> {
    if let Some(hit) = archive.load(canonical_key, reference) {
        return Some(hit);
    }
    let normalized = corral_core::media_archive::normalize_local_ref(reference);
    if !Path::new(&normalized).is_absolute() {
        if let Some(base) = cwd.filter(|c| !c.trim().is_empty()) {
            let joined = expand_tilde(base).join(&normalized);
            return archive.load(canonical_key, &joined.to_string_lossy());
        }
    }
    None
}

/// Resolves, archives (write-through), falls back to archive on `not_found`, and encodes.
/// Callers MUST verify message containment before invoking this function.
fn handle_media_image_resolved(
    canonical_key: &str,
    reference: &str,
    cwd: Option<&str>,
    max_px: u32,
    quality: u32,
    archive: &corral_core::media_archive::MediaArchive,
) -> Result<Value, MediaError> {
    let (cache_key, raw) = if is_http_url(reference) {
        let ck = format!("url|{reference}|{max_px}|{quality}");
        if let Ok(mut guard) = preview_cache().lock() {
            if let Some(hit) = guard.get(&ck) {
                return Ok(hit.to_wire());
            }
        }
        (ck, fetch_http_image(reference)?)
    } else {
        match resolve_local_image(reference, cwd) {
            Ok(resolved) => {
                let meta = fs::metadata(&resolved)
                    .map_err(|_| MediaError::not_found("image not found"))?;
                if meta.len() > MAX_SOURCE_IMAGE_BYTES {
                    return Err(MediaError::unavailable("image too large"));
                }
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let ck = format!(
                    "file|{}|{mtime}|{}|{max_px}|{quality}",
                    resolved.display(),
                    meta.len()
                );
                if let Ok(mut guard) = preview_cache().lock() {
                    if let Some(hit) = guard.get(&ck) {
                        return Ok(hit.to_wire());
                    }
                }
                let bytes =
                    fs::read(&resolved).map_err(|_| MediaError::not_found("image not found"))?;
                let _ = archive.store(canonical_key, reference, &resolved, &bytes);
                (ck, bytes)
            }
            Err(err) if err.code == "not_found" => {
                let Some(archived) =
                    load_archive_with_cwd_fallback(archive, canonical_key, reference, cwd)
                else {
                    return Err(err);
                };
                let ck = format!(
                    "archive|{canonical_key}|{}|{max_px}|{quality}",
                    archived.sha256
                );
                if let Ok(mut guard) = preview_cache().lock() {
                    if let Some(hit) = guard.get(&ck) {
                        return Ok(hit.to_wire());
                    }
                }
                (ck, archived.bytes)
            }
            Err(err) => return Err(err),
        }
    };

    let encoded = encode_image_preview(&raw, max_px, quality)?;
    let wire = encoded.to_wire();
    if let Ok(mut guard) = preview_cache().lock() {
        guard.insert(cache_key, encoded);
    }
    Ok(wire)
}

pub fn handle_media_image(params: &Value) -> Result<Value, MediaError> {
    handle_media_image_inner(params, corral_core::media_archive::global_media_archive())
}

fn read_chain_document_text(path: &Path) -> Result<String, MediaError> {
    let meta = fs::metadata(path).map_err(|_| MediaError::not_found("file not found"))?;
    if meta.len() > MAX_CHAIN_HOP_BYTES {
        return Err(MediaError::unavailable("too_large"));
    }
    let raw = fs::read(path).map_err(|_| MediaError::not_found("file not found"))?;
    let probe = &raw[..raw.len().min(4096)];
    if raw.starts_with(&[0xff, 0xfe]) || raw.starts_with(&[0xfe, 0xff]) {
        let (chunks, _) = raw[2..].as_chunks::<2>();
        let units: Vec<u16> = chunks
            .iter()
            .map(|c| {
                if raw[0] == 0xff {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        return Ok(String::from_utf16_lossy(&units));
    }
    if probe.contains(&0) {
        return Err(MediaError::unavailable("binary_hop"));
    }
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

fn display_host_path(path: &Path) -> String {
    let home = corral_core::paths::home_dir();
    let home_str = home.to_string_lossy();
    let full = path.to_string_lossy();
    if full == home_str {
        "~".to_string()
    } else if let Some(rest) = full.strip_prefix(&format!("{home_str}/")) {
        format!("~/{rest}")
    } else {
        full.into_owned()
    }
}

fn guess_file_mime(path: &Path, sample: &[u8]) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "md" | "markdown" | "mdx" => "text/markdown",
        "txt" | "log" | "env" | "conf" | "cfg" | "ini" => "text/plain",
        "json" => "application/json",
        "jsonl" | "ndjson" => "application/x-ndjson",
        "yaml" | "yml" => "text/yaml",
        "toml" => "application/toml",
        "rs" => "text/plain",
        "py" => "text/x-python",
        "swift" => "text/x-swift",
        "ts" | "tsx" => "text/typescript",
        "js" | "jsx" => "text/javascript",
        "sh" | "zsh" | "bash" => "text/x-shellscript",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "csv" => "text/csv",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "heic" | "heif" => "image/heic",
        _ => sniff_image_mime(sample).unwrap_or("application/octet-stream"),
    }
}

fn file_sha256_hex(path: &Path) -> Result<String, MediaError> {
    let mut file = File::open(path).map_err(|_| MediaError::not_found("file not found"))?;
    let mut ctx = DigestContext::new(&SHA256);
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|_| MediaError::not_found("file read failed"))?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    let digest = ctx.finish();
    let mut hex = String::with_capacity(digest.as_ref().len() * 2);
    for b in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

pub fn read_file_slice(
    ref_str: &str,
    cwd: Option<&str>,
    offset: usize,
    max_bytes: Option<usize>,
) -> Result<Value, MediaError> {
    let resolved = resolve_local_file(ref_str, cwd)?;
    let meta = fs::metadata(&resolved).map_err(|_| MediaError::not_found("file not found"))?;
    let size_u64 = meta.len();
    if size_u64 > MAX_FILE_BYTES {
        return Err(MediaError::unavailable("too_large"));
    }
    let size = size_u64 as usize;
    let start = offset.min(size);
    let limit = max_bytes
        .unwrap_or(DEFAULT_FILE_SLICE_BYTES)
        .clamp(1, MAX_FILE_SLICE_BYTES);

    let sha256 = file_sha256_hex(&resolved)?;
    let mut file = File::open(&resolved).map_err(|_| MediaError::not_found("file not found"))?;
    let mut sample = [0u8; 64];
    let sample_n = file.read(&mut sample).unwrap_or(0);
    file.seek(SeekFrom::Start(start as u64))
        .map_err(|_| MediaError::not_found("file seek failed"))?;
    let mut chunk = vec![0u8; limit.min(size.saturating_sub(start))];
    let mut read_total = 0usize;
    while read_total < chunk.len() {
        let n = file
            .read(&mut chunk[read_total..])
            .map_err(|_| MediaError::not_found("file read failed"))?;
        if n == 0 {
            break;
        }
        read_total += n;
    }
    chunk.truncate(read_total);
    let end = start + chunk.len();
    let name = resolved
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file")
        .to_string();
    Ok(json!({
        "name": name,
        "display_path": display_host_path(&resolved),
        "mime": guess_file_mime(&resolved, &sample[..sample_n]),
        "size": size,
        "offset": start,
        "next_offset": end,
        "eof": end >= size,
        "sha256": sha256,
        "data": BASE64_STD.encode(&chunk),
    }))
}

pub fn handle_media_file(params: &Value) -> Result<Value, MediaError> {
    let key = params
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MediaError::usage("missing required param: key"))?;
    let seq = params
        .get("seq")
        .and_then(Value::as_u64)
        .ok_or_else(|| MediaError::usage("missing required param: seq"))?;
    let raw_ref = params
        .get("ref")
        .or_else(|| params.get("path"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let reference = normalize_ref(raw_ref);
    if reference.is_empty() {
        return Err(MediaError::not_found("file not found"));
    }

    let mut chain = Vec::new();
    if let Some(via_val) = params.get("via") {
        let Some(arr) = via_val.as_array() else {
            return Err(MediaError::usage("invalid via param"));
        };
        if arr.len() > MAX_FILE_CHAIN_DEPTH {
            return Err(MediaError::not_found("file not found"));
        }
        for item in arr {
            let Some(s) = item.as_str() else {
                return Err(MediaError::usage("invalid via entry"));
            };
            let hop = normalize_ref(s);
            if hop.is_empty() {
                return Err(MediaError::not_found("file not found"));
            }
            chain.push(hop);
        }
    }

    let (mut current_text, mut base_cwd) = message_text_and_cwd(key, seq)?;
    for hop in &chain {
        if !text_contains_any_candidate(&current_text, hop) {
            return Err(MediaError::not_found("hop not found in upstream document"));
        }
        let hop_path = resolve_local_file(hop, base_cwd.as_deref())?;
        current_text = read_chain_document_text(&hop_path)?;
        base_cwd = hop_path.parent().map(|p| p.display().to_string());
    }

    if !text_contains_any_candidate(&current_text, &reference) {
        return Err(MediaError::not_found("file reference not in message"));
    }

    let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
    let max_bytes = params
        .get("max_bytes")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    match read_file_slice(&reference, base_cwd.as_deref(), offset, max_bytes) {
        Ok(slice) => Ok(slice),
        Err(err) if err.code == "not_found" && chain.is_empty() => {
            let canonical_key = crate::rpc::resolve_canonical_session_key(key);
            if let Some(archived) = load_archive_with_cwd_fallback(
                corral_core::media_archive::global_media_archive(),
                &canonical_key,
                &reference,
                base_cwd.as_deref(),
            ) {
                return Ok(slice_archived_media(&archived, offset, max_bytes));
            }
            Err(err)
        }
        Err(err) => Err(err),
    }
}

fn slice_archived_media(
    archived: &corral_core::media_archive::ArchivedMedia,
    offset: usize,
    max_bytes: Option<usize>,
) -> Value {
    let size = archived.bytes.len();
    let start = offset.min(size);
    let limit = max_bytes
        .unwrap_or(DEFAULT_FILE_SLICE_BYTES)
        .clamp(1, MAX_FILE_SLICE_BYTES);
    let end = start.saturating_add(limit).min(size);
    let source_path = Path::new(&archived.source_path);
    let name = source_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("image")
        .to_string();
    json!({
        "name": name,
        "display_path": display_host_path(source_path),
        "mime": archived.mime,
        "size": size,
        "offset": start,
        "next_offset": end,
        "eof": end >= size,
        "sha256": archived.sha256,
        "data": BASE64_STD.encode(&archived.bytes[start..end]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_png_1x1() -> Vec<u8> {
        // Valid 1x1 transparent PNG
        BASE64_STD
            .decode(
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=",
            )
            .expect("valid base64 png")
    }

    #[test]
    fn resolves_file_url_percent_encoded_and_relative_image_paths() {
        let dir = TempDirGuard::new("corral-media-test").unwrap();
        let img = dir.path().join("my shot.png");
        fs::write(&img, tiny_png_1x1()).unwrap();

        let file_url = format!("file://{}/my%20shot.png", dir.path().display());
        let resolved_url = resolve_local_image(&file_url, None).unwrap();
        assert_eq!(resolved_url, fs::canonicalize(&img).unwrap());

        let resolved_rel =
            resolve_local_image("my shot.png", Some(&dir.path().display().to_string())).unwrap();
        assert_eq!(resolved_rel, fs::canonicalize(&img).unwrap());

        let msg = format!("![shot]({file_url})");
        assert!(text_contains_any_candidate(&msg, &file_url));
    }

    #[test]
    fn resolves_file_url_with_line_anchor_and_reads_slice_with_sha256() {
        let dir = TempDirGuard::new("corral-media-file-test").unwrap();
        let note = dir.path().join("notes.md");
        fs::write(&note, "hello markdown\nsecond line\n").unwrap();

        let link = format!("file://{}#L1-L2", note.display());
        let slice = read_file_slice(&link, None, 0, Some(1024)).unwrap();
        assert_eq!(slice["name"], "notes.md");
        assert_eq!(slice["mime"], "text/markdown");
        assert_eq!(slice["eof"], true);
        assert_eq!(slice["offset"], 0);
        assert_eq!(slice["size"], 27);
        assert!(!slice["sha256"].as_str().unwrap_or("").is_empty());
        let decoded = BASE64_STD.decode(slice["data"].as_str().unwrap()).unwrap();
        assert_eq!(decoded, b"hello markdown\nsecond line\n");
    }

    #[test]
    fn encodes_small_png_losslessly_with_real_dimensions() {
        let raw = tiny_png_1x1();
        let preview = encode_image_preview(&raw, 1080, 70).unwrap();
        assert_eq!(preview.mime, "image/png");
        assert_eq!(preview.width, 1);
        assert_eq!(preview.height, 1);
        assert_eq!(preview.source_width, 1);
        assert_eq!(preview.source_height, 1);
        assert_eq!(preview.data, raw);
    }

    #[test]
    fn containment_rejects_unreferenced_path_and_directories() {
        let dir = TempDirGuard::new("corral-media-guard-test").unwrap();
        let err = resolve_local_file(&dir.path().display().to_string(), None).unwrap_err();
        assert_eq!(err.code, "unavailable");
        assert_eq!(err.message, "is_directory");

        assert!(!text_contains_any_candidate(
            "See [notes.md](file:///tmp/notes.md)",
            "file:///etc/passwd"
        ));
    }

    fn make_test_gif(width: u16, height: u16, frames: usize, comment_padding: usize) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"GIF89a");
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        // GCT flag = 1, 2-color table (size code 0 -> 2 entries = 6 bytes)
        out.push(0x80);
        out.push(0x00);
        out.push(0x00);
        // 2 RGB entries (black, white)
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF]);

        if comment_padding > 0 {
            out.push(0x21);
            out.push(0xFE);
            let mut remaining = comment_padding;
            while remaining > 0 {
                let chunk = remaining.min(255);
                out.push(chunk as u8);
                // Include 0x2C bytes inside extension sub-blocks to verify parser ignores them.
                out.extend(std::iter::repeat_n(0x2C, chunk));
                remaining -= chunk;
            }
            out.push(0x00);
        }

        for _ in 0..frames {
            // Graphics Control Extension (delay 10 = 100ms)
            out.extend_from_slice(&[0x21, 0xF9, 0x04, 0x00, 0x0A, 0x00, 0x00, 0x00]);
            // Image Descriptor (1x1 at 0,0)
            out.push(0x2C);
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.push(0x00);
            // LZW min code size = 2, single minimal data sub-block
            out.extend_from_slice(&[0x02, 0x02, 0x44, 0x01, 0x00]);
        }
        out.push(0x3B);
        out
    }

    #[test]
    fn animated_gif_detection_and_passthrough_preserve_frames() {
        let static_gif = make_test_gif(64, 64, 1, 512);
        assert!(!is_animated_gif(&static_gif));

        // Animated GIF larger than tier budget_for(640) (~143KB) and wider than max_px=640
        // must still pass through untouched as image/gif while under HARD_IMAGE_BUDGET.
        let animated_gif = make_test_gif(1600, 1200, 2, 220_000);
        assert!(is_animated_gif(&animated_gif));
        assert!(animated_gif.len() > budget_for(640));
        assert!(animated_gif.len() <= HARD_IMAGE_BUDGET);

        let preview = encode_image_preview(&animated_gif, 640, 55).unwrap();
        assert_eq!(preview.mime, "image/gif");
        assert!(preview.animated);
        assert_eq!(preview.data, animated_gif);
        assert_eq!(preview.width, 1600);
        assert_eq!(preview.height, 1200);
        let wire = preview.to_wire();
        assert_eq!(wire["animated"], true);
        assert_eq!(wire["source_mime"], "image/gif");
    }

    #[test]
    fn png_preview_does_not_bloat_past_original_when_original_fits_budget() {
        // Construct a valid tiny-byte large-dimension PNG via sips/minimal check
        // or test directly with a real palette PNG if available; here we build a
        // minimal valid 2000x1000 1-bit PNG (very small compressed bytes) so
        // `sw > max_px` enters `encode_with_sips` where `sips` expands to 32-bit RGBA.
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for &b in bytes {
                crc ^= b as u32;
                for _ in 0..8 {
                    crc = if (crc & 1) != 0 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }
        fn chunk(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(12 + payload.len());
            out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            out.extend_from_slice(tag);
            out.extend_from_slice(payload);
            let mut crc_in = Vec::with_capacity(4 + payload.len());
            crc_in.extend_from_slice(tag);
            crc_in.extend_from_slice(payload);
            out.extend_from_slice(&crc32(&crc_in).to_be_bytes());
            out
        }
        if !Path::new("/usr/bin/sips").is_file() {
            return;
        }
        // Create a 2000x1200 solid PNG using sips? Better: compress a minimal 1-bit 2000x1200 PNG.
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&2000u32.to_be_bytes());
        ihdr.extend_from_slice(&1200u32.to_be_bytes());
        ihdr.extend_from_slice(&[1, 0, 0, 0, 0]); // 1-bit grayscale
        let row_len = 1 + 250; // filter byte + 2000/8 bytes
        let raw_scanlines = vec![0u8; row_len * 1200];
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        std::io::Write::write_all(&mut encoder, &raw_scanlines).unwrap();
        let idat = encoder.finish().unwrap();
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&chunk(b"IHDR", &ihdr));
        png.extend_from_slice(&chunk(b"IDAT", &idat));
        png.extend_from_slice(&chunk(b"IEND", &[]));

        let preview = encode_image_preview(&png, 1600, 78).unwrap();
        assert_eq!(preview.mime, "image/png");
        assert!(
            preview.data.len() <= png.len(),
            "resized PNG ({}) must not bloat past original PNG ({})",
            preview.data.len(),
            png.len()
        );
    }

    #[test]
    fn media_image_falls_back_to_archive_after_ephemeral_file_deleted_and_memory_lru_cleared() {
        let work = TempDirGuard::new("corral-media-archive-e2e").unwrap();
        let archive_dir = work.path().join("archive");
        let archive = corral_core::media_archive::MediaArchive::with_root_and_limit(
            archive_dir,
            10 * 1024 * 1024,
        );
        let src = work.path().join("ephemeral-coco.png");
        let raw = tiny_png_1x1();
        fs::write(&src, &raw).unwrap();
        let src_str = src.display().to_string();

        // First call reads live file and writes through to durable archive.
        let first = handle_media_image_resolved("pi:coco-e2e", &src_str, None, 1080, 70, &archive)
            .expect("live image must succeed");
        assert_eq!(first["mime"], "image/png");

        // Wipe both ephemeral source file AND volatile in-memory LRU.
        fs::remove_file(&src).unwrap();
        if let Ok(mut guard) = preview_cache().lock() {
            guard.entries.clear();
        }

        // Second call must transparently fall back to the durable archive.
        let second = handle_media_image_resolved("pi:coco-e2e", &src_str, None, 1080, 70, &archive)
            .expect("archived image must survive source deletion and LRU clear");
        assert_eq!(second["mime"], "image/png");
        assert_eq!(second["data"], first["data"]);

        // Containment / session isolation: a different session must get not_found.
        let other = handle_media_image_resolved("pi:other", &src_str, None, 1080, 70, &archive)
            .expect_err("archive must stay scoped per session");
        assert_eq!(other.code, "not_found");
    }

    #[test]
    fn media_file_slice_falls_back_to_archive_after_source_deleted() {
        let work = TempDirGuard::new("corral-media-file-archive").unwrap();
        let archive = corral_core::media_archive::MediaArchive::with_root_and_limit(
            work.path().join("archive"),
            10 * 1024 * 1024,
        );
        let gif = make_test_gif(32, 32, 2, 128);
        let src = work.path().join("anim.gif");
        fs::write(&src, &gif).unwrap();
        let src_str = src.display().to_string();
        assert!(archive.store("pi:anim", &src_str, &src, &gif));
        fs::remove_file(&src).unwrap();

        let archived = archive.load("pi:anim", &src_str).expect("archived gif");
        let slice = slice_archived_media(&archived, 0, Some(64));
        assert_eq!(slice["name"], "anim.gif");
        assert_eq!(slice["mime"], "image/gif");
        assert_eq!(slice["size"], gif.len());
        assert_eq!(slice["offset"], 0);
        assert_eq!(slice["next_offset"], 64);
        assert_eq!(slice["eof"], false);
        let chunk = BASE64_STD.decode(slice["data"].as_str().unwrap()).unwrap();
        assert_eq!(chunk, &gif[..64]);
    }
}
