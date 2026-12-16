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
    pub muted: Color,
    pub primary: Color,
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
        Self {
            is_dark: true,
            background: Color::Rgb(23, 26, 27),    // #171A1B
            surface: Color::Rgb(32, 36, 38),       // #202426
            panel: Color::Rgb(41, 46, 48),         // #292E30
            footer_bg: Color::Rgb(23, 26, 27),     // #171A1B
            foreground: Color::Rgb(215, 220, 219), // #D7DCDB
            muted: Color::Rgb(152, 164, 160),      // #98A4A0
            primary: Color::Rgb(150, 213, 179),    // #96D5B3
            primary_muted: Color::Rgb(45, 58, 52), // #2D3A34
            match_fg: Color::Rgb(255, 199, 119),   // #FFC777
            success: Color::Rgb(63, 154, 106),     // #3F9A6A
            warning: Color::Rgb(212, 160, 23),     // #D4A017
            error: Color::Rgb(229, 83, 75),        // #E5534B
            stripe_bg: Color::Rgb(38, 43, 45),     // #262B2D
            // Exact Corral 4-level monotonic split ladder (block_cursor == split_cursor)
            block_cursor: Color::Rgb(53, 62, 57), // #353E39
            split_bg: Color::Rgb(43, 48, 46),     // #2B302E
            split_cursor: Color::Rgb(53, 62, 57), // #353E39
            split_active: Color::Rgb(62, 73, 67), // #3E4943
            split_active_cursor: Color::Rgb(72, 84, 76), // #48544C
            pane_active: Color::Rgb(52, 59, 56),  // #343B38
            hud_bg: Color::Rgb(32, 36, 38),       // #202426
            hud_active_bg: Color::Rgb(41, 46, 48), // #292E30
            hud_stripe: Color::Rgb(48, 54, 56),   // #303638
            selection_bg: Color::Rgb(62, 84, 74), // #3E544A
            // Mac-aligned Pine Slate / Cool Charcoal chat tokens (zero muddy olive cast)
            chat_user_bg: Color::Rgb(28, 56, 46),    // #1C382E
            chat_user_fg: Color::Rgb(235, 243, 239), // #EBF3EF
            chat_code_bg: Color::Rgb(30, 34, 37),    // #1E2225
            chat_capsule_bg: Color::Rgb(35, 40, 43), // #23282B
            chat_capsule_active_bg: Color::Rgb(48, 56, 60), // #30383C
            time_tiers: [
                Color::Rgb(180, 190, 188), // fresh (80% fg)
                Color::Rgb(142, 150, 148), // recent (58% fg)
                Color::Rgb(112, 118, 117), // today (42% fg)
                Color::Rgb(86, 91, 90),    // old (30% fg)
            ],
        }
    }

    pub fn light() -> Self {
        Self {
            is_dark: false,
            background: Color::Rgb(247, 248, 248),    // #F7F8F8
            surface: Color::Rgb(239, 241, 241),       // #EFF1F1
            panel: Color::Rgb(229, 232, 232),         // #E5E8E8
            footer_bg: Color::Rgb(239, 241, 241),     // #EFF1F1
            foreground: Color::Rgb(37, 42, 43),       // #252A2B
            muted: Color::Rgb(100, 115, 107),         // #64736B
            primary: Color::Rgb(46, 125, 91),         // #2E7D5B
            primary_muted: Color::Rgb(216, 229, 222), // #D8E5DE
            match_fg: Color::Rgb(196, 81, 0),         // #C45100
            success: Color::Rgb(26, 127, 75),         // #1A7F4B
            warning: Color::Rgb(184, 134, 11),        // #B8860B
            error: Color::Rgb(207, 34, 46),           // #CF222E
            stripe_bg: Color::Rgb(232, 235, 235),     // #E8EBEB
            // Exact Corral 4-level monotonic split ladder (block_cursor == split_cursor)
            block_cursor: Color::Rgb(222, 229, 224), // #DEE5E0
            split_bg: Color::Rgb(237, 240, 238),     // #EDF0EE
            split_cursor: Color::Rgb(222, 229, 224), // #DEE5E0
            split_active: Color::Rgb(208, 219, 211), // #D0DBD3
            split_active_cursor: Color::Rgb(195, 208, 199), // #C3D0C7
            pane_active: Color::Rgb(231, 236, 232),  // #E7ECE8
            hud_bg: Color::Rgb(239, 241, 241),       // #EFF1F1
            hud_active_bg: Color::Rgb(231, 236, 232), // #E7ECE8
            hud_stripe: Color::Rgb(224, 230, 226),   // #E0E6E2
            selection_bg: Color::Rgb(195, 218, 205), // #C3DACD
            chat_user_bg: Color::Rgb(215, 234, 222), // #D7EADE
            chat_user_fg: Color::Rgb(27, 38, 33),    // #1B2621
            chat_code_bg: Color::Rgb(238, 241, 240), // #EEF1F0
            chat_capsule_bg: Color::Rgb(233, 237, 236), // #E9EDEC
            chat_capsule_active_bg: Color::Rgb(218, 226, 223), // #DAE2DF
            time_tiers: [
                Color::Rgb(55, 62, 63),    // fresh (80% fg)
                Color::Rgb(105, 112, 113), // recent (58% fg)
                Color::Rgb(138, 145, 146), // today (42% fg)
                Color::Rgb(166, 172, 173), // old (30% fg)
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

pub fn loop_count_style(loops: usize, pal: &Palette) -> Style {
    let fg = if loops >= 15 {
        pal.warning
    } else if loops >= 6 {
        pal.primary
    } else {
        pal.muted
    };
    Style::default().fg(fg)
}
