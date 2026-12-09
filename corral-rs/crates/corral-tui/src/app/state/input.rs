use super::*;
use std::path::{Path, PathBuf};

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
    pub(super) fn handle_key(&mut self, key: KeyEvent, effects: &mut Vec<Effect>) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        self.status_toast = None;

        // Always-available exit key
        if ctrl && matches!(key.code, KeyCode::Char('q') | KeyCode::Char('Q')) {
            effects.push(Effect::Quit);
            return;
        }

        // Top modal intercepts all keys first (modals do not inherit main-screen global bindings)
        if !self.modals.is_empty() {
            self.handle_modal_key(key, effects);
            return;
        }

        // Global shell keys (owner ruling 2026-12-08: EVERY active global shortcut must be
        // visibly listed in the bottom-left footer: ^n ^f ^p ^t ^s ^q; no hidden shortcuts).
        // Ctrl+N / Ctrl+F / Ctrl+P / Ctrl+T / Ctrl+S (or Ctrl+,) / Ctrl+Q work BOTH in
        // Sidebar AND inside a live hosted Agent pane.
        if ctrl && matches!(key.code, KeyCode::Char('n') | KeyCode::Char('N')) {
            self.open_new_session_modal();
            return;
        }
        if ctrl && matches!(key.code, KeyCode::Char('f') | KeyCode::Char('F')) {
            self.open_search_modal(effects);
            return;
        }
        if ctrl && matches!(key.code, KeyCode::Char('p') | KeyCode::Char('P')) {
            self.trigger_toggle_pin(effects);
            return;
        }
        if self.base_focus != BaseFocus::FilterInput
            && ctrl
            && matches!(key.code, KeyCode::Char('t') | KeyCode::Char('T'))
        {
            self.open_actions_modal();
            return;
        }
        if ctrl
            && matches!(
                key.code,
                KeyCode::Char('s') | KeyCode::Char('S') | KeyCode::Char(',')
            )
        {
            self.open_settings_modal();
            return;
        }

        let in_live_pane = matches!(
            self.base_focus,
            BaseFocus::Pane(idx) if self.panes.get(idx).and_then(|p| p.tmux_name.as_deref()).is_some_and(|t| t != "__demo_live__")
        );

        // Non-live-pane static preview scroll keys (owner ruling 2026-12-08: Ctrl+G, F2, F8,
        // F12, Alt+Left/Right, and Ctrl+\ are removed; theme & plugins live inside Settings).
        if !in_live_pane {
            // Static preview scroll keys (`priority=True` in Python MainScreen when sidebar/preview focused)
            if self.base_focus != BaseFocus::FilterInput {
                if let Some(pane) = self.panes.get_mut(self.active_pane_idx) {
                    if pane.tmux_name.is_none() {
                        match key.code {
                            KeyCode::PageUp => {
                                pane.detail_stick_bottom = false;
                                pane.detail_offset = pane.detail_offset.saturating_sub(15);
                                return;
                            }
                            KeyCode::PageDown => {
                                pane.detail_offset = pane.detail_offset.saturating_add(15);
                                if pane.detail_offset >= pane.preview_total_lines {
                                    pane.detail_stick_bottom = true;
                                }
                                return;
                            }
                            KeyCode::Home => {
                                pane.detail_stick_bottom = false;
                                pane.detail_offset = 0;
                                return;
                            }
                            KeyCode::End => {
                                pane.detail_stick_bottom = true;
                                pane.detail_offset = pane.preview_total_lines;
                                return;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        match self.base_focus {
            BaseFocus::Pane(idx) => {
                if ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C')) {
                    if let Some(selected) = self.extract_selected_text() {
                        effects.push(Effect::CopyClipboard(selected));
                        self.selection = None;
                        self.status_toast = Some("Copied selection (OSC 52)".into());
                        return;
                    }
                }
                if let Some(pane) = self.panes.get_mut(idx) {
                    if let Some(flag) = pane.prompt_cancel.take() {
                        flag.store(true, Ordering::Relaxed);
                        pane.hud_locating = None;
                    }
                    if let Some(ref tname) = pane.tmux_name {
                        if tname != "__demo_live__" {
                            let was_scrolled = pane.history_offset > 0;
                            pane.history_offset = 0;
                            if was_scrolled && matches!(key.code, KeyCode::Up | KeyCode::Down) {
                                let h = self
                                    .hits
                                    .pane_rects
                                    .get(idx)
                                    .map(|r| r.height)
                                    .unwrap_or(28);
                                effects.push(Effect::CaptureSnapshot {
                                    tmux_name: tname.clone(),
                                    history_offset: 0,
                                    height: h,
                                });
                                return;
                            }
                            effects.push(Effect::ForwardKey {
                                tmux_name: tname.clone(),
                                key,
                            });
                        }
                    } else {
                        match key.code {
                            KeyCode::Up | KeyCode::Char('k') => {
                                pane.detail_stick_bottom = false;
                                pane.detail_offset = pane.detail_offset.saturating_sub(2);
                            }
                            KeyCode::Down | KeyCode::Char('j') => {
                                pane.detail_offset = pane.detail_offset.saturating_add(2);
                                if pane.detail_offset >= pane.preview_total_lines {
                                    pane.detail_stick_bottom = true;
                                }
                            }
                            KeyCode::Enter => {
                                let sk = pane.session_key.clone();
                                let has_failure = pane.startup_failure.is_some();
                                let pending_rt = pane.pending_runtime.clone();
                                if let Some(s) = self.lookup_session(&sk).cloned() {
                                    if has_failure {
                                        if let Some(p) = self.panes.get_mut(idx) {
                                            p.startup_failure = None;
                                        }
                                        self.spawn_hosted_effect(s.runtime, s.cwd, false, effects);
                                    } else {
                                        self.resume_session_effect(s, effects);
                                    }
                                } else if has_failure {
                                    if let Some(rt) = pending_rt {
                                        if let Some(cwd) = self.current_or_fallback_cwd() {
                                            if let Some(p) = self.panes.get_mut(idx) {
                                                p.startup_failure = None;
                                            }
                                            self.spawn_hosted_effect(rt, cwd, false, effects);
                                        }
                                    }
                                }
                            }
                            KeyCode::Esc => self.base_focus = BaseFocus::Sidebar,
                            _ => {}
                        }
                    }
                }
            }
            BaseFocus::FilterInput => match key.code {
                KeyCode::Char('u') | KeyCode::Char('U') if ctrl => {
                    self.filter_query.clear();
                    self.extra_search_sessions.clear();
                    self.extra_search_order.clear();
                    self.list_scroll_lines = 0;
                    self.scroll_to_selected = true;
                    self.rebuild_rows(None);
                }
                KeyCode::Esc => {
                    if !self.filter_query.is_empty() {
                        self.filter_query.clear();
                        self.extra_search_sessions.clear();
                        self.extra_search_order.clear();
                        self.list_scroll_lines = 0;
                        self.scroll_to_selected = true;
                        self.rebuild_rows(None);
                    } else {
                        self.base_focus = BaseFocus::Sidebar;
                    }
                }
                KeyCode::Tab | KeyCode::Enter | KeyCode::Down => {
                    self.base_focus = BaseFocus::Sidebar;
                    self.follow_selection();
                }
                KeyCode::Backspace => {
                    self.filter_query.pop();
                    if self.filter_query.trim().is_empty() {
                        self.extra_search_sessions.clear();
                        self.extra_search_order.clear();
                    }
                    self.list_scroll_lines = 0;
                    self.scroll_to_selected = true;
                    self.rebuild_rows(None);
                    self.queue_sidebar_catalog_search(effects);
                }
                KeyCode::Char(c) if !ctrl => {
                    self.filter_query.push(c);
                    self.list_scroll_lines = 0;
                    self.scroll_to_selected = true;
                    self.rebuild_rows(None);
                    self.queue_sidebar_catalog_search(effects);
                }
                _ => {}
            },
            BaseFocus::Sidebar => match key.code {
                KeyCode::Up => self.move_selection(-1),
                KeyCode::Down => self.move_selection(1),
                KeyCode::Char('/') => self.base_focus = BaseFocus::FilterInput,
                KeyCode::Esc => {
                    if !self.multi_selected.is_empty() {
                        self.multi_selected.clear();
                    }
                }
                KeyCode::Char(' ') => match self.rows.get(self.selected_row).cloned() {
                    Some(SidebarRow::OlderStack { .. }) => {
                        self.older_expanded = !self.older_expanded;
                        self.rebuild_rows(None);
                    }
                    Some(SidebarRow::SmartSectionHeader {
                        section_id,
                        collapsed,
                        ..
                    }) => {
                        self.smart_section_collapsed.insert(section_id, !collapsed);
                        self.rebuild_rows(None);
                    }
                    Some(SidebarRow::SmartShowMore {
                        section_id,
                        expanded,
                        ..
                    }) => {
                        if expanded {
                            self.smart_expanded_full_groups.remove(&section_id);
                        } else {
                            self.smart_expanded_full_groups.insert(section_id);
                        }
                        self.rebuild_rows(None);
                    }
                    Some(SidebarRow::GroupCard { group_id, .. }) => {
                        let mut new_val = false;
                        if let Some(g) =
                            self.data.groups.iter_mut().find(|g| g.group_id == group_id)
                        {
                            g.collapsed = !g.collapsed;
                            new_val = g.collapsed;
                        }
                        if !self.read_only {
                            effects.push(Effect::SetGroupCollapsed {
                                group_id,
                                collapsed: new_val,
                            });
                        }
                        self.rebuild_rows(None);
                    }
                    Some(SidebarRow::SessionCard { session_key, .. }) => {
                        if let Some(pos) =
                            self.multi_selected.iter().position(|k| k == &session_key)
                        {
                            self.multi_selected.remove(pos);
                        } else if self.multi_selected.len() >= MAX_PANES {
                            self.status_toast =
                                Some(format!("Split view supports up to {MAX_PANES} sessions"));
                        } else {
                            // Enforce project-scoped split membership (owner decision 2026-10-14)
                            if let Some(first_key) = self.multi_selected.first() {
                                let first_cwd = self
                                    .data
                                    .sessions
                                    .get(first_key)
                                    .map(|s| normalize_cwd_for_split(&s.cwd))
                                    .unwrap_or_default();
                                let cur_cwd = self
                                    .data
                                    .sessions
                                    .get(&session_key)
                                    .map(|s| normalize_cwd_for_split(&s.cwd))
                                    .unwrap_or_default();
                                if !first_cwd.is_empty()
                                    && !cur_cwd.is_empty()
                                    && first_cwd != cur_cwd
                                {
                                    self.status_toast = Some(
                                        "Split view requires sessions in the same project".into(),
                                    );
                                    return;
                                }
                            }
                            self.multi_selected.push(session_key);
                        }
                    }
                    _ => {}
                },
                KeyCode::Enter => {
                    if self.multi_selected.len() >= 2 {
                        let keys = std::mem::take(&mut self.multi_selected);
                        self.open_group_panes_focus(&keys, None, true);
                        self.pending_sync_split_group = true;
                        return;
                    }
                    self.multi_selected.clear();
                    match self.rows.get(self.selected_row).cloned() {
                        Some(SidebarRow::OlderStack { .. }) => {
                            self.older_expanded = !self.older_expanded;
                            self.rebuild_rows(None);
                        }
                        Some(SidebarRow::SmartSectionHeader {
                            section_id,
                            collapsed,
                            ..
                        }) => {
                            self.smart_section_collapsed.insert(section_id, !collapsed);
                            self.rebuild_rows(None);
                        }
                        Some(SidebarRow::SmartShowMore {
                            section_id,
                            expanded,
                            ..
                        }) => {
                            if expanded {
                                self.smart_expanded_full_groups.remove(&section_id);
                            } else {
                                self.smart_expanded_full_groups.insert(section_id);
                            }
                            self.rebuild_rows(None);
                        }
                        Some(SidebarRow::SessionCard { session_key, .. }) => {
                            let is_live = self
                                .data
                                .sessions
                                .get(&session_key)
                                .is_some_and(|s| s.hosted_tmux_name.is_some());
                            if is_live {
                                self.open_session_or_group(&session_key, true);
                            } else if let Some(s) = self.data.sessions.get(&session_key).cloned() {
                                self.open_session_or_group(&session_key, false);
                                self.resume_session_effect(s, effects);
                            }
                        }
                        Some(SidebarRow::GroupCard { member_keys, .. }) => {
                            self.open_group_panes_focus(&member_keys, None, true);
                        }
                        _ => {}
                    }
                }
                _ => {}
            },
        }
    }

    pub(super) fn handle_modal_key(&mut self, key: KeyEvent, effects: &mut Vec<Effect>) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc {
            if let Some(Modal::NewSession(ns)) = self.modals.last_mut() {
                if ns.custom_dir_mode {
                    ns.custom_dir_mode = false;
                    ns.custom_dir_error = None;
                    ns.dir_tree = None;
                    return;
                }
                if !ns.project_filter.is_empty() {
                    ns.project_filter.clear();
                    ns.project_cursor = 0;
                    ns.error_msg = None;
                    return;
                }
            }
            if let Some(Modal::Plugins {
                pending_remove,
                status,
                ..
            }) = self.modals.last_mut()
            {
                if pending_remove.is_some() {
                    *pending_remove = None;
                    *status = "Cancelled".to_string();
                    return;
                }
            }
            self.pop_modal();
            return;
        }
        let Some(mut modal) = self.modals.pop() else {
            return;
        };
        let mut keep_modal = true;

        match &mut modal {
            Modal::Search {
                query,
                hits,
                cursor,
                searching_disk,
                total_matched,
                ..
            } => match key.code {
                KeyCode::Up => *cursor = cursor.saturating_sub(1),
                KeyCode::Down => {
                    if *cursor + 1 < hits.len() {
                        *cursor += 1;
                    }
                    if !query.trim().is_empty()
                        && !*searching_disk
                        && hits.len() < *total_matched
                        && *cursor + 10 >= hits.len()
                    {
                        *searching_disk = true;
                        effects.push(Effect::LoadMoreFulltextSearch {
                            query: query.trim().to_string(),
                            offset: hits.len(),
                        });
                    }
                }
                KeyCode::PageUp => *cursor = cursor.saturating_sub(6),
                KeyCode::PageDown => {
                    if !hits.is_empty() {
                        *cursor = (*cursor + 6).min(hits.len() - 1);
                    }
                    if !query.trim().is_empty()
                        && !*searching_disk
                        && hits.len() < *total_matched
                        && *cursor + 10 >= hits.len()
                    {
                        *searching_disk = true;
                        effects.push(Effect::LoadMoreFulltextSearch {
                            query: query.trim().to_string(),
                            offset: hits.len(),
                        });
                    }
                }
                KeyCode::Enter => {
                    keep_modal = false;
                    if let Some(h) = hits.get(*cursor).cloned() {
                        let visible: HashSet<String> = self
                            .visible_session_entries()
                            .into_iter()
                            .map(|(k, _)| k)
                            .collect();
                        if !visible.contains(&h.key) {
                            self.filter_query.clear();
                            if let Some(s) = self.lookup_session(&h.key).cloned() {
                                if !self.runtime_filters.contains(&s.runtime) {
                                    self.runtime_filters.clear();
                                }
                                if !self.session_matches_project_filter(&s) {
                                    self.project_filters.clear();
                                }
                                if !self.data.sessions.contains_key(&h.key) {
                                    self.data.sessions.insert(h.key.clone(), s);
                                    self.data.order.push(h.key.clone());
                                }
                            }
                            self.quick_filter = QuickFilterMode::Off;
                            self.multi_selected.clear();
                        }
                        self.older_expanded = true;
                        self.scroll_to_selected = true;
                        self.rebuild_rows(Some(&h.key));
                        self.open_session_or_group(&h.key, true);
                    }
                }
                KeyCode::Backspace => {
                    query.pop();
                    self.modals.push(modal);
                    self.refresh_search_modal(effects);
                    return;
                }
                KeyCode::Char(c) if !ctrl => {
                    query.push(c);
                    self.modals.push(modal);
                    self.refresh_search_modal(effects);
                    return;
                }
                _ => {}
            },
            Modal::NewSession(ns) => {
                if ns.custom_dir_mode {
                    if ns.dir_tree.is_none() {
                        let fallback_cwd = self
                            .current_or_fallback_cwd()
                            .unwrap_or_else(|| "~".to_string());
                        let init = expand_tilde(if ns.custom_dir_input.trim().is_empty() {
                            fallback_cwd.as_str()
                        } else {
                            ns.custom_dir_input.as_str()
                        });
                        ns.dir_tree = Some(crate::app::modal::DirTreeState::new(init));
                    }
                    let in_tree = ns.dir_tree.as_ref().is_some_and(|t| t.focus_in_tree);
                    if key.code == KeyCode::Tab {
                        if let Some(ref mut tree) = ns.dir_tree {
                            tree.focus_in_tree = !tree.focus_in_tree;
                        }
                    } else if in_tree {
                        if let Some(ref mut tree) = ns.dir_tree {
                            match key.code {
                                KeyCode::Up | KeyCode::Char('k') => {
                                    tree.cursor = tree.cursor.saturating_sub(1);
                                    if let Some(p) = tree.selected_path() {
                                        ns.custom_dir_input = p.to_string_lossy().into_owned();
                                        ns.custom_dir_error = None;
                                    }
                                }
                                KeyCode::Down | KeyCode::Char('j') => {
                                    if tree.cursor + 1 < tree.entries.len() {
                                        tree.cursor += 1;
                                    }
                                    if let Some(p) = tree.selected_path() {
                                        ns.custom_dir_input = p.to_string_lossy().into_owned();
                                        ns.custom_dir_error = None;
                                    }
                                }
                                KeyCode::Right | KeyCode::Char(' ') => {
                                    tree.toggle_selected();
                                    if let Some(p) = tree.selected_path() {
                                        ns.custom_dir_input = p.to_string_lossy().into_owned();
                                        ns.custom_dir_error = None;
                                    }
                                }
                                KeyCode::Left => {
                                    if let Some(entry) = tree.entries.get(tree.cursor).cloned() {
                                        if entry.expanded {
                                            tree.expanded_dirs.remove(&entry.path);
                                            tree.rebuild();
                                        } else if let Some(parent) = entry.path.parent() {
                                            if let Some(pos) =
                                                tree.entries.iter().position(|e| e.path == parent)
                                            {
                                                tree.cursor = pos;
                                                ns.custom_dir_input =
                                                    parent.to_string_lossy().into_owned();
                                            }
                                        }
                                    }
                                }
                                KeyCode::Enter => {
                                    if let Some(p) = tree.selected_path().map(Path::to_path_buf) {
                                        if p.is_dir() {
                                            let canon = p
                                                .canonicalize()
                                                .unwrap_or(p)
                                                .to_string_lossy()
                                                .into_owned();
                                            let label = canon
                                                .trim_end_matches('/')
                                                .rsplit('/')
                                                .next()
                                                .unwrap_or("folder")
                                                .to_string();
                                            if let Some(pos) =
                                                ns.projects.iter().position(|(_, c)| c == &canon)
                                            {
                                                ns.project_cursor = pos;
                                            } else {
                                                ns.projects.insert(0, (label, canon));
                                                ns.project_cursor = 0;
                                            }
                                            ns.project_filter.clear();
                                            ns.custom_dir_mode = false;
                                            ns.custom_dir_input.clear();
                                            ns.custom_dir_error = None;
                                            ns.dir_tree = None;
                                            ns.column = 1;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    } else {
                        match key.code {
                            KeyCode::Down => {
                                if let Some(ref mut tree) = ns.dir_tree {
                                    tree.focus_in_tree = true;
                                }
                            }
                            KeyCode::Enter => {
                                let expanded = expand_tilde(&ns.custom_dir_input);
                                if ns.custom_dir_input.trim().is_empty() {
                                    ns.custom_dir_error = Some("Enter a directory path".into());
                                } else if !expanded.is_dir() {
                                    ns.custom_dir_error = Some(format!(
                                        "Directory not found: {}",
                                        expanded.display()
                                    ));
                                } else {
                                    let canon = expanded
                                        .canonicalize()
                                        .unwrap_or(expanded)
                                        .to_string_lossy()
                                        .into_owned();
                                    let label = canon
                                        .trim_end_matches('/')
                                        .rsplit('/')
                                        .next()
                                        .unwrap_or("folder")
                                        .to_string();
                                    if let Some(pos) =
                                        ns.projects.iter().position(|(_, c)| c == &canon)
                                    {
                                        ns.project_cursor = pos;
                                    } else {
                                        ns.projects.insert(0, (label, canon));
                                        ns.project_cursor = 0;
                                    }
                                    ns.project_filter.clear();
                                    ns.custom_dir_mode = false;
                                    ns.custom_dir_input.clear();
                                    ns.custom_dir_error = None;
                                    ns.dir_tree = None;
                                    ns.column = 1;
                                }
                            }
                            KeyCode::Backspace => {
                                ns.custom_dir_input.pop();
                                ns.custom_dir_error = None;
                            }
                            KeyCode::Char(c) if !ctrl => {
                                ns.custom_dir_input.push(c);
                                ns.custom_dir_error = None;
                                let p = expand_tilde(&ns.custom_dir_input);
                                if p.is_dir() {
                                    ns.dir_tree = Some(crate::app::modal::DirTreeState::new(p));
                                }
                            }
                            _ => {}
                        }
                    }
                } else {
                    match key.code {
                        KeyCode::Char('o') | KeyCode::Char('O') if ctrl => {
                            let init_dir = filtered_projects(ns)
                                .get(ns.project_cursor)
                                .map(|(_, c)| PathBuf::from(c))
                                .or_else(|| self.current_or_fallback_cwd().map(PathBuf::from))
                                .unwrap_or_else(corral_core::paths::home_dir);
                            ns.custom_dir_input = init_dir.to_string_lossy().into_owned();
                            ns.dir_tree = Some(crate::app::modal::DirTreeState::new(init_dir));
                            ns.custom_dir_mode = true;
                            ns.custom_dir_error = None;
                        }
                        KeyCode::Tab => {
                            let max_qs = if ns.visible_qs_count > 0 {
                                ns.visible_qs_count.min(ns.quick_starts.len())
                            } else {
                                ns.quick_starts.len().min(8)
                            };
                            if max_qs > 0 {
                                ns.error_msg = None;
                                ns.quick_cursor = match ns.quick_cursor {
                                    None => Some(0),
                                    Some(i) if i + 1 < max_qs => Some(i + 1),
                                    Some(_) => None,
                                };
                            }
                        }
                        KeyCode::Delete => {
                            if let Some(qi) = ns.quick_cursor {
                                if qi < ns.quick_starts.len() {
                                    let removed = ns.quick_starts.remove(qi);
                                    if !self.read_only {
                                        effects.push(Effect::RemoveQuickStart {
                                            runtime_id: removed.runtime_id,
                                            cwd: removed.cwd,
                                            label: removed.project_label,
                                        });
                                    }
                                    ns.quick_cursor = if ns.quick_starts.is_empty() {
                                        None
                                    } else {
                                        Some(qi.min(ns.quick_starts.len() - 1))
                                    };
                                }
                            }
                        }
                        KeyCode::Left => {
                            ns.quick_cursor = None;
                            ns.column = 0;
                        }
                        KeyCode::Right => {
                            ns.quick_cursor = None;
                            ns.column = 1;
                        }
                        KeyCode::Up => {
                            ns.quick_cursor = None;
                            if ns.column == 0 {
                                ns.project_cursor = ns.project_cursor.saturating_sub(1);
                            } else {
                                ns.runtime_cursor = ns.runtime_cursor.saturating_sub(1);
                            }
                        }
                        KeyCode::Down => {
                            ns.quick_cursor = None;
                            if ns.column == 0 {
                                // +1 for "Open Folder…" row at the bottom
                                let max_n = filtered_projects(ns).len() + 1;
                                if ns.project_cursor + 1 < max_n {
                                    ns.project_cursor += 1;
                                }
                            } else if ns.runtime_cursor + 1 < ACTIVE_RUNTIMES.len() {
                                ns.runtime_cursor += 1;
                            }
                        }
                        KeyCode::Enter => {
                            ns.error_msg = None;
                            if let Some(qi) = ns.quick_cursor {
                                if let Some(combo) = ns.quick_starts.get(qi).cloned() {
                                    let avail = *self
                                        .installed_runtimes
                                        .get(&combo.runtime_id)
                                        .unwrap_or(&true);
                                    if !avail {
                                        ns.error_msg = Some(format!(
                                            "{} is not installed",
                                            crate::core::theme::runtime_display_name(
                                                &combo.runtime_id
                                            )
                                        ));
                                    } else if !Path::new(&combo.cwd).is_dir() {
                                        ns.error_msg =
                                            Some(format!("Directory not found: {}", combo.cwd));
                                    } else {
                                        keep_modal = false;
                                        self.spawn_hosted_effect(
                                            combo.runtime_id,
                                            combo.cwd,
                                            false,
                                            effects,
                                        );
                                    }
                                }
                            } else if ns.column == 0 {
                                let filtered = filtered_projects(ns);
                                if ns.project_cursor >= filtered.len() {
                                    let init_dir = self
                                        .current_or_fallback_cwd()
                                        .map(PathBuf::from)
                                        .unwrap_or_else(corral_core::paths::home_dir);
                                    ns.custom_dir_input = init_dir.to_string_lossy().into_owned();
                                    ns.dir_tree =
                                        Some(crate::app::modal::DirTreeState::new(init_dir));
                                    ns.custom_dir_mode = true;
                                    ns.custom_dir_error = None;
                                } else {
                                    ns.column = 1;
                                }
                            } else {
                                let filtered = filtered_projects(ns);
                                let rt = ACTIVE_RUNTIMES[ns.runtime_cursor].to_string();
                                let avail = *self.installed_runtimes.get(&rt).unwrap_or(&true);
                                if !avail {
                                    ns.error_msg = Some(format!(
                                        "{} is not installed",
                                        crate::core::theme::runtime_display_name(&rt)
                                    ));
                                } else if let Some((_, cwd)) =
                                    filtered.get(ns.project_cursor).cloned()
                                {
                                    if !Path::new(&cwd).is_dir() {
                                        ns.error_msg = Some(format!("Directory not found: {cwd}"));
                                    } else {
                                        keep_modal = false;
                                        self.spawn_hosted_effect(rt, cwd, false, effects);
                                    }
                                } else {
                                    ns.error_msg =
                                        Some("Select a project or use Open Folder (^O)".into());
                                }
                            }
                        }
                        KeyCode::Backspace if ns.column == 0 => {
                            ns.project_filter.pop();
                            ns.project_cursor = 0;
                            ns.error_msg = None;
                        }
                        KeyCode::Char(c) if !ctrl && ns.column == 0 => {
                            ns.project_filter.push(c);
                            ns.project_cursor = 0;
                            ns.error_msg = None;
                        }
                        _ => {}
                    }
                }
            }
            Modal::Actions { choices, cursor } => match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    let mut i = *cursor;
                    while i > 0 {
                        i -= 1;
                        if choices[i].is_selectable() {
                            *cursor = i;
                            break;
                        }
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    let mut i = *cursor;
                    while i + 1 < choices.len() {
                        i += 1;
                        if choices[i].is_selectable() {
                            *cursor = i;
                            break;
                        }
                    }
                }
                KeyCode::Enter => {
                    let choice = choices.get(*cursor).cloned();
                    if let Some(ch) = choice {
                        if !ch.is_selectable() {
                            keep_modal = true;
                        } else {
                            keep_modal = false;
                            let target_key = self.active_or_selected_key();
                            if let Some(key) = target_key {
                                if let Some(session) = self.data.sessions.get(&key).cloned() {
                                    match ch {
                                        ActionChoice::ExportJsonl => {
                                            let msgs = self
                                                .conversations
                                                .get(&key)
                                                .cloned()
                                                .unwrap_or_default();
                                            effects.push(Effect::ExportJsonl {
                                                session,
                                                messages: msgs,
                                            });
                                        }
                                        ActionChoice::CopySession { .. } => {
                                            self.copy_session_effect(session, effects);
                                        }
                                        ActionChoice::CopyCorralId { corral_id, .. } => {
                                            if !corral_id.is_empty() {
                                                effects
                                                    .push(Effect::CopyClipboard(corral_id.clone()));
                                                self.status_toast =
                                                    Some(format!("Copied {corral_id}"));
                                            }
                                        }
                                        ActionChoice::RestartSession { .. } => {
                                            self.restart_session_effect(session, effects);
                                        }
                                        ActionChoice::DeleteSession => {
                                            self.open_delete_modal();
                                        }
                                        ActionChoice::NewFromHistory { runtime, .. } => {
                                            self.handoff_session_effect(runtime, session, effects);
                                        }
                                        ActionChoice::Header(_) => {}
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            },
            Modal::ConfirmDelete { target_keys, .. } => {
                if matches!(key.code, KeyCode::Char('x') | KeyCode::Char('X')) {
                    keep_modal = false;
                    let keys = target_keys.clone();
                    let mut sessions_to_delete = Vec::new();
                    for key in &keys {
                        if let Some(s) = self.data.sessions.get(key).cloned() {
                            sessions_to_delete.push(s);
                        }
                        self.delete_session_optimistic(key);
                    }
                    if !self.is_demo && !sessions_to_delete.is_empty() {
                        effects.push(Effect::DeleteSessions {
                            sessions: sessions_to_delete,
                        });
                    }
                    if keys.len() == 1 {
                        self.status_toast = Some(format!("Deleted {}", keys[0]));
                    } else {
                        self.status_toast = Some(format!("Deleted {} sessions", keys.len()));
                    }
                }
            }
            Modal::Plugins {
                rows,
                cursor,
                pending_remove,
                status,
            } => {
                if let Some(target) = pending_remove.clone() {
                    match key.code {
                        KeyCode::Char('y') | KeyCode::Char('Y') => {
                            *pending_remove = None;
                            *status = format!("Removing {target}…");
                            effects.push(Effect::RemovePlugin(target));
                        }
                        KeyCode::Char('n') | KeyCode::Char('N') => {
                            *pending_remove = None;
                            *status = "Cancelled".to_string();
                        }
                        _ => {}
                    }
                } else {
                    match key.code {
                        KeyCode::Up | KeyCode::Char('k') => *cursor = cursor.saturating_sub(1),
                        KeyCode::Down | KeyCode::Char('j') => {
                            if *cursor + 1 < rows.len() {
                                *cursor += 1;
                            }
                        }
                        KeyCode::Char(' ') | KeyCode::Enter => {
                            if let Some(row) = rows.get(*cursor) {
                                let name = row.name.clone();
                                match row.kind {
                                    crate::app::modal::PluginRowKind::Installed => {
                                        let next_enabled = !row.enabled;
                                        *status = if next_enabled {
                                            format!("Enabling {name}…")
                                        } else {
                                            format!("Disabling {name}…")
                                        };
                                        effects.push(Effect::TogglePlugin {
                                            name,
                                            enabled: next_enabled,
                                        });
                                    }
                                    crate::app::modal::PluginRowKind::Catalog => {
                                        *status = format!("Installing {name}…");
                                        effects.push(Effect::InstallPlugin(name));
                                    }
                                    crate::app::modal::PluginRowKind::Path => {
                                        *status = format!(
                                            "PATH plugin corral-{name} ({})",
                                            row.entrypoint
                                        );
                                    }
                                }
                            }
                        }
                        KeyCode::Char('i') | KeyCode::Char('I') => {
                            if let Some(row) = rows.get(*cursor) {
                                if row.kind == crate::app::modal::PluginRowKind::Catalog {
                                    let name = row.name.clone();
                                    *status = format!("Installing {name}…");
                                    effects.push(Effect::InstallPlugin(name));
                                }
                            }
                        }
                        KeyCode::Char('u') | KeyCode::Char('U') => {
                            if let Some(row) = rows.get(*cursor) {
                                if row.kind == crate::app::modal::PluginRowKind::Installed {
                                    let name = row.name.clone();
                                    *status = format!("Upgrading {name}…");
                                    effects.push(Effect::UpgradePlugin(name));
                                }
                            }
                        }
                        KeyCode::Char('x') | KeyCode::Char('X') => {
                            if let Some(row) = rows.get(*cursor) {
                                if row.kind == crate::app::modal::PluginRowKind::Installed {
                                    let name = row.name.clone();
                                    *status = format!(
                                        "Remove plugin '{name}'? Press y to confirm, n/Esc to cancel"
                                    );
                                    *pending_remove = Some(name);
                                }
                            }
                        }
                        KeyCode::Char('d') | KeyCode::Char('D') => {
                            *status = "Running plugin doctor & repair…".to_string();
                            effects.push(Effect::DoctorPlugins);
                        }
                        KeyCode::Char('r') | KeyCode::Char('R') => {
                            *status = "Refreshing plugins…".to_string();
                            effects.push(Effect::RefreshPlugins);
                        }
                        _ => {}
                    }
                }
            }
            Modal::AgentPicker { cursor } => {
                let items = self.agent_picker_items();
                match key.code {
                    KeyCode::Up => *cursor = cursor.saturating_sub(1),
                    KeyCode::Down => {
                        if *cursor < items.len() {
                            *cursor += 1;
                        }
                    }
                    KeyCode::Char(' ') | KeyCode::Enter => {
                        if *cursor == 0 {
                            self.runtime_filters.clear();
                        } else if let Some(&rt) = items.get(*cursor - 1) {
                            let rts = rt.to_string();
                            if !self.runtime_filters.remove(&rts) {
                                self.runtime_filters.insert(rts);
                            }
                        }
                        self.list_scroll_lines = 0;
                        self.scroll_to_selected = true;
                        self.rebuild_rows(None);
                    }
                    _ => {}
                }
            }
            Modal::ProjectPicker { query, cursor } => {
                let projects = self.filtered_project_picker_items(query);
                let proj_len = projects.len();
                match key.code {
                    KeyCode::Up => *cursor = cursor.saturating_sub(1),
                    KeyCode::Down => {
                        if *cursor < proj_len {
                            *cursor += 1;
                        }
                    }
                    KeyCode::Char('u') | KeyCode::Char('U') if ctrl => {
                        query.clear();
                        *cursor = 0;
                    }
                    KeyCode::Backspace => {
                        query.pop();
                        *cursor = 0;
                    }
                    KeyCode::Char(' ') | KeyCode::Enter => {
                        if *cursor == 0 {
                            self.project_filters.clear();
                        } else if let Some((_, cwd)) = projects.get(*cursor - 1) {
                            let c = cwd.clone();
                            if !self.project_filters.remove(&c) {
                                self.project_filters.insert(c);
                            }
                        }
                        self.list_scroll_lines = 0;
                        self.scroll_to_selected = true;
                        self.rebuild_rows(None);
                    }
                    KeyCode::Char(c) if !ctrl => {
                        query.push(c);
                        *cursor = 0;
                    }
                    _ => {}
                }
            }
            Modal::NewPaneMenu { cursor } => {
                let items = self.new_pane_menu_items();
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') => *cursor = cursor.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => {
                        if *cursor + 1 < items.len() {
                            *cursor += 1;
                        }
                    }
                    KeyCode::Enter => {
                        keep_modal = false;
                        if let Some(&(rt_id, _)) = items.get(*cursor) {
                            if rt_id == "shell" {
                                if let Some(cwd) = self.current_or_fallback_cwd() {
                                    self.spawn_hosted_effect(rt_id.to_string(), cwd, true, effects);
                                }
                            } else if let Some(cwd) = self.current_project_cwd() {
                                self.spawn_hosted_effect(rt_id.to_string(), cwd, true, effects);
                            } else {
                                self.open_new_session_modal();
                            }
                        }
                    }
                    _ => {}
                }
            }
            Modal::Settings { ref mut cursor } => {
                const SETTINGS_COUNT: usize = 2;
                match key.code {
                    KeyCode::Up => *cursor = cursor.saturating_sub(1),
                    KeyCode::Down => {
                        if *cursor + 1 < SETTINGS_COUNT {
                            *cursor += 1;
                        }
                    }
                    KeyCode::Enter | KeyCode::Char(' ') => match *cursor {
                        0 => self.toggle_theme(effects),
                        1 => {
                            keep_modal = false;
                            self.open_plugins_modal(effects);
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
        }

        if keep_modal {
            self.modals.push(modal);
        }
    }

    pub(crate) fn open_settings_modal(&mut self) {
        self.modals.clear();
        self.modals.push(Modal::Settings { cursor: 0 });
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
        self.status_toast = Some(if self.palette.is_dark {
            "Dark theme".into()
        } else {
            "Light theme".into()
        });
    }

    pub(super) fn handle_mouse(&mut self, mouse: MouseEvent, effects: &mut Vec<Effect>) -> bool {
        let x = mouse.column;
        let y = mouse.row;
        let has_path_mod = mouse
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);

        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if !self.modals.is_empty() {
                    for &(r, action) in &self.hits.footer_item_rects.clone() {
                        if hit(r, x, y) {
                            if let FooterAction::ModalKey(ev) = action {
                                self.handle_modal_key(ev, effects);
                            }
                            return true;
                        }
                    }
                    if !hit(self.hits.modal_rect, x, y) {
                        self.pop_modal();
                        return true;
                    }
                    // NewSession mouse clicks (Quick Start chips, Open Folder, dir tree, projects, runtimes)
                    if matches!(self.modals.last(), Some(Modal::NewSession(_))) {
                        for &(r, di) in &self.hits.ns_dir_tree_rects.clone() {
                            if hit(r, x, y) {
                                if let Some(Modal::NewSession(ns)) = self.modals.last_mut() {
                                    if let Some(ref mut tree) = ns.dir_tree {
                                        tree.cursor = di;
                                        tree.focus_in_tree = true;
                                        tree.toggle_selected();
                                        if let Some(p) = tree.selected_path() {
                                            ns.custom_dir_input = p.to_string_lossy().into_owned();
                                            ns.custom_dir_error = None;
                                        }
                                    }
                                }
                                return true;
                            }
                        }
                        for &(r, qi) in &self.hits.ns_qs_rects.clone() {
                            if hit(r, x, y) {
                                let combo = if let Some(Modal::NewSession(ns)) = self.modals.last()
                                {
                                    ns.quick_starts.get(qi).cloned()
                                } else {
                                    None
                                };
                                if let Some(c) = combo {
                                    let avail = *self
                                        .installed_runtimes
                                        .get(&c.runtime_id)
                                        .unwrap_or(&true);
                                    if !avail {
                                        if let Some(Modal::NewSession(ns)) = self.modals.last_mut()
                                        {
                                            ns.error_msg = Some(format!(
                                                "{} is not installed",
                                                crate::core::theme::runtime_display_name(
                                                    &c.runtime_id
                                                )
                                            ));
                                        }
                                        return true;
                                    }
                                    if !Path::new(&c.cwd).is_dir() {
                                        if let Some(Modal::NewSession(ns)) = self.modals.last_mut()
                                        {
                                            ns.error_msg =
                                                Some(format!("Directory not found: {}", c.cwd));
                                        }
                                        return true;
                                    }
                                    self.pop_modal();
                                    self.spawn_hosted_effect(c.runtime_id, c.cwd, false, effects);
                                }
                                return true;
                            }
                        }
                        if hit(self.hits.ns_open_folder_rect, x, y) {
                            let init_dir = self
                                .current_or_fallback_cwd()
                                .map(PathBuf::from)
                                .unwrap_or_else(corral_core::paths::home_dir);
                            if let Some(Modal::NewSession(ns)) = self.modals.last_mut() {
                                ns.custom_dir_input = init_dir.to_string_lossy().into_owned();
                                ns.dir_tree = Some(crate::app::modal::DirTreeState::new(init_dir));
                                ns.custom_dir_mode = true;
                                ns.custom_dir_error = None;
                            }
                            return true;
                        }
                        for &(r, pi) in &self.hits.ns_proj_rects.clone() {
                            if hit(r, x, y) {
                                if let Some(Modal::NewSession(ns)) = self.modals.last_mut() {
                                    ns.project_cursor = pi;
                                    ns.column = 1;
                                    ns.quick_cursor = None;
                                }
                                return true;
                            }
                        }
                        for &(r, ri) in &self.hits.ns_rt_rects.clone() {
                            if hit(r, x, y) {
                                let rt_opt = ACTIVE_RUNTIMES.get(ri).copied();
                                if let Some(rt) = rt_opt {
                                    let avail = *self.installed_runtimes.get(rt).unwrap_or(&true);
                                    if !avail {
                                        if let Some(Modal::NewSession(ns)) = self.modals.last_mut()
                                        {
                                            ns.runtime_cursor = ri;
                                            ns.column = 1;
                                            ns.error_msg = Some(format!(
                                                "{} is not installed",
                                                crate::core::theme::runtime_display_name(rt)
                                            ));
                                        }
                                        return true;
                                    }
                                    let cwd_opt =
                                        if let Some(Modal::NewSession(ns)) = self.modals.last() {
                                            filtered_projects(ns)
                                                .get(ns.project_cursor)
                                                .map(|(_, cwd)| cwd.clone())
                                        } else {
                                            None
                                        };
                                    if let Some(cwd) = cwd_opt {
                                        if !Path::new(&cwd).is_dir() {
                                            if let Some(Modal::NewSession(ns)) =
                                                self.modals.last_mut()
                                            {
                                                ns.error_msg =
                                                    Some(format!("Directory not found: {cwd}"));
                                            }
                                            return true;
                                        }
                                        self.pop_modal();
                                        self.spawn_hosted_effect(
                                            rt.to_string(),
                                            cwd,
                                            false,
                                            effects,
                                        );
                                    } else if let Some(Modal::NewSession(ns)) =
                                        self.modals.last_mut()
                                    {
                                        ns.error_msg =
                                            Some("Select a project or use Open Folder (^O)".into());
                                    }
                                }
                                return true;
                            }
                        }
                        return true;
                    }
                    // Support direct mouse click selection inside active modals
                    for &(r, item_idx) in &self.hits.modal_item_rects.clone() {
                        if hit(r, x, y) {
                            if let Some(
                                Modal::Search { cursor, .. }
                                | Modal::Actions { cursor, .. }
                                | Modal::Plugins { cursor, .. }
                                | Modal::AgentPicker { cursor }
                                | Modal::ProjectPicker { cursor, .. }
                                | Modal::NewPaneMenu { cursor }
                                | Modal::Settings { cursor },
                            ) = self.modals.last_mut()
                            {
                                *cursor = item_idx;
                            }
                            self.handle_modal_key(
                                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                                effects,
                            );
                            return true;
                        }
                    }
                    return true;
                }
                if !self.update_dismissed {
                    if let Some(ref offer) = self.update_offer {
                        if hit(self.hits.update_toast_close_rect, x, y) {
                            let ver = offer.latest.clone();
                            self.update_dismissed = true;
                            effects.push(Effect::DismissUpdate(ver));
                            return true;
                        }
                        if hit(self.hits.update_toast_rect, x, y) {
                            effects.push(Effect::UpgradeAndRestart {
                                version: offer.latest.clone(),
                                channel: offer.channel.clone(),
                            });
                            return true;
                        }
                    }
                }
                for &(r, action) in &self.hits.footer_item_rects.clone() {
                    if hit(r, x, y) {
                        self.status_toast = None;
                        match action {
                            FooterAction::NewSession => self.open_new_session_modal(),
                            FooterAction::Search => self.open_search_modal(effects),
                            FooterAction::Pin => self.trigger_toggle_pin(effects),
                            FooterAction::Actions => self.open_actions_modal(),
                            FooterAction::Settings => self.open_settings_modal(),
                            FooterAction::Quit => effects.push(Effect::Quit),
                            FooterAction::ModalKey(_) => {}
                        }
                        return true;
                    }
                }
                if hit(self.hits.footer_brand_rect, x, y) {
                    effects.push(Effect::OpenUrl("https://github.com/x0c/corral".into()));
                    return true;
                }
                if hit(self.hits.resizer_rect, x, y) {
                    let now = std::time::Instant::now();
                    let is_double = self.last_resizer_click.is_some_and(|prev| {
                        now.duration_since(prev) <= std::time::Duration::from_millis(400)
                    });
                    if is_double {
                        self.last_resizer_click = None;
                        self.dragging_resizer = false;
                        self.drag_moved = false;
                        self.sidebar_width = 39;
                        self.invalidate_pane_sizes();
                        if !self.read_only {
                            effects.push(Effect::SetSidebarWidth(39));
                        }
                        self.status_toast = Some("Sidebar width reset (39)".into());
                    } else {
                        self.last_resizer_click = Some(now);
                        self.dragging_resizer = true;
                        self.drag_start_x = x;
                        self.drag_start_width = self.sidebar_width;
                        self.drag_moved = false;
                    }
                    return true;
                }
                if hit(self.hits.new_session_rect, x, y) {
                    self.open_new_session_modal();
                    return true;
                }
                if hit(self.hits.sidebar_toggle_rect, x, y) {
                    self.sidebar_visible = !self.sidebar_visible;
                    if !self.read_only {
                        effects.push(Effect::SetSidebarVisible(self.sidebar_visible));
                    }
                    return true;
                }
                for (r, rt_id) in self.hits.topbar_runtime_rects.clone() {
                    if hit(r, x, y) {
                        if rt_id == "__menu__" {
                            self.push_modal(Modal::NewPaneMenu { cursor: 0 });
                        } else if rt_id == "shell" {
                            if let Some(cwd) = self.current_or_fallback_cwd() {
                                self.spawn_hosted_effect(rt_id, cwd, true, effects);
                            }
                        } else if let Some(cwd) = self.current_project_cwd() {
                            self.spawn_hosted_effect(rt_id, cwd, true, effects);
                        } else {
                            self.open_new_session_modal();
                        }
                        return true;
                    }
                }
                if hit(self.hits.filter_input_rect, x, y) {
                    if !self.filter_query.is_empty()
                        && x >= self.hits.filter_input_rect.x + self.hits.filter_input_rect.width
                            - 3
                    {
                        self.filter_query.clear();
                        self.list_scroll_lines = 0;
                        self.scroll_to_selected = true;
                        self.rebuild_rows(None);
                    } else {
                        self.base_focus = BaseFocus::FilterInput;
                    }
                    return true;
                }
                if !self.runtime_filters.is_empty() && hit(self.hits.agent_clear_rect, x, y) {
                    self.runtime_filters.clear();
                    self.list_scroll_lines = 0;
                    self.scroll_to_selected = true;
                    self.rebuild_rows(None);
                    return true;
                }
                if hit(self.hits.agent_chip_rect, x, y) {
                    self.push_modal(Modal::AgentPicker { cursor: 0 });
                    return true;
                }
                if !self.project_filters.is_empty() && hit(self.hits.project_clear_rect, x, y) {
                    self.project_filters.clear();
                    self.list_scroll_lines = 0;
                    self.scroll_to_selected = true;
                    self.rebuild_rows(None);
                    return true;
                }
                if hit(self.hits.project_chip_rect, x, y) {
                    self.push_modal(Modal::ProjectPicker {
                        query: String::new(),
                        cursor: 0,
                    });
                    return true;
                }
                if hit(self.hits.focus_chip_rect, x, y) {
                    if self.smart_available {
                        self.toggle_smart_mode(effects);
                    } else {
                        self.quick_filter = self.quick_filter.next();
                        self.list_scroll_lines = 0;
                        self.scroll_to_selected = true;
                        self.rebuild_rows(None);
                    }
                    return true;
                }
                if self.smart_error.is_some() && hit(self.hits.smart_banner_rect, x, y) {
                    self.trigger_smart_refresh(true, effects);
                    return true;
                }

                for &(r, pane_idx, prompt_idx) in &self.hits.hud_prompt_rects.clone() {
                    if hit(r, x, y) {
                        if let Some(p) = self.panes.get_mut(pane_idx) {
                            if let Some(ref tname) = p.tmux_name {
                                if tname != "__demo_live__" {
                                    let runtime = self
                                        .data
                                        .sessions
                                        .get(&p.session_key)
                                        .map(|s| s.runtime.clone())
                                        .unwrap_or_default();
                                    let prompt_lookup =
                                        self.conversations.get(&p.session_key).and_then(|msgs| {
                                            let prompts: Vec<String> = msgs
                                                .iter()
                                                .filter(|m| {
                                                    crate::ui::pane::is_human_user_prompt(
                                                        &m.role, &m.text,
                                                    )
                                                })
                                                .map(|m| {
                                                    m.text
                                                        .split_whitespace()
                                                        .collect::<Vec<_>>()
                                                        .join(" ")
                                                })
                                                .collect();
                                            let target = prompts.get(prompt_idx)?.clone();
                                            let occ = prompts[..prompt_idx]
                                                .iter()
                                                .filter(|t| *t == &target)
                                                .count();
                                            let total =
                                                prompts.iter().filter(|t| *t == &target).count();
                                            Some((target, occ, total, prompts))
                                        });
                                    if let Some((pt, occurrence, total, prompt_texts)) =
                                        prompt_lookup
                                    {
                                        if let Some(prev_cancel) = p.prompt_cancel.take() {
                                            prev_cancel.store(true, Ordering::Relaxed);
                                        }
                                        let cancel = Arc::new(AtomicBool::new(false));
                                        p.prompt_cancel = Some(cancel.clone());
                                        p.hud_locating =
                                            Some((prompt_idx, std::time::Instant::now()));
                                        p.hud_locate_error = None;
                                        let h = self
                                            .hits
                                            .pane_rects
                                            .get(pane_idx)
                                            .map(|pr| pr.height)
                                            .unwrap_or(28);
                                        effects.push(Effect::JumpToPrompt {
                                            tmux_name: tname.clone(),
                                            runtime,
                                            prompt_idx,
                                            prompt_text: pt,
                                            occurrence,
                                            total,
                                            prompt_texts,
                                            height: h,
                                            cancel,
                                        });
                                    }
                                }
                            } else if let Some(&anchor) = p.preview_prompt_anchors.get(prompt_idx) {
                                p.detail_stick_bottom = false;
                                p.detail_offset = anchor;
                            }
                        }
                        return true;
                    }
                }
                for &(r, pane_idx) in &self.hits.hud_latest_rects.clone() {
                    if hit(r, x, y) {
                        if let Some(p) = self.panes.get_mut(pane_idx) {
                            p.history_offset = 0;
                            p.detail_stick_bottom = true;
                            p.detail_offset = p.preview_total_lines;
                            if let Some(ref tname) = p.tmux_name {
                                if tname != "__demo_live__" {
                                    let runtime = self
                                        .data
                                        .sessions
                                        .get(&p.session_key)
                                        .map(|s| s.runtime.clone())
                                        .unwrap_or_default();
                                    let h = self
                                        .hits
                                        .pane_rects
                                        .get(pane_idx)
                                        .map(|pr| pr.height)
                                        .unwrap_or(28);
                                    effects.push(Effect::ReturnToLatest {
                                        tmux_name: tname.clone(),
                                        runtime,
                                        height: h,
                                    });
                                }
                            }
                        }
                        return true;
                    }
                }
                for &(r, pane_idx) in &self.hits.hud_rects.clone() {
                    if hit(r, x, y) {
                        if let Some(p) = self.panes.get_mut(pane_idx) {
                            p.hud_expanded = !p.hud_expanded;
                            let sk = p.session_key.clone();
                            let exp = p.hud_expanded;
                            self.hud_overrides.insert(sk, exp);
                            if exp && !self.is_demo {
                                effects.push(Effect::CheckConversationFreshness);
                            }
                        }
                        return true;
                    }
                }
                for &(r, pane_idx) in &self.hits.pane_close_rects {
                    if hit(r, x, y) {
                        self.close_pane(pane_idx);
                        return true;
                    }
                }
                for (idx, &r) in self.hits.pane_rects.iter().enumerate() {
                    if hit(r, x, y) {
                        // Ctrl+Click / Alt+Click reveals file or folder path (resolving bare filenames against live tmux cwd)
                        if has_path_mod {
                            let rel_c = x.saturating_sub(r.x) as usize;
                            let rel_r = y.saturating_sub(r.y) as usize;
                            if let Some(p) = self.panes.get(idx) {
                                let cwd = self
                                    .lookup_session(&p.session_key)
                                    .map(|s| s.cwd.clone())
                                    .unwrap_or_default();
                                let row_text = if p.tmux_name.is_some() {
                                    p.vt.plain_lines().get(rel_r).cloned()
                                } else {
                                    p.rendered_plain_lines.get(rel_r).cloned()
                                };
                                if let Some(line_text) = row_text {
                                    if extract_token_at_col(&line_text, rel_c).is_some() {
                                        effects.push(Effect::ResolveAndOpenPanePath {
                                            tmux_name: p.tmux_name.clone(),
                                            line_text,
                                            click_col: rel_c,
                                            cwd,
                                        });
                                        return true;
                                    }
                                }
                            }
                        }
                        self.active_pane_idx = idx;
                        self.base_focus = BaseFocus::Pane(idx);
                        if let Some(sk) = self.panes.get(idx).map(|p| p.session_key.clone()) {
                            if let Some(pos) = self.rows.iter().position(|row| match row {
                                SidebarRow::SessionCard { session_key, .. } => *session_key == sk,
                                _ => false,
                            }) {
                                self.selected_row = pos;
                            }
                        }
                        self.selection = None;
                        self.mouse_down_in_pane =
                            Some((idx, x.saturating_sub(r.x), y.saturating_sub(r.y)));
                        if let Some(p) = self.panes.get(idx) {
                            if let Some(ref tname) = p.tmux_name {
                                if tname != "__demo_live__"
                                    && p.history_offset == 0
                                    && p.pane_state.mouse_any_flag
                                    && !mouse.modifiers.contains(KeyModifiers::SHIFT)
                                {
                                    effects.push(Effect::ForwardMouseButton {
                                        tmux_name: tname.clone(),
                                        button: MouseButton::Left,
                                        kind: mouse.kind,
                                        mods: mouse.modifiers,
                                        col: x.saturating_sub(r.x),
                                        row: y.saturating_sub(r.y),
                                    });
                                }
                            }
                        }
                        return true;
                    }
                }
                for &(r, target_line, target_row) in &self.hits.sticky_anchor_rects.clone() {
                    if hit(r, x, y) {
                        self.list_scroll_lines = target_line;
                        self.scroll_to_selected = false;
                        if target_row < self.rows.len() {
                            self.selected_row = target_row;
                        }
                        self.base_focus = BaseFocus::Sidebar;
                        return true;
                    }
                }
                for &(r, row_idx) in &self.hits.list_row_rects {
                    if hit(r, x, y) {
                        if let Some(row) = self.rows.get(row_idx).cloned() {
                            if !row.is_selectable() {
                                return false;
                            }
                            self.selected_row = row_idx;
                            match row {
                                SidebarRow::OlderStack { .. } => {
                                    self.older_expanded = !self.older_expanded;
                                    self.rebuild_rows(None);
                                }
                                SidebarRow::SmartSectionHeader {
                                    section_id,
                                    collapsed,
                                    ..
                                } => {
                                    self.smart_section_collapsed.insert(section_id, !collapsed);
                                    self.rebuild_rows(None);
                                }
                                SidebarRow::SmartShowMore {
                                    section_id,
                                    expanded,
                                    ..
                                } => {
                                    if expanded {
                                        self.smart_expanded_full_groups.remove(&section_id);
                                    } else {
                                        self.smart_expanded_full_groups.insert(section_id);
                                    }
                                    self.rebuild_rows(None);
                                }
                                SidebarRow::GroupCard {
                                    group_id,
                                    member_keys,
                                    ..
                                } => {
                                    if x <= r.x + 3 {
                                        let mut new_val = false;
                                        if let Some(g) = self
                                            .data
                                            .groups
                                            .iter_mut()
                                            .find(|g| g.group_id == group_id)
                                        {
                                            g.collapsed = !g.collapsed;
                                            new_val = g.collapsed;
                                        }
                                        if !self.read_only {
                                            effects.push(Effect::SetGroupCollapsed {
                                                group_id,
                                                collapsed: new_val,
                                            });
                                        }
                                        self.rebuild_rows(None);
                                    } else {
                                        self.open_group_panes_focus(&member_keys, None, true);
                                    }
                                }
                                SidebarRow::SessionCard { session_key, .. } => {
                                    let is_live = self
                                        .data
                                        .sessions
                                        .get(&session_key)
                                        .is_some_and(|s| s.hosted_tmux_name.is_some());
                                    self.open_session_or_group(&session_key, is_live);
                                }
                                SidebarRow::Separator { .. } => {}
                            }
                        }
                        return true;
                    }
                }
                false
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.dragging_resizer {
                    let right_total = self
                        .hits
                        .pane_rects
                        .iter()
                        .map(|r| r.width)
                        .sum::<u16>()
                        .saturating_add(self.panes.len().saturating_sub(1) as u16);
                    let total_w = self.hits.sidebar_rect.width + 1 + right_total;
                    let max_w = if total_w > 50 {
                        total_w.saturating_sub(25).clamp(28, 72)
                    } else {
                        72
                    };
                    let delta = x as isize - self.drag_start_x as isize;
                    let next_w =
                        ((self.drag_start_width as isize) + delta).clamp(28, max_w as isize) as u16;
                    if x != self.drag_start_x || next_w != self.sidebar_width {
                        self.drag_moved = true;
                    }
                    if next_w != self.sidebar_width {
                        self.sidebar_width = next_w;
                        return true;
                    }
                    return false;
                }
                if let Some((idx, sx, sy)) = self.mouse_down_in_pane {
                    if let Some(&r) = self.hits.pane_rects.get(idx) {
                        let ex = x.saturating_sub(r.x).min(r.width.saturating_sub(1));
                        let ey = y.saturating_sub(r.y).min(r.height.saturating_sub(1));
                        if let Some(p) = self.panes.get(idx) {
                            if let Some(ref tname) = p.tmux_name {
                                if tname != "__demo_live__"
                                    && p.history_offset == 0
                                    && p.pane_state.mouse_any_flag
                                    && !mouse.modifiers.contains(KeyModifiers::SHIFT)
                                {
                                    effects.push(Effect::ForwardMouseButton {
                                        tmux_name: tname.clone(),
                                        button: MouseButton::Left,
                                        kind: mouse.kind,
                                        mods: mouse.modifiers,
                                        col: ex,
                                        row: ey,
                                    });
                                    return false;
                                }
                            }
                        }
                        if (ex, ey) != (sx, sy) {
                            self.selection = Some(TextSelection {
                                pane_idx: idx,
                                start: (sx, sy),
                                end: (ex, ey),
                            });
                            return true;
                        }
                    }
                }
                false
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let mut changed = false;
                if self.dragging_resizer {
                    self.dragging_resizer = false;
                    if self.drag_moved && !self.read_only {
                        effects.push(Effect::SetSidebarWidth(self.sidebar_width));
                    }
                    self.drag_moved = false;
                    changed = true;
                }
                if let Some((idx, sx, sy)) = self.mouse_down_in_pane.take() {
                    if let Some(selected) = self.extract_selected_text() {
                        effects.push(Effect::CopyClipboard(selected));
                        self.status_toast = Some("Copied selection (OSC 52)".into());
                        changed = true;
                    } else if let Some(&r) = self.hits.pane_rects.get(idx) {
                        let ex = x.saturating_sub(r.x);
                        let ey = y.saturating_sub(r.y);
                        if (ex, ey) == (sx, sy)
                            || self
                                .panes
                                .get(idx)
                                .is_some_and(|p| p.pane_state.mouse_any_flag)
                        {
                            if let Some(p) = self.panes.get(idx) {
                                if let Some(ref tname) = p.tmux_name {
                                    if tname != "__demo_live__"
                                        && p.history_offset == 0
                                        && p.pane_state.mouse_any_flag
                                    {
                                        effects.push(Effect::ForwardMouseButton {
                                            tmux_name: tname.clone(),
                                            button: MouseButton::Left,
                                            kind: mouse.kind,
                                            mods: mouse.modifiers,
                                            col: ex,
                                            row: ey,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
                changed
            }
            MouseEventKind::Down(btn @ (MouseButton::Middle | MouseButton::Right))
            | MouseEventKind::Up(btn @ (MouseButton::Middle | MouseButton::Right))
            | MouseEventKind::Drag(btn @ (MouseButton::Middle | MouseButton::Right)) => {
                if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Right))
                    && self.modals.is_empty()
                    && self.smart_available
                    && self.smart_enabled
                    && hit(self.hits.focus_chip_rect, x, y)
                {
                    self.trigger_smart_refresh(true, effects);
                    self.status_toast = Some(self.lang.smart_refreshing().to_string());
                    return true;
                }
                if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Right))
                    && matches!(self.modals.last(), Some(Modal::NewSession(_)))
                {
                    for &(r, qi) in &self.hits.ns_qs_rects.clone() {
                        if hit(r, x, y) {
                            if let Some(Modal::NewSession(ns)) = self.modals.last_mut() {
                                if qi < ns.quick_starts.len() {
                                    let removed = ns.quick_starts.remove(qi);
                                    if !self.read_only {
                                        effects.push(Effect::RemoveQuickStart {
                                            runtime_id: removed.runtime_id,
                                            cwd: removed.cwd,
                                            label: removed.project_label,
                                        });
                                    }
                                    ns.quick_cursor = None;
                                }
                            }
                            return true;
                        }
                    }
                }
                for (idx, &r) in self.hits.pane_rects.iter().enumerate() {
                    if hit(r, x, y) {
                        if let Some(p) = self.panes.get(idx) {
                            if let Some(ref tname) = p.tmux_name {
                                if tname != "__demo_live__"
                                    && p.history_offset == 0
                                    && p.pane_state.mouse_any_flag
                                {
                                    effects.push(Effect::ForwardMouseButton {
                                        tmux_name: tname.clone(),
                                        button: btn,
                                        kind: mouse.kind,
                                        mods: mouse.modifiers,
                                        col: x.saturating_sub(r.x),
                                        row: y.saturating_sub(r.y),
                                    });
                                    return false;
                                }
                            }
                        }
                    }
                }
                false
            }
            MouseEventKind::ScrollUp => self.handle_scroll(x, y, true, effects),
            MouseEventKind::ScrollDown => self.handle_scroll(x, y, false, effects),
            MouseEventKind::Moved => {
                let over = hit(self.hits.resizer_rect, x, y);
                if over != self.hovering_resizer {
                    self.hovering_resizer = over;
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    pub(super) fn handle_scroll(
        &mut self,
        x: u16,
        y: u16,
        up: bool,
        effects: &mut Vec<Effect>,
    ) -> bool {
        for &(r, pane_idx) in &self.hits.hud_rects {
            if hit(r, x, y) {
                if let Some(p) = self.panes.get_mut(pane_idx) {
                    if p.hud_expanded {
                        p.hud_scroll = if up {
                            p.hud_scroll.saturating_add(1)
                        } else {
                            p.hud_scroll.saturating_sub(1)
                        };
                        return true;
                    }
                }
            }
        }
        if hit(self.hits.sidebar_rect, x, y) {
            self.list_scroll_lines = if up {
                self.list_scroll_lines.saturating_sub(3)
            } else {
                self.list_scroll_lines.saturating_add(3)
            };
            return true;
        }
        for (idx, &r) in self.hits.pane_rects.iter().enumerate() {
            if hit(r, x, y) {
                if let Some(p) = self.panes.get_mut(idx) {
                    if let Some(ref tname) = p.tmux_name {
                        if tname != "__demo_live__" {
                            if p.pane_state.mouse_any_flag {
                                effects.push(Effect::ForwardMouseWheel {
                                    tmux_name: tname.clone(),
                                    up,
                                    col: x.saturating_sub(r.x),
                                    row: y.saturating_sub(r.y),
                                });
                                return false;
                            } else {
                                p.history_offset = if up {
                                    p.history_offset
                                        .saturating_add(3)
                                        .min(p.pane_state.history_size)
                                } else {
                                    p.history_offset.saturating_sub(3)
                                };
                                effects.push(Effect::CaptureSnapshot {
                                    tmux_name: tname.clone(),
                                    history_offset: p.history_offset,
                                    height: r.height,
                                });
                                return true;
                            }
                        }
                    } else {
                        if up {
                            p.detail_stick_bottom = false;
                            p.detail_offset = p.detail_offset.saturating_sub(3);
                        } else {
                            p.detail_offset = p.detail_offset.saturating_add(3);
                            if p.detail_offset >= p.preview_total_lines {
                                p.detail_stick_bottom = true;
                            }
                        }
                        return true;
                    }
                }
                break;
            }
        }
        false
    }
}

pub fn hit(rect: Rect, x: u16, y: u16) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}
