//! Pure-Rust tiered Unicode mosaic renderer, Markdown image parser, and bounded
//! async LRU cache for inline images inside Corral TUI ChatMode.
//!
//! Renders `![alt](src)` as ordinary RLE-merged `Vec<Line<'static>>` rows so
//! images scroll seamlessly inside `corral-tui`'s transcript without terminal
//! graphics-protocol flicker, tmux passthrough setup, or modal occlusion bugs.
//!
//! Verified Unicode 13 (`SEXTANTS`) and Unicode 16 (`OCTANTS`) tables adapted
//! from `logo-art` (MIT License, Copyright Enzo Lombardi).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use corral_core::media_archive::{normalize_local_ref, MediaArchive, MAX_ARCHIVE_FILE_BYTES};
use image::{DynamicImage, GenericImageView};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

pub const MAX_IMAGES_PER_MESSAGE: usize = 6;
pub const MAX_IMAGE_COLS: usize = 84;
pub const MIN_IMAGE_COLS: usize = 12;
pub const MAX_IMAGE_ROWS: usize = 28;
pub const MAX_CACHE_ENTRIES: usize = 48;
pub const MAX_IN_FLIGHT: usize = 4;

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff"];

// Row-major bit order: bit 0 = top-left.
const QUADRANTS: [char; 16] = [
    '\u{20}', '\u{2598}', '\u{259D}', '\u{2580}', '\u{2596}', '\u{258C}', '\u{259E}', '\u{259B}',
    '\u{2597}', '\u{259A}', '\u{2590}', '\u{259C}', '\u{2584}', '\u{2599}', '\u{259F}', '\u{2588}',
];

const SEXTANTS: [char; 64] = [
    '\u{20}',
    '\u{1FB00}',
    '\u{1FB01}',
    '\u{1FB02}',
    '\u{1FB03}',
    '\u{1FB04}',
    '\u{1FB05}',
    '\u{1FB06}',
    '\u{1FB07}',
    '\u{1FB08}',
    '\u{1FB09}',
    '\u{1FB0A}',
    '\u{1FB0B}',
    '\u{1FB0C}',
    '\u{1FB0D}',
    '\u{1FB0E}',
    '\u{1FB0F}',
    '\u{1FB10}',
    '\u{1FB11}',
    '\u{1FB12}',
    '\u{1FB13}',
    '\u{258C}',
    '\u{1FB14}',
    '\u{1FB15}',
    '\u{1FB16}',
    '\u{1FB17}',
    '\u{1FB18}',
    '\u{1FB19}',
    '\u{1FB1A}',
    '\u{1FB1B}',
    '\u{1FB1C}',
    '\u{1FB1D}',
    '\u{1FB1E}',
    '\u{1FB1F}',
    '\u{1FB20}',
    '\u{1FB21}',
    '\u{1FB22}',
    '\u{1FB23}',
    '\u{1FB24}',
    '\u{1FB25}',
    '\u{1FB26}',
    '\u{1FB27}',
    '\u{2590}',
    '\u{1FB28}',
    '\u{1FB29}',
    '\u{1FB2A}',
    '\u{1FB2B}',
    '\u{1FB2C}',
    '\u{1FB2D}',
    '\u{1FB2E}',
    '\u{1FB2F}',
    '\u{1FB30}',
    '\u{1FB31}',
    '\u{1FB32}',
    '\u{1FB33}',
    '\u{1FB34}',
    '\u{1FB35}',
    '\u{1FB36}',
    '\u{1FB37}',
    '\u{1FB38}',
    '\u{1FB39}',
    '\u{1FB3A}',
    '\u{1FB3B}',
    '\u{2588}',
];

const OCTANTS: [char; 256] = [
    '\u{20}',
    '\u{1CEA8}',
    '\u{1CEAB}',
    '\u{1FB82}',
    '\u{1CD00}',
    '\u{2598}',
    '\u{1CD01}',
    '\u{1CD02}',
    '\u{1CD03}',
    '\u{1CD04}',
    '\u{259D}',
    '\u{1CD05}',
    '\u{1CD06}',
    '\u{1CD07}',
    '\u{1CD08}',
    '\u{2580}',
    '\u{1CD09}',
    '\u{1CD0A}',
    '\u{1CD0B}',
    '\u{1CD0C}',
    '\u{1FBE6}',
    '\u{1CD0D}',
    '\u{1CD0E}',
    '\u{1CD0F}',
    '\u{1CD10}',
    '\u{1CD11}',
    '\u{1CD12}',
    '\u{1CD13}',
    '\u{1CD14}',
    '\u{1CD15}',
    '\u{1CD16}',
    '\u{1CD17}',
    '\u{1CD18}',
    '\u{1CD19}',
    '\u{1CD1A}',
    '\u{1CD1B}',
    '\u{1CD1C}',
    '\u{1CD1D}',
    '\u{1CD1E}',
    '\u{1CD1F}',
    '\u{1FBE7}',
    '\u{1CD20}',
    '\u{1CD21}',
    '\u{1CD22}',
    '\u{1CD23}',
    '\u{1CD24}',
    '\u{1CD25}',
    '\u{1CD26}',
    '\u{1CD27}',
    '\u{1CD28}',
    '\u{1CD29}',
    '\u{1CD2A}',
    '\u{1CD2B}',
    '\u{1CD2C}',
    '\u{1CD2D}',
    '\u{1CD2E}',
    '\u{1CD2F}',
    '\u{1CD30}',
    '\u{1CD31}',
    '\u{1CD32}',
    '\u{1CD33}',
    '\u{1CD34}',
    '\u{1CD35}',
    '\u{1FB85}',
    '\u{1CEA3}',
    '\u{1CD36}',
    '\u{1CD37}',
    '\u{1CD38}',
    '\u{1CD39}',
    '\u{1CD3A}',
    '\u{1CD3B}',
    '\u{1CD3C}',
    '\u{1CD3D}',
    '\u{1CD3E}',
    '\u{1CD3F}',
    '\u{1CD40}',
    '\u{1CD41}',
    '\u{1CD42}',
    '\u{1CD43}',
    '\u{1CD44}',
    '\u{2596}',
    '\u{1CD45}',
    '\u{1CD46}',
    '\u{1CD47}',
    '\u{1CD48}',
    '\u{258C}',
    '\u{1CD49}',
    '\u{1CD4A}',
    '\u{1CD4B}',
    '\u{1CD4C}',
    '\u{259E}',
    '\u{1CD4D}',
    '\u{1CD4E}',
    '\u{1CD4F}',
    '\u{1CD50}',
    '\u{259B}',
    '\u{1CD51}',
    '\u{1CD52}',
    '\u{1CD53}',
    '\u{1CD54}',
    '\u{1CD55}',
    '\u{1CD56}',
    '\u{1CD57}',
    '\u{1CD58}',
    '\u{1CD59}',
    '\u{1CD5A}',
    '\u{1CD5B}',
    '\u{1CD5C}',
    '\u{1CD5D}',
    '\u{1CD5E}',
    '\u{1CD5F}',
    '\u{1CD60}',
    '\u{1CD61}',
    '\u{1CD62}',
    '\u{1CD63}',
    '\u{1CD64}',
    '\u{1CD65}',
    '\u{1CD66}',
    '\u{1CD67}',
    '\u{1CD68}',
    '\u{1CD69}',
    '\u{1CD6A}',
    '\u{1CD6B}',
    '\u{1CD6C}',
    '\u{1CD6D}',
    '\u{1CD6E}',
    '\u{1CD6F}',
    '\u{1CD70}',
    '\u{1CEA0}',
    '\u{1CD71}',
    '\u{1CD72}',
    '\u{1CD73}',
    '\u{1CD74}',
    '\u{1CD75}',
    '\u{1CD76}',
    '\u{1CD77}',
    '\u{1CD78}',
    '\u{1CD79}',
    '\u{1CD7A}',
    '\u{1CD7B}',
    '\u{1CD7C}',
    '\u{1CD7D}',
    '\u{1CD7E}',
    '\u{1CD7F}',
    '\u{1CD80}',
    '\u{1CD81}',
    '\u{1CD82}',
    '\u{1CD83}',
    '\u{1CD84}',
    '\u{1CD85}',
    '\u{1CD86}',
    '\u{1CD87}',
    '\u{1CD88}',
    '\u{1CD89}',
    '\u{1CD8A}',
    '\u{1CD8B}',
    '\u{1CD8C}',
    '\u{1CD8D}',
    '\u{1CD8E}',
    '\u{1CD8F}',
    '\u{2597}',
    '\u{1CD90}',
    '\u{1CD91}',
    '\u{1CD92}',
    '\u{1CD93}',
    '\u{259A}',
    '\u{1CD94}',
    '\u{1CD95}',
    '\u{1CD96}',
    '\u{1CD97}',
    '\u{2590}',
    '\u{1CD98}',
    '\u{1CD99}',
    '\u{1CD9A}',
    '\u{1CD9B}',
    '\u{259C}',
    '\u{1CD9C}',
    '\u{1CD9D}',
    '\u{1CD9E}',
    '\u{1CD9F}',
    '\u{1CDA0}',
    '\u{1CDA1}',
    '\u{1CDA2}',
    '\u{1CDA3}',
    '\u{1CDA4}',
    '\u{1CDA5}',
    '\u{1CDA6}',
    '\u{1CDA7}',
    '\u{1CDA8}',
    '\u{1CDA9}',
    '\u{1CDAA}',
    '\u{1CDAB}',
    '\u{2582}',
    '\u{1CDAC}',
    '\u{1CDAD}',
    '\u{1CDAE}',
    '\u{1CDAF}',
    '\u{1CDB0}',
    '\u{1CDB1}',
    '\u{1CDB2}',
    '\u{1CDB3}',
    '\u{1CDB4}',
    '\u{1CDB5}',
    '\u{1CDB6}',
    '\u{1CDB7}',
    '\u{1CDB8}',
    '\u{1CDB9}',
    '\u{1CDBA}',
    '\u{1CDBB}',
    '\u{1CDBC}',
    '\u{1CDBD}',
    '\u{1CDBE}',
    '\u{1CDBF}',
    '\u{1CDC0}',
    '\u{1CDC1}',
    '\u{1CDC2}',
    '\u{1CDC3}',
    '\u{1CDC4}',
    '\u{1CDC5}',
    '\u{1CDC6}',
    '\u{1CDC7}',
    '\u{1CDC8}',
    '\u{1CDC9}',
    '\u{1CDCA}',
    '\u{1CDCB}',
    '\u{1CDCC}',
    '\u{1CDCD}',
    '\u{1CDCE}',
    '\u{1CDCF}',
    '\u{1CDD0}',
    '\u{1CDD1}',
    '\u{1CDD2}',
    '\u{1CDD3}',
    '\u{1CDD4}',
    '\u{1CDD5}',
    '\u{1CDD6}',
    '\u{1CDD7}',
    '\u{1CDD8}',
    '\u{1CDD9}',
    '\u{1CDDA}',
    '\u{2584}',
    '\u{1CDDB}',
    '\u{1CDDC}',
    '\u{1CDDD}',
    '\u{1CDDE}',
    '\u{2599}',
    '\u{1CDDF}',
    '\u{1CDE0}',
    '\u{1CDE1}',
    '\u{1CDE2}',
    '\u{259F}',
    '\u{1CDE3}',
    '\u{2586}',
    '\u{1CDE4}',
    '\u{1CDE5}',
    '\u{2588}',
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageSymbolTier {
    Off,
    HalfBlock,
    Quadrant,
    Sextant,
    Octant,
}

impl ImageSymbolTier {
    pub fn grid(self) -> (usize, usize) {
        match self {
            Self::Off | Self::HalfBlock => (1, 2),
            Self::Quadrant => (2, 2),
            Self::Sextant => (2, 3),
            Self::Octant => (2, 4),
        }
    }

    /// Detect the finest safe Unicode mosaic tier for the current terminal.
    /// Honors `CORRAL_CHAT_IMAGE_MODE` (fallback `SC_CHAT_IMAGE_MODE`).
    pub fn detect() -> Self {
        let override_val = std::env::var("CORRAL_CHAT_IMAGE_MODE")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("SC_CHAT_IMAGE_MODE")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
        Self::for_env(
            override_val.as_deref(),
            std::env::var("TERM_PROGRAM").ok().as_deref(),
            std::env::var("TERM").ok().as_deref(),
            std::env::var("LC_TERMINAL").ok().as_deref(),
            std::env::var("KITTY_WINDOW_ID").is_ok(),
            std::env::var("WT_SESSION").is_ok(),
        )
    }

    pub fn for_env(
        override_mode: Option<&str>,
        term_program: Option<&str>,
        term: Option<&str>,
        lc_terminal: Option<&str>,
        has_kitty_window: bool,
        has_wt_session: bool,
    ) -> Self {
        if let Some(raw) = override_mode {
            match raw.trim().to_ascii_lowercase().as_str() {
                "off" | "none" | "0" | "false" => return Self::Off,
                "half" | "halfblock" | "halfblocks" => return Self::HalfBlock,
                "quad" | "quadrant" => return Self::Quadrant,
                "sextant" => return Self::Sextant,
                "octant" => return Self::Octant,
                "auto" | "" => {}
                _ => {}
            }
        }
        let tp = term_program.unwrap_or_default().to_ascii_lowercase();
        let tm = term.unwrap_or_default().to_ascii_lowercase();
        let lc = lc_terminal.unwrap_or_default().to_ascii_lowercase();

        if has_kitty_window
            || tp.contains("ghostty")
            || tp.contains("kitty")
            || tm.contains("kitty")
            || tm.contains("ghostty")
            || lc.contains("ghostty")
            || lc.contains("kitty")
        {
            return Self::Octant;
        }
        if has_wt_session
            || tp.contains("wezterm")
            || tp.contains("alacritty")
            || tp.contains("foot")
            || tm.starts_with("foot")
            || tm.contains("alacritty")
            || tm.contains("wezterm")
        {
            return Self::Sextant;
        }
        if tm == "linux" || tm == "dumb" {
            return Self::HalfBlock;
        }
        // Safe default for iTerm2, VS Code / xterm.js, Terminal.app, and unknown SSH clients:
        // Quadrant (U+2596..259F) has broad macOS system & Nerd Font coverage with zero tofu.
        Self::Quadrant
    }
}

pub fn detect_truecolor() -> bool {
    let ct = std::env::var("COLORTERM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if ct.contains("truecolor") || ct.contains("24bit") {
        return true;
    }
    let tp = std::env::var("TERM_PROGRAM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let tm = std::env::var("TERM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    tp.contains("ghostty")
        || tp.contains("iterm")
        || tp.contains("wezterm")
        || tp.contains("kitty")
        || tp.contains("alacritty")
        || tp.contains("vscode")
        || tm.contains("direct")
        || tm.contains("truecolor")
}

pub fn color_to_rgb(c: Color, fallback: [u8; 3]) -> [u8; 3] {
    match c {
        Color::Rgb(r, g, b) => [r, g, b],
        Color::Black => [0, 0, 0],
        Color::White => [255, 255, 255],
        _ => fallback,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkdownImageRef {
    pub raw_ref: String,
    pub alt: String,
    pub is_remote: bool,
}

impl MarkdownImageRef {
    pub fn display_name(&self) -> String {
        let alt = self.alt.trim();
        if !alt.is_empty() {
            return alt.to_string();
        }
        let cleaned = normalize_local_ref(&self.raw_ref);
        let stripped = cleaned.split('?').next().unwrap_or(&cleaned);
        stripped
            .rsplit('/')
            .find(|s| !s.is_empty())
            .unwrap_or(stripped)
            .to_string()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LineSegment {
    Text(String),
    Image(MarkdownImageRef),
}

fn is_remote_url(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn looks_like_image_ref(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if is_remote_url(trimmed) {
        return true;
    }
    let normalized = normalize_local_ref(trimmed);
    Path::new(&normalized)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| IMAGE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

fn parse_md_image_at(line: &str, start: usize) -> Option<(MarkdownImageRef, usize)> {
    let rest = &line[start..];
    if !rest.starts_with("![") {
        return None;
    }
    let after_open = &rest[2..];
    let close_bracket = after_open.find(']')?;
    let alt = after_open[..close_bracket].trim();
    let after_bracket = &after_open[close_bracket + 1..];
    if !after_bracket.starts_with('(') {
        return None;
    }
    let after_paren = &after_bracket[1..];
    let lead_ws = after_paren.len() - after_paren.trim_start().len();
    let body = &after_paren[lead_ws..];

    let (target_raw, consumed_after_paren) = if let Some(after_lt) = body.strip_prefix('<') {
        let close_lt = after_lt.find('>')?;
        let target = after_lt[..close_lt].trim();
        let tail = &after_lt[close_lt + 1..];
        let close_p = tail.find(')')?;
        (target, lead_ws + 1 + close_lt + 1 + close_p + 1)
    } else {
        let close_p = body.find(')')?;
        let inner = body[..close_p].trim();
        // Support optional `"title"` / `'title'` suffix after whitespace.
        let target = match inner.find(|c: char| c.is_whitespace()) {
            Some(ws_pos) => inner[..ws_pos].trim(),
            None => inner,
        };
        (target, lead_ws + close_p + 1)
    };

    if target_raw.is_empty() || !looks_like_image_ref(target_raw) {
        return None;
    }
    let is_remote = is_remote_url(target_raw);
    let total_len = 2 + close_bracket + 1 + 1 + consumed_after_paren;
    Some((
        MarkdownImageRef {
            raw_ref: target_raw.to_string(),
            alt: alt.to_string(),
            is_remote,
        },
        start + total_len,
    ))
}

/// Split a single Markdown line (outside fenced code blocks) into prose segments
/// and `![alt](src)` image references. Unrecognized or malformed `![...]` stays text.
pub fn parse_markdown_image_segments(line: &str) -> Vec<LineSegment> {
    if !line.contains("![") {
        return vec![LineSegment::Text(line.to_string())];
    }
    let mut segs = Vec::new();
    let mut cur = 0usize;
    let mut text_start = 0usize;
    let mut in_inline_code = false;
    while cur < line.len() {
        let ch = line[cur..].chars().next().unwrap();
        if ch == '`' {
            in_inline_code = !in_inline_code;
            cur += 1;
            continue;
        }
        if !in_inline_code && ch == '!' {
            if let Some((img_ref, end)) = parse_md_image_at(line, cur) {
                if cur > text_start {
                    segs.push(LineSegment::Text(line[text_start..cur].to_string()));
                }
                segs.push(LineSegment::Image(img_ref));
                cur = end;
                text_start = end;
                continue;
            }
        }
        cur += ch.len_utf8();
    }
    if text_start < line.len() {
        segs.push(LineSegment::Text(line[text_start..].to_string()));
    }
    if segs.is_empty() {
        segs.push(LineSegment::Text(String::new()));
    }
    segs
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ChatImageCacheKey {
    pub session_key: String,
    pub raw_ref: String,
    pub cols: usize,
    pub max_rows: usize,
    pub tier: ImageSymbolTier,
    pub bg_rgb: [u8; 3],
    pub truecolor: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatImageViewerTarget {
    pub session_key: String,
    pub session_cwd: String,
    pub raw_ref: String,
    pub display_name: String,
    pub open_path: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct ChatImageLoadReq {
    pub key: ChatImageCacheKey,
    pub session_cwd: String,
}

#[derive(Clone, Debug)]
pub struct RenderedChatImage {
    pub lines: Vec<Line<'static>>,
    pub cols: usize,
    pub rows: usize,
    pub src_w: u32,
    pub src_h: u32,
    pub open_path: Option<PathBuf>,
}

#[derive(Debug)]
enum ChatImageEntry {
    Ready {
        image: Arc<RenderedChatImage>,
        last_used: u64,
    },
    Failed {
        last_used: u64,
    },
}

pub enum ChatImageLookup {
    Ready(Arc<RenderedChatImage>),
    Pending,
    Failed,
}

#[derive(Debug)]
pub struct ChatImageCache {
    pub tier: ImageSymbolTier,
    pub truecolor: bool,
    pub generation: u64,
    clock: u64,
    entries: HashMap<ChatImageCacheKey, ChatImageEntry>,
    in_flight: HashSet<ChatImageCacheKey>,
    pending_requests: Vec<ChatImageLoadReq>,
}

impl Default for ChatImageCache {
    fn default() -> Self {
        Self::new_from_env()
    }
}

impl ChatImageCache {
    pub fn new_from_env() -> Self {
        Self {
            tier: ImageSymbolTier::detect(),
            truecolor: detect_truecolor(),
            generation: 0,
            clock: 0,
            entries: HashMap::new(),
            in_flight: HashSet::new(),
            pending_requests: Vec::new(),
        }
    }

    pub fn with_mode(tier: ImageSymbolTier, truecolor: bool) -> Self {
        Self {
            tier,
            truecolor,
            generation: 0,
            clock: 0,
            entries: HashMap::new(),
            in_flight: HashSet::new(),
            pending_requests: Vec::new(),
        }
    }

    fn tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    pub fn lookup_or_enqueue(
        &mut self,
        key: ChatImageCacheKey,
        session_cwd: &str,
        allow_enqueue: bool,
    ) -> ChatImageLookup {
        let now = self.tick();
        if let Some(entry) = self.entries.get_mut(&key) {
            return match entry {
                ChatImageEntry::Ready { image, last_used } => {
                    *last_used = now;
                    ChatImageLookup::Ready(Arc::clone(image))
                }
                ChatImageEntry::Failed { last_used } => {
                    *last_used = now;
                    ChatImageLookup::Failed
                }
            };
        }
        if allow_enqueue && !self.in_flight.contains(&key) && self.in_flight.len() < MAX_IN_FLIGHT {
            self.in_flight.insert(key.clone());
            self.pending_requests.push(ChatImageLoadReq {
                key,
                session_cwd: session_cwd.to_string(),
            });
        }
        ChatImageLookup::Pending
    }

    pub fn take_pending(&mut self) -> Vec<ChatImageLoadReq> {
        std::mem::take(&mut self.pending_requests)
    }

    pub fn complete(&mut self, key: ChatImageCacheKey, result: Option<Arc<RenderedChatImage>>) {
        self.in_flight.remove(&key);
        let now = self.tick();
        let entry = match result {
            Some(image) => ChatImageEntry::Ready {
                image,
                last_used: now,
            },
            None => ChatImageEntry::Failed { last_used: now },
        };
        self.entries.insert(key, entry);
        self.evict_lru();
        self.generation = self.generation.wrapping_add(1);
    }

    #[cfg(test)]
    pub fn render_and_insert_sync(&mut self, req: ChatImageLoadReq) {
        let res = load_and_render(&req).map(Arc::new);
        self.complete(req.key, res);
    }

    fn evict_lru(&mut self) {
        while self.entries.len() > MAX_CACHE_ENTRIES {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, e)| match e {
                    ChatImageEntry::Ready { last_used, .. }
                    | ChatImageEntry::Failed { last_used } => *last_used,
                })
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => {
                    self.entries.remove(&k);
                }
                None => break,
            }
        }
    }
}

fn resolve_image_bytes(
    session_key: &str,
    raw_ref: &str,
    session_cwd: &str,
) -> Option<(Vec<u8>, Option<PathBuf>)> {
    let normalized = normalize_local_ref(raw_ref);
    if normalized.is_empty() {
        return None;
    }
    let mut path = PathBuf::from(&normalized);
    if !path.is_absolute() {
        let base = session_cwd.trim();
        if !base.is_empty() {
            path = PathBuf::from(normalize_local_ref(base)).join(path);
        }
    }
    if path.is_file() {
        let meta = fs::metadata(&path).ok()?;
        if meta.len() > MAX_ARCHIVE_FILE_BYTES as u64 {
            return None;
        }
        if let Ok(bytes) = fs::read(&path) {
            return Some((bytes, Some(path)));
        }
    }
    let archive = MediaArchive::default_instance();
    if let Some(archived) = archive.load(session_key, raw_ref) {
        if archived.bytes.len() <= MAX_ARCHIVE_FILE_BYTES {
            let open_path = PathBuf::from(&archived.source_path);
            let existing = open_path.is_file().then_some(open_path);
            return Some((archived.bytes, existing));
        }
    }
    None
}

pub fn load_and_render(req: &ChatImageLoadReq) -> Option<RenderedChatImage> {
    if req.key.tier == ImageSymbolTier::Off {
        return None;
    }
    let (bytes, open_path) =
        resolve_image_bytes(&req.key.session_key, &req.key.raw_ref, &req.session_cwd)?;
    render_bytes_to_lines_bounded(
        &bytes,
        req.key.cols,
        req.key.max_rows,
        req.key.tier,
        req.key.bg_rgb,
        req.key.truecolor,
        open_path,
    )
}

fn srgb_to_linear_lut() -> &'static [f32; 256] {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut lut = [0.0f32; 256];
        for (i, slot) in lut.iter_mut().enumerate() {
            let x = i as f32 / 255.0;
            *slot = if x <= 0.04045 {
                x / 12.92
            } else {
                ((x + 0.055) / 1.055).powf(2.4)
            };
        }
        lut
    })
}

#[inline]
fn linear_to_srgb_u8(x: f32) -> u8 {
    let c = x.clamp(0.0, 1.0);
    let s = if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

#[inline]
fn linear_rgb_to_oklab(r: f32, g: f32, b: f32) -> [f32; 3] {
    let l = 0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_995 * b;
    let m = 0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b;
    let s = 0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b;
    let l_ = l.max(0.0).cbrt();
    let m_ = m.max(0.0).cbrt();
    let s_ = s.max(0.0).cbrt();
    [
        0.210_454_26 * l_ + 0.793_617_8 * m_ - 0.004_072_047 * s_,
        1.977_998_5 * l_ - 2.428_592_2 * m_ + 0.450_593_7 * s_,
        0.025_904_037 * l_ + 0.782_771_77 * m_ - 0.808_675_77 * s_,
    ]
}

#[inline]
fn oklab_to_srgb_u8(lab: [f32; 3]) -> [u8; 3] {
    let l_ = lab[0] + 0.396_337_78 * lab[1] + 0.215_803_76 * lab[2];
    let m_ = lab[0] - 0.105_561_346 * lab[1] - 0.063_854_17 * lab[2];
    let s_ = lab[0] - 0.089_484_18 * lab[1] - 1.291_485_5 * lab[2];
    let l = l_ * l_ * l_;
    let m = m_ * m_ * m_;
    let s = s_ * s_ * s_;
    [
        linear_to_srgb_u8(4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_94 * s),
        linear_to_srgb_u8(-1.268_438 * l + 2.609_757_4 * m - 0.341_319_38 * s),
        linear_to_srgb_u8(-0.004_196_086_3 * l - 0.703_418_6 * m + 1.707_614_7 * s),
    ]
}

/// Single-pass linear-light LUT box downscaler with premultiplied alpha compositing onto `bg_rgb`.
fn box_resize_composited(
    src: &DynamicImage,
    dst_w: usize,
    dst_h: usize,
    bg_rgb: [u8; 3],
) -> Vec<[f32; 3]> {
    let rgba = src.to_rgba8();
    let (sw, sh) = rgba.dimensions();
    let sw_u = sw as usize;
    let raw = rgba.as_raw();
    let lut = srgb_to_linear_lut();
    let bg_lin = [
        lut[bg_rgb[0] as usize],
        lut[bg_rgb[1] as usize],
        lut[bg_rgb[2] as usize],
    ];
    let sx = sw as f32 / dst_w as f32;
    let sy = sh as f32 / dst_h as f32;
    let mut out = vec![bg_lin; dst_w * dst_h];

    for dy in 0..dst_h {
        let y0 = dy as f32 * sy;
        let y1 = ((dy + 1) as f32 * sy).min(sh as f32);
        let iy0 = y0.floor() as usize;
        let iy1 = (y1.ceil() as usize).min(sh as usize);
        for dx in 0..dst_w {
            let x0 = dx as f32 * sx;
            let x1 = ((dx + 1) as f32 * sx).min(sw as f32);
            let ix0 = x0.floor() as usize;
            let ix1 = (x1.ceil() as usize).min(sw as usize);

            let (mut ar, mut ag, mut ab, mut ws) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for iy in iy0..iy1 {
                let wy = ((iy + 1) as f32).min(y1) - (iy as f32).max(y0);
                if wy <= 0.0 {
                    continue;
                }
                let row = iy * sw_u * 4;
                for ix in ix0..ix1 {
                    let wx = ((ix + 1) as f32).min(x1) - (ix as f32).max(x0);
                    if wx <= 0.0 {
                        continue;
                    }
                    let w = wx * wy;
                    let off = row + ix * 4;
                    let a = raw[off + 3] as f32 / 255.0;
                    let inv_a = 1.0 - a;
                    ar += (lut[raw[off] as usize] * a + bg_lin[0] * inv_a) * w;
                    ag += (lut[raw[off + 1] as usize] * a + bg_lin[1] * inv_a) * w;
                    ab += (lut[raw[off + 2] as usize] * a + bg_lin[2] * inv_a) * w;
                    ws += w;
                }
            }
            if ws > 0.0 {
                let inv = 1.0 / ws;
                out[dy * dst_w + dx] = [ar * inv, ag * inv, ab * inv];
            }
        }
    }
    out
}

#[inline]
fn dist2_f(a: [f32; 3], b: [f32; 3]) -> f32 {
    let d0 = a[0] - b[0];
    let d1 = a[1] - b[1];
    let d2 = a[2] - b[2];
    d0 * d0 + d1 * d1 + d2 * d2
}

/// Exact 2-color SSE bipartition for small cells (`n <= 6`: Quadrant, Sextant).
fn exact_bipartition(samples: &[[f32; 3]]) -> (u32, [f32; 3], [f32; 3]) {
    let n = samples.len();
    let mut tot = [0.0f32; 3];
    for s in samples {
        tot[0] += s[0];
        tot[1] += s[1];
        tot[2] += s[2];
    }
    let inv_n = 1.0 / n as f32;
    let mean_all = [tot[0] * inv_n, tot[1] * inv_n, tot[2] * inv_n];
    let mut best_score = (tot[0] * tot[0] + tot[1] * tot[1] + tot[2] * tot[2]) * inv_n;
    let mut best_mask = 0u32;
    let mut best_fg = mean_all;
    let mut best_bg = mean_all;

    let limit = 1u32 << (n - 1);
    for m in 1..limit {
        let mask = m << 1;
        let mut sa = [0.0f32; 3];
        let mut ca = 0u32;
        for (i, s) in samples.iter().enumerate().skip(1) {
            if (mask >> i) & 1 == 1 {
                sa[0] += s[0];
                sa[1] += s[1];
                sa[2] += s[2];
                ca += 1;
            }
        }
        let cb = (n as u32) - ca;
        let sb = [tot[0] - sa[0], tot[1] - sa[1], tot[2] - sa[2]];
        let inv_a = 1.0 / ca as f32;
        let inv_b = 1.0 / cb as f32;
        let score = (sa[0] * sa[0] + sa[1] * sa[1] + sa[2] * sa[2]) * inv_a
            + (sb[0] * sb[0] + sb[1] * sb[1] + sb[2] * sb[2]) * inv_b;
        if score > best_score + 1e-9 {
            best_score = score;
            best_mask = mask;
            best_fg = [sa[0] * inv_a, sa[1] * inv_a, sa[2] * inv_a];
            best_bg = [sb[0] * inv_b, sb[1] * inv_b, sb[2] * inv_b];
        }
    }
    (best_mask, best_fg, best_bg)
}

/// Fast 2-step OKLab 2-means for 2×4 Octant cells (verified SSIM parity with exact 127-mask SSE).
fn fast_two_means(samples: &[[f32; 3]]) -> (u32, [f32; 3], [f32; 3]) {
    let n = samples.len();
    let mut lo = 0usize;
    let mut hi = 0usize;
    for (i, s) in samples.iter().enumerate().skip(1) {
        if s[0] < samples[lo][0] {
            lo = i;
        }
        if s[0] > samples[hi][0] {
            hi = i;
        }
    }
    let mut seed_lo = samples[lo];
    let mut seed_hi = samples[hi];
    let mut mask = 0u32;
    for _ in 0..2 {
        mask = 0;
        let mut sa = [0.0f32; 3];
        let mut sb = [0.0f32; 3];
        let mut ca = 0u32;
        let mut cb = 0u32;
        for (i, &s) in samples.iter().enumerate() {
            if dist2_f(s, seed_hi) <= dist2_f(s, seed_lo) {
                mask |= 1 << i;
                sa[0] += s[0];
                sa[1] += s[1];
                sa[2] += s[2];
                ca += 1;
            } else {
                sb[0] += s[0];
                sb[1] += s[1];
                sb[2] += s[2];
                cb += 1;
            }
        }
        if ca == 0 || cb == 0 {
            let avg = [
                (sa[0] + sb[0]) / n as f32,
                (sa[1] + sb[1]) / n as f32,
                (sa[2] + sb[2]) / n as f32,
            ];
            return (0, avg, avg);
        }
        seed_hi = [sa[0] / ca as f32, sa[1] / ca as f32, sa[2] / ca as f32];
        seed_lo = [sb[0] / cb as f32, sb[1] / cb as f32, sb[2] / cb as f32];
    }
    (mask, seed_hi, seed_lo)
}

fn nearest_xterm256_index(rgb: [u8; 3]) -> u8 {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let mut best_d = i32::MAX;
    let mut best = 16u8;
    // Indices 16..=255 avoid terminal theme remapping of ANSI 0..=15.
    for idx in 16..=255u8 {
        let p = if idx < 232 {
            let i = idx - 16;
            [
                LEVELS[(i / 36) as usize],
                LEVELS[((i / 6) % 6) as usize],
                LEVELS[(i % 6) as usize],
            ]
        } else {
            let g = 8 + (idx - 232) * 10;
            [g, g, g]
        };
        let dr = rgb[0] as i32 - p[0] as i32;
        let dg = rgb[1] as i32 - p[1] as i32;
        let db = rgb[2] as i32 - p[2] as i32;
        let d = dr * dr * 3 + dg * dg * 4 + db * db * 2;
        if d < best_d {
            best_d = d;
            best = idx;
        }
    }
    best
}

#[inline]
fn to_ratatui_color(rgb: [u8; 3], truecolor: bool) -> Color {
    if truecolor {
        Color::Rgb(rgb[0], rgb[1], rgb[2])
    } else {
        Color::Indexed(nearest_xterm256_index(rgb))
    }
}

#[allow(dead_code)]
pub fn render_bytes_to_lines(
    bytes: &[u8],
    max_cols: usize,
    tier: ImageSymbolTier,
    bg_rgb: [u8; 3],
    truecolor: bool,
    open_path: Option<PathBuf>,
) -> Option<RenderedChatImage> {
    render_bytes_to_lines_bounded(
        bytes,
        max_cols.clamp(MIN_IMAGE_COLS, MAX_IMAGE_COLS),
        MAX_IMAGE_ROWS,
        tier,
        bg_rgb,
        truecolor,
        open_path,
    )
}

pub fn render_bytes_to_lines_bounded(
    bytes: &[u8],
    max_cols: usize,
    max_rows: usize,
    tier: ImageSymbolTier,
    bg_rgb: [u8; 3],
    truecolor: bool,
    open_path: Option<PathBuf>,
) -> Option<RenderedChatImage> {
    if tier == ImageSymbolTier::Off {
        return None;
    }
    let img = image::load_from_memory(bytes).ok()?;
    let (src_w, src_h) = img.dimensions();
    if src_w == 0 || src_h == 0 {
        return None;
    }

    // Fit within [4, max_cols] x [2, max_rows] preserving 1:2 terminal cell aspect.
    let col_cap = max_cols.max(4);
    let row_cap = max_rows.max(2);
    let mut cols = col_cap;
    let mut rows = ((src_h as f64 * cols as f64) / src_w as f64 / 2.0)
        .round()
        .max(1.0) as usize;
    if rows > row_cap {
        rows = row_cap;
        cols = ((src_w as f64 * rows as f64 * 2.0) / src_h as f64)
            .round()
            .max(1.0) as usize;
        cols = cols.min(col_cap);
    }

    let (sx, sy) = tier.grid();
    let sample_w = cols * sx;
    let sample_h = rows * sy;
    let grid_lin = box_resize_composited(&img, sample_w, sample_h, bg_rgb);

    let mut lines = Vec::with_capacity(rows);
    let mut samples_lab = [[0.0f32; 3]; 8];
    let mut row_buf = String::with_capacity(cols * 4);

    for cy in 0..rows {
        let mut spans: Vec<Span<'static>> = Vec::with_capacity(cols / 2);
        let mut cur_style: Option<(Color, Color)> = None;
        row_buf.clear();

        for cx in 0..cols {
            let (ch, fg, bg) = if tier == ImageSymbolTier::HalfBlock {
                let top_lin = grid_lin[(cy * 2) * sample_w + cx];
                let bot_lin = grid_lin[(cy * 2 + 1) * sample_w + cx];
                let top = to_ratatui_color(
                    [
                        linear_to_srgb_u8(top_lin[0]),
                        linear_to_srgb_u8(top_lin[1]),
                        linear_to_srgb_u8(top_lin[2]),
                    ],
                    truecolor,
                );
                let bot = to_ratatui_color(
                    [
                        linear_to_srgb_u8(bot_lin[0]),
                        linear_to_srgb_u8(bot_lin[1]),
                        linear_to_srgb_u8(bot_lin[2]),
                    ],
                    truecolor,
                );
                if top == bot {
                    (' ', top, top)
                } else {
                    ('▀', top, bot)
                }
            } else {
                let n = sx * sy;
                let mut k = 0;
                for j in 0..sy {
                    for i in 0..sx {
                        let p = grid_lin[(cy * sy + j) * sample_w + (cx * sx + i)];
                        samples_lab[k] = linear_rgb_to_oklab(p[0], p[1], p[2]);
                        k += 1;
                    }
                }
                let (mask, fg_lab, bg_lab) = if tier == ImageSymbolTier::Octant {
                    fast_two_means(&samples_lab[..n])
                } else {
                    exact_bipartition(&samples_lab[..n])
                };
                let fg = to_ratatui_color(oklab_to_srgb_u8(fg_lab), truecolor);
                let bg = to_ratatui_color(oklab_to_srgb_u8(bg_lab), truecolor);
                let ch = if mask == 0 || fg == bg {
                    ' '
                } else {
                    match tier {
                        ImageSymbolTier::Quadrant => QUADRANTS[mask as usize & 0x0F],
                        ImageSymbolTier::Sextant => SEXTANTS[mask as usize & 0x3F],
                        ImageSymbolTier::Octant => OCTANTS[mask as usize & 0xFF],
                        ImageSymbolTier::Off | ImageSymbolTier::HalfBlock => unreachable!(),
                    }
                };
                (ch, if ch == ' ' { bg } else { fg }, bg)
            };

            let st = (fg, bg);
            if cur_style == Some(st) {
                row_buf.push(ch);
            } else {
                if let Some((pfg, pbg)) = cur_style {
                    spans.push(Span::styled(
                        std::mem::take(&mut row_buf),
                        Style::default().fg(pfg).bg(pbg),
                    ));
                }
                cur_style = Some(st);
                row_buf.push(ch);
            }
        }
        if let Some((pfg, pbg)) = cur_style {
            spans.push(Span::styled(
                std::mem::take(&mut row_buf),
                Style::default().fg(pfg).bg(pbg),
            ));
        }
        lines.push(Line::from(spans));
    }

    Some(RenderedChatImage {
        lines,
        cols,
        rows,
        src_w,
        src_h,
        open_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn make_png(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        let mut img = image::RgbaImage::new(w, h);
        for (x, y, px) in img.enumerate_pixels_mut() {
            px.0 = f(x, y);
        }
        let mut out = Vec::new();
        DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn unicode_tables_have_distinct_glyphs_and_legacy_shapes() {
        for (name, table) in [
            ("quadrants", &QUADRANTS[..]),
            ("sextants", &SEXTANTS[..]),
            ("octants", &OCTANTS[..]),
        ] {
            let mut seen = table.to_vec();
            seen.sort_unstable();
            seen.dedup();
            assert_eq!(seen.len(), table.len(), "{name} contains duplicate glyph");
        }
        assert_eq!(OCTANTS[0], ' ');
        assert_eq!(OCTANTS[0xFF], '█');
        assert_eq!(OCTANTS[0b0000_1111], '▀');
        assert_eq!(OCTANTS[0b1111_0000], '▄');
        assert_eq!(OCTANTS[0b0101_0101], '▌');
        assert_eq!(OCTANTS[0b1010_1010], '▐');
        assert_eq!(SEXTANTS[0b010101], '▌');
        assert_eq!(SEXTANTS[0b101010], '▐');
    }

    #[test]
    fn tier_detection_respects_override_and_terminal_capabilities() {
        assert_eq!(
            ImageSymbolTier::for_env(None, Some("ghostty"), None, None, false, false),
            ImageSymbolTier::Octant
        );
        assert_eq!(
            ImageSymbolTier::for_env(None, None, Some("xterm-kitty"), None, true, false),
            ImageSymbolTier::Octant
        );
        assert_eq!(
            ImageSymbolTier::for_env(None, Some("WezTerm"), None, None, false, false),
            ImageSymbolTier::Sextant
        );
        assert_eq!(
            ImageSymbolTier::for_env(None, Some("Alacritty"), None, None, false, false),
            ImageSymbolTier::Sextant
        );
        assert_eq!(
            ImageSymbolTier::for_env(None, Some("iTerm.app"), None, None, false, false),
            ImageSymbolTier::Quadrant
        );
        assert_eq!(
            ImageSymbolTier::for_env(None, Some("Apple_Terminal"), None, None, false, false),
            ImageSymbolTier::Quadrant
        );
        assert_eq!(
            ImageSymbolTier::for_env(None, None, Some("linux"), None, false, false),
            ImageSymbolTier::HalfBlock
        );
        assert_eq!(
            ImageSymbolTier::for_env(Some("off"), Some("ghostty"), None, None, true, true),
            ImageSymbolTier::Off
        );
        assert_eq!(
            ImageSymbolTier::for_env(
                Some("octant"),
                Some("Apple_Terminal"),
                None,
                None,
                false,
                false
            ),
            ImageSymbolTier::Octant
        );
    }

    #[test]
    fn markdown_image_parser_handles_spaces_titles_inline_and_code() {
        let s1 = parse_markdown_image_segments("![Architecture](<docs/my diagram.png>)");
        assert_eq!(
            s1,
            vec![LineSegment::Image(MarkdownImageRef {
                raw_ref: "docs/my diagram.png".into(),
                alt: "Architecture".into(),
                is_remote: false,
            })]
        );

        let s2 = parse_markdown_image_segments(
            "See ![Logo](file:///tmp/a.png \"title\") and `![ignored](nope.png)`.",
        );
        assert_eq!(s2.len(), 3);
        assert!(matches!(&s2[0], LineSegment::Text(t) if t == "See "));
        assert!(matches!(
            &s2[1],
            LineSegment::Image(r) if r.raw_ref == "file:///tmp/a.png" && r.alt == "Logo" && !r.is_remote
        ));
        assert!(matches!(&s2[2], LineSegment::Text(t) if t.contains("`![ignored](nope.png)`")));

        let s3 = parse_markdown_image_segments("![Remote](https://example.com/pic.png)");
        assert!(matches!(&s3[0], LineSegment::Image(r) if r.is_remote));
    }

    #[test]
    fn renders_all_tiers_truecolor_ansi256_and_alpha_compositing() {
        let png = make_png(32, 32, |x, y| {
            if y < 16 {
                if x < 16 {
                    [255, 80, 40, 255]
                } else {
                    [40, 200, 120, 255]
                }
            } else {
                [0, 0, 0, 0]
            }
        });
        for tier in [
            ImageSymbolTier::HalfBlock,
            ImageSymbolTier::Quadrant,
            ImageSymbolTier::Sextant,
            ImageSymbolTier::Octant,
        ] {
            let dark = render_bytes_to_lines(&png, 20, tier, [25, 27, 31], true, None).unwrap();
            let light = render_bytes_to_lines(&png, 20, tier, [248, 249, 250], true, None).unwrap();
            let c256 = render_bytes_to_lines(&png, 20, tier, [25, 27, 31], false, None).unwrap();
            assert_eq!(dark.rows, 10);
            assert_eq!(dark.cols, 20);
            assert_eq!(dark.lines.len(), 10);
            // Bottom row is fully transparent -> composited onto theme bg and RLE-merged to 1 span.
            assert_eq!(dark.lines[9].spans.len(), 1);
            assert_eq!(
                dark.lines[9].spans[0].style.bg,
                Some(Color::Rgb(25, 27, 31))
            );
            assert_eq!(
                light.lines[9].spans[0].style.bg,
                Some(Color::Rgb(248, 249, 250))
            );
            assert!(matches!(
                c256.lines[0].spans[0].style.bg,
                Some(Color::Indexed(_))
            ));
        }
    }
}
