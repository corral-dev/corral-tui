//! Static Braille dot art for the empty Chat transcript.
//!
//! Source: the six dark runtime PNGs under
//! `apple/Shared/Resources/SharedAssets.xcassets/Runtime*.imageset` (Kimi is
//! dormant and intentionally omitted). Each glyph is preconverted offline with
//! a 2x4 Braille dot mapping, transparent margins cropped, negative spaces and
//! optical aspect preserved, and stored as static Unicode text so the TUI has
//! no runtime image-decoding dependency.

use crate::core::theme::{runtime_color, Palette};
use crate::ui::{draw_str, CellStyle};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use unicode_width::UnicodeWidthStr;

// RuntimeAntigravity dark @3x -> 28x13 Braille cells (large)
const ANTIGRAVITY_LARGE: &[&str] = &[
    "          ⣀⣴⣾⣿⣿⣷⣦⣀",
    "         ⣴⣿⣿⣿⣿⣿⣿⣿⣿⣦",
    "        ⣼⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣧",
    "       ⢰⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⡆",
    "      ⢀⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⡀",
    "      ⣸⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣇",
    "     ⢠⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⡄",
    "     ⣼⣿⣿⣿⣿⠟⠉    ⠉⠻⣿⣿⣿⣿⣷",
    "    ⢰⣿⣿⣿⡿⠃        ⠈⢿⣿⣿⣿⣆",
    "   ⢠⣿⣿⣿⡿⠁          ⠈⢻⣿⣿⣿⡆",
    "  ⣠⣿⣿⣿⠟              ⠻⣿⣿⣿⣄",
    "⢀⣼⣿⣿⡿⠋                ⠈⢿⣿⣿⣷⡄",
    "⠻⠿⠛⠁                    ⠈⠛⠿⠟",
];

// RuntimeAntigravity dark @3x -> 16x8 Braille cells (compact)
const ANTIGRAVITY_COMPACT: &[&str] = &[
    "     ⢠⣶⣿⣿⣶⣄",
    "    ⢠⣿⣿⣿⣿⣿⣿⡆",
    "    ⣿⣿⣿⣿⣿⣿⣿⣿⡀",
    "   ⣸⣿⣿⣿⣿⣿⣿⣿⣿⣇",
    "  ⢠⣿⣿⠟⠁  ⠈⠻⣿⣿⡄",
    " ⢀⣾⣿⠏      ⠹⣿⣷⡀",
    "⣠⣾⠿⠁        ⠈⠻⣿⣄",
    "⠉⠁            ⠈⠉",
];

// RuntimeClaude dark @3x -> 28x14 Braille cells (large)
const CLAUDE_LARGE: &[&str] = &[
    "      ⢠⣾⣿⣦     ⣠⣶⡄",
    "      ⠘⣿⣿⣿⣇    ⣿⣿⡇   ⢀⣤⣄",
    "  ⢀⣄⣀  ⠈⢿⣿⣿⣆  ⢰⣿⣿⠁ ⢀⣴⣿⣿⣿⠂",
    "  ⢻⣿⣿⣷⣄⡀⠈⢻⣿⣿⣆ ⢸⣿⡟ ⣠⣿⣿⣿⡿⠃",
    "   ⠈⠻⢿⣿⣿⣦⣄⢻⣿⣿⣆⢸⣿⣇⣾⣿⣿⣿⠏",
    "      ⠉⠻⢿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⡿⠁ ⣀⣀⣀⣤⣤⣄",
    "⣤⣤⣤⣤⣤⣤⣄⣀⣀⣉⣻⣿⣿⣿⣿⣿⣿⣿⣿⣷⣿⣿⣿⣿⠿⠿⠟⠋",
    "⠈⠛⠛⠛⠛⠛⠛⠛⠛⠛⢛⣿⣿⣿⣿⣿⣿⣿⣿⣯⣭⣥⣤⣤⣄⣀⣀",
    "       ⣀⣴⣾⣿⢿⣿⣿⣿⣿⣿⣿⣿⣍⠙⠛⠻⠿⢿⣿⣿⡷",
    "   ⢀⣠⣶⣿⣿⠟⠋⣰⣿⡿⢹⣿⡿⣿⣿⣿⢿⣷⣄",
    "   ⢿⡿⠟⠋ ⢀⣾⣿⠏ ⣼⣿ ⠘⣿⣿⣦⠙⠿⣷⣄⡀",
    "       ⣰⣿⡿⠃ ⢀⣿⣿  ⠈⢿⣿⣷⡀⠈⠻⠿",
    "      ⢼⡿⠋   ⢸⣿⡿    ⠻⣿⠇",
    "            ⠻⣿⠇",
];

// RuntimeClaude dark @3x -> 16x8 Braille cells (compact)
const CLAUDE_COMPACT: &[&str] = &[
    "   ⠰⣿⣧  ⢰⣶",
    " ⣠⣄⡀⠹⣿⣧ ⢸⡟ ⣴⣿⡗",
    " ⠈⠻⢿⣦⣜⣿⣧⣿⣧⣾⣿⠋",
    "⣀⣀⣀⣀⣉⣻⣿⣿⣿⣿⣿⣥⣴⣶⡶⠶",
    "⠈⠉⠉⠉⢉⣩⣿⣿⣿⣿⣿⠿⢶⣶⣶⣤",
    " ⢀⣤⣾⠟⢫⣾⢻⡿⢿⣿⢷⣄ ⠈⠁",
    "  ⠉ ⣴⡟⠁⣸⡇⠈⢻⣷⡉⠳⠄",
    "   ⠈⠉  ⣿⠇  ⠙⠁",
];

// RuntimeCodex dark @3x -> 28x14 Braille cells (large)
const CODEX_LARGE: &[&str] = &[
    "       ⢀⣤⣶⣶⣿⣿⣶⣦⣄⡀",
    "      ⣴⣿⠟⠋⠉ ⠈⢉⣻⣿⣿⣿⣿⣿⣿⣷⣦⡀",
    "     ⣼⣿⠃  ⣀⣤⣾⣿⠿⠋⠁    ⠉⠻⣿⣦",
    "  ⣠⣾⣿⣿⣿  ⣾⣿⠟⠉  ⣠⣴⣾⣿⣶⣄⡀ ⠹⣿⣇",
    "⢀⣾⣿⠋⠁⣿⣿  ⣿⣿⢀⣠⣶⣿⣿⡛⠉⠉⠛⠿⣿⣷⣤⣿⣿",
    "⣾⣿⠃  ⣿⣿  ⣿⣿⣿⠟⠋⠙⠻⣿⣷⣦⣀  ⠙⠻⣿⣷⡄",
    "⣿⣿   ⣿⣿⡀ ⣿⣿      ⣿⣿⢿⣿⣶⣄ ⠈⢻⣿⡆",
    "⠸⣿⣧⡀ ⠙⠿⣿⣷⣿⣿      ⣿⣿ ⠈⣿⣿   ⣿⣿",
    " ⠙⣿⣿⣦⣄  ⠙⠻⢿⣿⣦⣄⣠⣴⣿⣿⣿  ⣿⣿  ⢠⣿⡿",
    "  ⣿⣿⠛⢿⣿⣶⣤⡀⣀⣬⣿⣿⠿⠋⠁⣿⣿  ⣿⣿⢀⣠⣿⡿⠁",
    "  ⢻⣿⡆ ⠈⠙⠻⣿⡿⠟⠋  ⣀⣴⣿⡿  ⣿⣿⣿⡿⠋",
    "   ⠻⣿⣦⣀    ⢀⣠⣶⣿⡿⠛⠉  ⢠⣿⡟",
    "    ⠈⠻⢿⣿⣿⣿⣿⣿⣿⣯⣁⡀ ⣀⣠⣴⣿⠟",
    "           ⠈⠙⠻⠿⣿⣿⠿⠿⠋⠁",
];

// RuntimeCodex dark @3x -> 16x8 Braille cells (compact)
const CODEX_COMPACT: &[&str] = &[
    "   ⢀⣴⠾⠿⠿⣶⣤⣤⣤⣀",
    " ⢀⣀⣿⠃⣠⣴⠾⠛⢉⣀⠈⠙⢷⡄",
    "⣰⡿⠛⣿ ⣿⣇⣤⣾⣟⠛⠻⣶⣼⡷",
    "⣿⡁ ⣿ ⣿⡏⠁⠈⢹⣷⣦⣄⠉⢻⣆",
    "⠹⣧⣀⠙⠻⢿⣇⡀⢀⣸⣿ ⣿⡇⢈⣿",
    " ⣿⡟⠿⣦⣤⣽⡿⠛⢹⣿ ⣿⣧⣾⠏",
    " ⠘⢷⣄⣀⠉⣁⣤⡶⠟⠋⢠⣿⠉",
    "   ⠉⠛⠛⠛⠿⣶⣶⡶⠟⠁",
];

// RuntimeCursor dark @3x -> 25x14 Braille cells (large)
const CURSOR_LARGE: &[&str] = &[
    "         ⣀⣤⣾⣿⣶⣤⣀",
    "     ⢀⣠⣴⣿⣿⣿⣿⣿⣿⣿⣿⣷⣦⣄",
    "  ⣀⣤⣾⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣶⣤⡀",
    "⣴⣾⠿⠿⠿⠿⠿⠿⠿⠿⠿⠿⠿⠿⠿⠿⠿⠿⠿⠿⠿⠿⠿⢷⡆",
    "⣿⣿⣷⣦⣄                 ⢠⣿⣷",
    "⣿⣿⣿⣿⣿⣿⣶⣤⡀            ⣠⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣷⣦⣄        ⣰⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⡇      ⣼⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⡇    ⢀⣼⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⡇   ⢀⣾⣿⣿⣿⣿⣿⣿⡿",
    "⠻⢿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⡇  ⢠⣾⣿⣿⣿⣿⣿⣿⡿⠇",
    "  ⠉⠛⠿⣿⣿⣿⣿⣿⣿⣿⡇ ⣠⣿⣿⣿⣿⣿⠿⠛⠁",
    "     ⠈⠙⠻⣿⣿⣿⣿⡇⣰⣿⣿⡿⠟⠋",
    "         ⠉⠛⢿⣷⠿⠛⠁",
];

// RuntimeCursor dark @3x -> 15x8 Braille cells (compact)
const CURSOR_COMPACT: &[&str] = &[
    "    ⣀⣴⣾⣿⣶⣄⡀",
    "⢀⣠⣶⣿⣿⣿⣿⣿⣿⣿⣿⣷⣦⣀",
    "⣿⣯⣍⡉⠉⠉⠉⠉⠉⠉⠉⠉⠉⣽⡇",
    "⣿⣿⣿⣿⣷⣤⣀    ⢀⣾⣿⡇",
    "⣿⣿⣿⣿⣿⣿⣿⡇  ⢀⣾⣿⣿⡇",
    "⣿⣿⣿⣿⣿⣿⣿⡇ ⢠⣿⣿⣿⣿⡇",
    "⠈⠙⠿⣿⣿⣿⣿⡇⣰⣿⣿⡿⠟⠉",
    "    ⠉⠻⢿⣷⠿⠋⠁",
];

// RuntimeOpenCode dark @3x -> 23x14 Braille cells (large)
const OPENCODE_LARGE: &[&str] = &[
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⠂",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿          ⢸⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿          ⢸⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣤⣤⣤⣤⣤⣤⣤⣤⣤⣤⣼⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⠄",
];

// RuntimeOpenCode dark @3x -> 13x8 Braille cells (compact)
const OPENCODE_COMPACT: &[&str] = &[
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⡿⠿⠿⠿⠿⠿⢿⣿⣿⣿",
    "⣿⣿⣿⡇     ⢸⣿⣿⣿",
    "⣿⣿⣿⣷⣶⣶⣶⣶⣶⣾⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
];

// RuntimePi dark @3x -> 28x14 Braille cells (large)
const PI_LARGE: &[&str] = &[
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⠟⠛⠛⠛⠛⠛⠛⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿       ⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿       ⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿       ⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿       ⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿       ⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿       ⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⠛⠛⠛⠛⠛⠛⠛       ⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿              ⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿              ⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿              ⣿⣿⣿⣿⣿⣿⣿",
];

// RuntimePi dark @3x -> 16x8 Braille cells (compact)
const PI_COMPACT: &[&str] = &[
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿",
    "⣿⣿⣿⣿    ⣿⣿⣿⣿",
    "⣿⣿⣿⣿    ⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿    ⣿⣿⣿⣿",
    "⣿⣿⣿⣿⣿⣿⣿⣿    ⣿⣿⣿⣿",
    "⣿⣿⣿⣿        ⣿⣿⣿⣿",
    "⣿⣿⣿⣿        ⣿⣿⣿⣿",
];

const TINY_ART: &[&str] = &["⠿"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmptyArt {
    pub lines: &'static [&'static str],
    pub width: usize,
    pub height: usize,
}

fn measure(lines: &'static [&'static str]) -> EmptyArt {
    EmptyArt {
        lines,
        width: lines.iter().map(|line| line.width()).max().unwrap_or(0),
        height: lines.len(),
    }
}

pub fn supports_runtime_art(runtime: &str) -> bool {
    matches!(
        runtime,
        "antigravity" | "claude" | "codex" | "cursor" | "opencode" | "pi"
    )
}

fn runtime_arts(runtime: &str) -> Option<(&'static [&'static str], &'static [&'static str])> {
    match runtime {
        "antigravity" => Some((ANTIGRAVITY_LARGE, ANTIGRAVITY_COMPACT)),
        "claude" => Some((CLAUDE_LARGE, CLAUDE_COMPACT)),
        "codex" => Some((CODEX_LARGE, CODEX_COMPACT)),
        "cursor" => Some((CURSOR_LARGE, CURSOR_COMPACT)),
        "opencode" => Some((OPENCODE_LARGE, OPENCODE_COMPACT)),
        "pi" => Some((PI_LARGE, PI_COMPACT)),
        _ => None,
    }
}

/// Chooses the largest art variant that fits the actual empty transcript
/// viewport, degrading to a single centered Braille cell on tiny viewports.
pub fn select_empty_art(runtime: &str, viewport_w: usize, viewport_h: usize) -> Option<EmptyArt> {
    let (large, compact) = runtime_arts(runtime)?;
    let large = measure(large);
    if viewport_w >= large.width && viewport_h >= large.height {
        return Some(large);
    }
    let compact = measure(compact);
    if viewport_w >= compact.width && viewport_h >= compact.height {
        return Some(compact);
    }
    if viewport_w >= 1 && viewport_h >= 1 {
        return Some(measure(TINY_ART));
    }
    None
}

/// Restrained runtime-tinted foreground blended toward the active theme
/// background so the empty-state art stays quiet in both themes.
pub fn empty_art_color(runtime: &str, pal: &Palette) -> Color {
    let fg = runtime_color(runtime, pal.is_dark);
    let bg = pal.background;
    let tint = if pal.is_dark { 55u32 } else { 75u32 };
    match (fg, bg) {
        (Color::Rgb(fr, fg_g, fb), Color::Rgb(br, bg_g, bb)) => Color::Rgb(
            ((fr as u32 * tint + br as u32 * (100 - tint)) / 100) as u8,
            ((fg_g as u32 * tint + bg_g as u32 * (100 - tint)) / 100) as u8,
            ((fb as u32 * tint + bb as u32 * (100 - tint)) / 100) as u8,
        ),
        _ => fg,
    }
}

/// Draws the runtime art centered horizontally and vertically inside `area`.
/// Returns `false` when the runtime has no art or the viewport is too small.
pub fn draw_empty_art(buf: &mut Buffer, area: Rect, runtime: &str, pal: &Palette) -> bool {
    let viewport_w = area.width as usize;
    let viewport_h = area.height as usize;
    let Some(art) = select_empty_art(runtime, viewport_w, viewport_h) else {
        return false;
    };
    let x = area.x + (viewport_w.saturating_sub(art.width) / 2) as u16;
    let y = area.y + (viewport_h.saturating_sub(art.height) / 2) as u16;
    let style = CellStyle::plain(empty_art_color(runtime, pal), pal.background);
    let max_x = area.x.saturating_add(area.width);
    for (row, line) in art.lines.iter().enumerate() {
        draw_str(buf, x, y.saturating_add(row as u16), max_x, line, style);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::theme::Palette;

    #[test]
    fn six_runtimes_have_large_and_compact_art_without_kimi() {
        for runtime in ["antigravity", "claude", "codex", "cursor", "opencode", "pi"] {
            assert!(supports_runtime_art(runtime));
            let large = select_empty_art(runtime, 120, 40).expect("large art");
            let compact = select_empty_art(runtime, 20, 10).expect("compact art");
            assert!(
                large.height >= 13 && large.height <= 14,
                "{runtime} large height"
            );
            assert!(
                large.width >= 23 && large.width <= 28,
                "{runtime} large width"
            );
            assert!(
                compact.height >= 7 && compact.height <= 8,
                "{runtime} compact height"
            );
            assert!(
                compact.width >= 13 && compact.width <= 16,
                "{runtime} compact width"
            );
            assert!(large.lines.iter().any(|l| l.contains('⣿')));
        }
        assert!(!supports_runtime_art("kimi"));
        assert!(select_empty_art("kimi", 120, 40).is_none());
    }

    #[test]
    fn tiny_viewport_degrades_to_single_braille_cell() {
        let tiny = select_empty_art("claude", 8, 3).expect("tiny fallback");
        assert_eq!(tiny.width, 1);
        assert_eq!(tiny.height, 1);
        assert!(select_empty_art("claude", 0, 0).is_none());
    }

    #[test]
    fn runtime_art_color_is_restrained_and_theme_aware() {
        let dark = Palette::dark();
        let light = Palette::light();
        let dark_claude = empty_art_color("claude", &dark);
        let light_claude = empty_art_color("claude", &light);
        assert_ne!(dark_claude, light_claude);
        assert_ne!(dark_claude, runtime_color("claude", true));
        assert_ne!(light_claude, runtime_color("claude", false));
        assert_ne!(empty_art_color("codex", &dark), dark_claude);
    }
}
