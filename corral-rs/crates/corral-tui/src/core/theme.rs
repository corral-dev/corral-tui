//! Modern surface-ladder palettes for Corral Dark & Corral Light.

use ratatui::style::{Color, Modifier, Style};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeMode {
    Dark,
    Light,
}

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub is_dark: bool,
    pub background: Color,
    pub surface: Color,
    pub panel: Color,
    pub footer_bg: Color,
    pub foreground: Color,
    pub soft: Color,
    pub muted: Color,
    pub dim: Color,
    pub rule: Color,
    pub line: Color,
    pub divider: Color,
    pub primary: Color,
    pub accent_dim: Color,
    pub primary_muted: Color,
    pub match_fg: Color,
    pub success: Color,
    pub warning: Color,
    pub error: Color,
    pub stripe_bg: Color,
    pub block_cursor: Color,
    pub split_bg: Color,
    pub split_cursor: Color,
    pub split_active: Color,
    pub split_active_cursor: Color,
    pub pane_active: Color,
    pub hud_bg: Color,
    pub hud_active_bg: Color,
    pub hud_stripe: Color,
    pub selection_bg: Color,
    pub chat_user_bg: Color,
    pub chat_user_fg: Color,
    /// Coco assistant bubble surface and hairline outline (kept distinct from
    /// the page canvas and from the right-aligned user bubble).
    pub chat_assistant_bg: Color,
    pub chat_assistant_border: Color,
    pub chat_code_bg: Color,
    pub chat_capsule_bg: Color,
    pub chat_capsule_active_bg: Color,
    pub time_tiers: [Color; 4],
}

impl Palette {
    pub fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Dark => Self::dark(),
            ThemeMode::Light => Self::light(),
        }
    }

    pub fn dark() -> Self {
        // Minimalist Slate & Soft Mint surface ladder (Design A):
        // chrome (#131518) < code (#14171B) < canvas (#191B1F) < surface (#1F2329) < panel (#262B33)
        Self {
            is_dark: true,
            background: Color::Rgb(25, 27, 31), // #191B1F unified canvas
            surface: Color::Rgb(31, 35, 41),    // #1F2329 elevated cards & modals
            panel: Color::Rgb(38, 43, 51),      // #262B33 secondary elevated chrome
            footer_bg: Color::Rgb(19, 21, 24),  // #131518 top bar, footer, sticky chrome
            foreground: Color::Rgb(228, 231, 235), // #E4E7EB crisp primary text
            soft: Color::Rgb(180, 188, 199),    // #B4BCC7 secondary readable text
            muted: Color::Rgb(133, 141, 153),   // #858D99 metadata & hints (>=5.1:1 on canvas)
            dim: Color::Rgb(90, 98, 110),       // #5A626E quiet structural punctuation
            rule: Color::Rgb(45, 50, 58),       // #2D323A hairlines & rounded modal borders
            line: Color::Rgb(61, 69, 80),       // #3D4550 tree connectors & code rails
            divider: Color::Rgb(38, 42, 49),    // #262A31 quiet pane/sidebar vertical divider
            primary: Color::Rgb(134, 217, 176), // #86D9B0 soft mint accent
            accent_dim: Color::Rgb(92, 158, 132), // #5C9E84 muted mint accent
            primary_muted: Color::Rgb(30, 49, 45), // #1E312D active filter/chip tint
            match_fg: Color::Rgb(242, 197, 124), // #F2C57C warm amber fuzzy highlight
            success: Color::Rgb(120, 202, 160), // #78CAA0 working status dot
            warning: Color::Rgb(232, 183, 101), // #E8B765 waiting status dot
            error: Color::Rgb(239, 133, 133),   // #EF8585 unread dot & stop danger
            stripe_bg: Color::Rgb(25, 27, 31),  // #191B1F uniform calm canvas (no zebra noise)
            // Exact Corral 4-level monotonic split ladder (block_cursor == split_cursor)
            block_cursor: Color::Rgb(36, 59, 54), // #243B36 calm mint selection
            split_bg: Color::Rgb(32, 41, 40),     // #202928 subtle split group member
            split_cursor: Color::Rgb(36, 59, 54), // #243B36
            split_active: Color::Rgb(42, 70, 64), // #2A4640 active split pane
            split_active_cursor: Color::Rgb(49, 82, 75), // #31524B active + cursor (>=6.7:1 fg)
            pane_active: Color::Rgb(31, 35, 41),  // #1F2329 elevated active pane bar
            hud_bg: Color::Rgb(31, 35, 41),       // #1F2329
            hud_active_bg: Color::Rgb(38, 43, 51), // #262B33
            hud_stripe: Color::Rgb(35, 40, 48),   // #232830
            selection_bg: Color::Rgb(36, 59, 54), // #243B36 reserved strictly for selection/focus
            // Neutral elevated slate user card & recessed dark code surface
            chat_user_bg: Color::Rgb(34, 41, 49),      // #222931
            chat_user_fg: Color::Rgb(236, 240, 245),   // #ECF0F5
            chat_assistant_bg: Color::Rgb(32, 37, 44), // #20252C elevated bubble on #191B1F canvas (distinct from inline-code `surface`)
            chat_assistant_border: Color::Rgb(61, 69, 80), // #3D4550 hairline outline
            chat_code_bg: Color::Rgb(20, 23, 27),      // #14171B
            chat_capsule_bg: Color::Rgb(20, 23, 27),   // #14171B
            chat_capsule_active_bg: Color::Rgb(36, 59, 54), // #243B36
            time_tiers: [
                Color::Rgb(180, 188, 199), // fresh (#B4BCC7)
                Color::Rgb(154, 163, 175), // recent (#9AA3AF)
                Color::Rgb(122, 130, 142), // today (#7A828E)
                Color::Rgb(90, 98, 110),   // old (#5A626E)
            ],
        }
    }

    pub fn light() -> Self {
        // Harmonized Alabaster Slate & Forest Mint light palette
        Self {
            is_dark: false,
            background: Color::Rgb(248, 249, 250), // #F8F9FA unified canvas
            surface: Color::Rgb(239, 242, 245),    // #EFF2F5 elevated cards & modals
            panel: Color::Rgb(230, 234, 239),      // #E6EAEF secondary elevated chrome
            footer_bg: Color::Rgb(236, 239, 242),  // #ECEFF2 top bar, footer, sticky chrome
            foreground: Color::Rgb(30, 35, 42),    // #1E232A crisp primary text
            soft: Color::Rgb(71, 80, 92),          // #47505C secondary readable text
            muted: Color::Rgb(91, 100, 112),       // #5B6470 metadata & hints (>=5.7:1 on canvas)
            dim: Color::Rgb(140, 149, 162),        // #8C95A2 quiet structural punctuation
            rule: Color::Rgb(212, 218, 226),       // #D4DAE2 hairlines & rounded modal borders
            line: Color::Rgb(191, 199, 209),       // #BFC7D1 tree connectors & code rails
            divider: Color::Rgb(220, 225, 231),    // #DCE1E7 quiet pane/sidebar vertical divider
            primary: Color::Rgb(34, 122, 88),      // #227A58 forest mint (>=4.9:1 on canvas)
            accent_dim: Color::Rgb(59, 138, 107),  // #3B8A6B muted forest mint
            primary_muted: Color::Rgb(216, 236, 227), // #D8ECE3 active filter/chip tint
            match_fg: Color::Rgb(184, 90, 0),      // #B85A00 warm amber fuzzy highlight
            success: Color::Rgb(30, 130, 76),      // #1E824C working status dot
            warning: Color::Rgb(184, 125, 11),     // #B87D0B waiting status dot
            error: Color::Rgb(201, 54, 54),        // #C93636 unread dot & stop danger
            stripe_bg: Color::Rgb(248, 249, 250),  // #F8F9FA uniform calm canvas
            // Exact Corral 4-level monotonic split ladder (block_cursor == split_cursor)
            block_cursor: Color::Rgb(207, 231, 220), // #CFE7DC calm mint selection
            split_bg: Color::Rgb(234, 241, 238),     // #EAF1EE subtle split group member
            split_cursor: Color::Rgb(207, 231, 220), // #CFE7DC
            split_active: Color::Rgb(190, 222, 206), // #BEDECE active split pane
            split_active_cursor: Color::Rgb(171, 211, 191), // #ABD3BF active + cursor (>=9.9:1 fg)
            pane_active: Color::Rgb(239, 242, 245),  // #EFF2F5 elevated active pane bar
            hud_bg: Color::Rgb(239, 242, 245),       // #EFF2F5
            hud_active_bg: Color::Rgb(230, 234, 239), // #E6EAEF
            hud_stripe: Color::Rgb(234, 238, 242),   // #EAEEF2
            selection_bg: Color::Rgb(207, 231, 220), // #CFE7DC
            chat_user_bg: Color::Rgb(229, 236, 241), // #E5ECF1 neutral elevated user card
            chat_user_fg: Color::Rgb(26, 33, 41),    // #1A2129
            chat_assistant_bg: Color::Rgb(255, 255, 255), // #FFFFFF crisp card on #F8F9FA canvas
            chat_assistant_border: Color::Rgb(212, 218, 226), // #D4DAE2 hairline outline
            chat_code_bg: Color::Rgb(240, 242, 245), // #F0F2F5
            chat_capsule_bg: Color::Rgb(240, 242, 245), // #F0F2F5
            chat_capsule_active_bg: Color::Rgb(207, 231, 220), // #CFE7DC
            time_tiers: [
                Color::Rgb(55, 63, 74),    // fresh
                Color::Rgb(91, 100, 112),  // recent
                Color::Rgb(124, 133, 146), // today
                Color::Rgb(156, 164, 176), // old
            ],
        }
    }
}

pub fn runtime_display_name(runtime: &str) -> &'static str {
    match runtime {
        "claude" => "Claude",
        "codex" => "Codex",
        "opencode" => "OpenCode",
        "cursor" => "Cursor",
        "pi" => "Pi",
        "antigravity" => "Antigravity",
        "shell" => "Terminal",
        _ => "Agent",
    }
}

pub fn runtime_color(runtime: &str, is_dark: bool) -> Color {
    match (runtime, is_dark) {
        ("claude", true) => Color::Rgb(217, 119, 87),
        ("claude", false) => Color::Rgb(190, 82, 48),
        ("codex", true) => Color::Rgb(116, 199, 236),
        ("codex", false) => Color::Rgb(28, 116, 168),
        ("opencode", true) => Color::Rgb(166, 227, 161),
        ("opencode", false) => Color::Rgb(34, 134, 58),
        ("cursor", true) => Color::Rgb(203, 166, 247),
        ("cursor", false) => Color::Rgb(122, 62, 186),
        ("pi", true) => Color::Rgb(249, 226, 175),
        ("pi", false) => Color::Rgb(166, 112, 10),
        ("antigravity", true) => Color::Rgb(137, 180, 250),
        ("antigravity", false) => Color::Rgb(40, 96, 204),
        (_, true) => Color::Rgb(180, 190, 254),
        (_, false) => Color::Rgb(88, 96, 110),
    }
}

pub fn runtime_label_style(runtime: &str, is_dark: bool) -> Style {
    Style::default()
        .fg(runtime_color(runtime, is_dark))
        .add_modifier(Modifier::BOLD)
}
