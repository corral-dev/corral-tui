use super::*;
use std::path::{Path, PathBuf};

mod keyboard;
mod modal_keys;
mod mouse;
mod scroll;

fn normalize_cwd_for_split(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_string()
}

fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        return corral_core::paths::home_dir().join(rest);
    } else if trimmed == "~" {
        return corral_core::paths::home_dir();
    }
    PathBuf::from(trimmed)
}

pub fn extract_token_at_col(line: &str, click_col: usize) -> Option<String> {
    let chars: Vec<(usize, usize, char)> = {
        let mut out = Vec::new();
        let mut col = 0usize;
        for ch in line.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            out.push((col, col + cw.max(1), ch));
            col += cw;
        }
        out
    };
    let idx = chars
        .iter()
        .position(|(s, e, _)| click_col >= *s && click_col < *e)?;
    let is_delim = |c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';' | '|'
            )
    };
    if is_delim(chars[idx].2) {
        return None;
    }
    let mut start = idx;
    while start > 0 && !is_delim(chars[start - 1].2) {
        start -= 1;
    }
    let mut end = idx + 1;
    while end < chars.len() && !is_delim(chars[end].2) {
        end += 1;
    }
    let mut token: String = chars[start..end].iter().map(|(_, _, c)| *c).collect();
    while token.ends_with(['.', ':']) {
        token.pop();
    }
    if let Some((base, _)) = token.split_once("#L") {
        token = base.to_string();
    }
    if let Some((base, suffix)) = token.rsplit_once(':') {
        if !base.is_empty() && suffix.chars().all(|c| c.is_ascii_digit() || c == ':') {
            token = base.to_string();
        }
    }
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

impl AppState {
    pub(crate) fn open_settings_modal(&mut self) {
        self.modals.clear();
        self.modals.push(Modal::Settings { cursor: 0 });
    }

    pub(crate) fn open_language_picker_modal(&mut self) {
        self.modals.push(Modal::LanguagePicker {
            cursor: self.lang_pref.index(),
        });
    }

    pub(crate) fn toggle_theme(&mut self, effects: &mut Vec<Effect>) {
        self.palette = if self.palette.is_dark {
            Palette::light()
        } else {
            Palette::dark()
        };
        let tmux_names: Vec<String> = self
            .panes
            .iter()
            .filter_map(|p| p.tmux_name.clone())
            .filter(|t| t != "__demo_live__")
            .collect();
        if !tmux_names.is_empty() {
            effects.push(Effect::InjectAllPaneThemes {
                is_dark: self.palette.is_dark,
                tmux_names,
            });
        }
        self.status_toast = Some(self.lang.theme_toast(self.palette.is_dark).into());
    }

    pub(crate) fn set_language_pref(
        &mut self,
        pref: crate::core::i18n::UiLangPref,
        effects: &mut Vec<Effect>,
    ) {
        self.lang_pref = pref;
        self.lang = pref.resolve();
        self.data.ui_lang_pref = pref;
        if !self.read_only {
            effects.push(Effect::SetUiLang(pref));
        }
        self.rebuild_rows(None);
        self.status_toast = Some(self.lang.settings_language_toast(pref));
    }
}

fn chat_scrollbar_hover_pane(hits: &HitRegions, x: u16, y: u16) -> Option<usize> {
    if hits.hud_rects.iter().any(|(r, _)| hit(*r, x, y)) {
        return None;
    }
    hits.chat_scrollbar_hits
        .iter()
        .find(|h| hit(h.hot_lane, x, y))
        .map(|h| h.pane_idx)
}

pub fn hit(rect: Rect, x: u16, y: u16) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}
