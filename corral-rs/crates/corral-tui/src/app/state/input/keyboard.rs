use super::*;

impl AppState {
    pub(in crate::app::state) fn handle_key(&mut self, key: KeyEvent, effects: &mut Vec<Effect>) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        self.status_toast = None;

        // Always-available exit key
        if ctrl && matches!(key.code, KeyCode::Char('q') | KeyCode::Char('Q')) {
            if self.may_quit_for_update() {
                effects.push(Effect::Quit);
            }
            return;
        }

        if self.update_panel_visible {
            // Holding Enter must not confirm and then restart a fast update.
            if key.kind == crossterm::event::KeyEventKind::Press {
                match key.code {
                    KeyCode::Enter => self.update_primary(effects),
                    KeyCode::Esc => self.update_secondary(),
                    _ => {}
                }
            }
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
            BaseFocus::Pane(idx) if self.panes.get(idx).is_some_and(|p| p.is_terminal_view() && p.tmux_name.as_deref() != Some("__demo_live__"))
        );

        // Chat / non-terminal pane scroll keys (owner ruling 2026-12-08: Ctrl+G, F2, F8,
        // F12, Alt+Left/Right, and Ctrl+\ are removed; theme & plugins live inside Settings).
        if !in_live_pane && self.base_focus != BaseFocus::FilterInput {
            let in_chat_composer = matches!(
                self.base_focus,
                BaseFocus::Pane(idx) if self.panes.get(idx).is_some_and(|p| p.is_chat_view() && p.chat_focus == ChatFocus::Composer)
            );
            let active_idx = self.active_pane_idx;
            let active_view_h = self
                .hits
                .pane_rects
                .get(active_idx)
                .map_or(0, |r| r.height as usize);
            if let Some(pane) = self.panes.get_mut(active_idx) {
                if !pane.is_terminal_view() {
                    let max_scroll = pane.preview_total_lines.saturating_sub(active_view_h);
                    match key.code {
                        KeyCode::PageUp => {
                            if max_scroll > 0 && pane.detail_offset > 0 {
                                pane.detail_stick_bottom = false;
                                pane.detail_offset = pane.detail_offset.saturating_sub(15);
                            }
                            return;
                        }
                        KeyCode::PageDown => {
                            pane.detail_offset = pane.detail_offset.saturating_add(15);
                            if pane.detail_offset >= max_scroll {
                                pane.detail_offset = max_scroll;
                                pane.detail_stick_bottom = true;
                            }
                            return;
                        }
                        KeyCode::Home if !in_chat_composer => {
                            if max_scroll > 0 {
                                pane.detail_stick_bottom = false;
                                pane.detail_offset = 0;
                            }
                            return;
                        }
                        KeyCode::End if !in_chat_composer => {
                            pane.detail_stick_bottom = true;
                            pane.detail_offset = max_scroll;
                            return;
                        }
                        _ => {}
                    }
                }
            }
        }

        match self.base_focus {
            BaseFocus::Coco => {
                self.handle_coco_key(key, effects);
            }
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
                    if pane.is_terminal_view() {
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
                        }
                    } else if pane.startup_failure.is_some() {
                        match key.code {
                            KeyCode::Enter => {
                                let sk = pane.session_key.clone();
                                let pending_rt = pane.pending_runtime.clone();
                                if let Some(s) = self.lookup_session(&sk).cloned() {
                                    if let Some(p) = self.panes.get_mut(idx) {
                                        p.startup_failure = None;
                                    }
                                    self.spawn_hosted_effect(s.runtime, s.cwd, false, effects);
                                } else if let Some(rt) = pending_rt {
                                    if let Some(cwd) = self.current_or_fallback_cwd() {
                                        if let Some(p) = self.panes.get_mut(idx) {
                                            p.startup_failure = None;
                                        }
                                        self.spawn_hosted_effect(rt, cwd, false, effects);
                                    }
                                }
                            }
                            KeyCode::Esc => self.base_focus = BaseFocus::Sidebar,
                            _ => {}
                        }
                    } else {
                        self.handle_chat_pane_key(idx, key, effects);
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
                KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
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
                KeyCode::Esc if !self.multi_selected.is_empty() => {
                    self.multi_selected.clear();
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
                        let next_collapsed = !collapsed;
                        if next_collapsed {
                            self.clear_recent_created_in_section(&section_id);
                        }
                        self.smart_section_collapsed
                            .insert(section_id, next_collapsed);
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
                        Some(SidebarRow::CocoPinned) => {
                            self.open_coco(effects);
                        }
                        Some(SidebarRow::OlderStack { .. }) => {
                            self.older_expanded = !self.older_expanded;
                            self.rebuild_rows(None);
                        }
                        Some(SidebarRow::SmartSectionHeader {
                            section_id,
                            collapsed,
                            ..
                        }) => {
                            let next_collapsed = !collapsed;
                            if next_collapsed {
                                self.clear_recent_created_in_section(&section_id);
                            }
                            self.smart_section_collapsed
                                .insert(section_id, next_collapsed);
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
                            let is_shell = session_key.starts_with("shell:");
                            let is_live = self
                                .data
                                .sessions
                                .get(&session_key)
                                .is_some_and(|s| s.hosted_tmux_name.is_some());
                            let prefer_terminal = is_shell
                                || self
                                    .session_view_modes
                                    .get(&session_key)
                                    .copied()
                                    .unwrap_or(self.default_pane_mode)
                                    == PaneViewMode::Terminal;
                            if is_live || !prefer_terminal {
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

    fn handle_coco_key(&mut self, key: KeyEvent, effects: &mut Vec<Effect>) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match self.coco.chat_focus {
            ChatFocus::Composer => match key.code {
                KeyCode::Esc => {
                    self.coco.chat_focus = ChatFocus::Transcript;
                }
                KeyCode::Char('c') if ctrl && self.coco.summary.working => {
                    effects.push(Effect::CancelCocoTurn);
                }
                KeyCode::Enter if shift || alt => {
                    self.coco.draft.insert_char('\n');
                }
                KeyCode::Char('j') if ctrl => {
                    self.coco.draft.insert_char('\n');
                }
                KeyCode::Enter => {
                    let msg = self.coco.draft.text.trim().to_string();
                    if !msg.is_empty() && !self.coco.summary.working {
                        self.coco.draft.text.clear();
                        self.coco.draft.cursor_byte = 0;
                        self.coco.pending_user_text = Some(msg.clone());
                        self.coco.summary.working = true;
                        self.coco.error = None;
                        self.coco.stick_bottom = true;
                        self.coco.scroll_offset = usize::MAX;
                        if !self.is_demo {
                            effects.push(Effect::SendCocoMessage { text: msg });
                        } else {
                            self.coco.summary.working = false;
                            self.coco
                                .messages
                                .push(ConversationMessage::text_only("user", msg, None));
                            self.coco.pending_user_text = None;
                        }
                    }
                }
                KeyCode::Backspace => {
                    self.coco.draft.backspace();
                }
                KeyCode::Delete => {
                    self.coco.draft.delete();
                }
                KeyCode::Left => {
                    self.coco.draft.move_left();
                }
                KeyCode::Right => {
                    self.coco.draft.move_right();
                }
                KeyCode::Home => {
                    self.coco.draft.cursor_byte = 0;
                }
                KeyCode::End => {
                    self.coco.draft.cursor_byte = self.coco.draft.text.len();
                }
                KeyCode::PageUp => {
                    self.coco.stick_bottom = false;
                    self.coco.scroll_offset = self.coco.scroll_offset.saturating_sub(8);
                }
                KeyCode::PageDown => {
                    let next = self.coco.scroll_offset.saturating_add(8);
                    if next >= self.coco.max_scroll {
                        self.coco.scroll_offset = self.coco.max_scroll;
                        self.coco.stick_bottom = true;
                    } else {
                        self.coco.scroll_offset = next;
                    }
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    self.coco.draft.insert_char(c);
                }
                _ => {}
            },
            ChatFocus::Transcript => match key.code {
                KeyCode::Esc => {
                    self.base_focus = BaseFocus::Sidebar;
                }
                KeyCode::Char('i') | KeyCode::Enter => {
                    self.coco.chat_focus = ChatFocus::Composer;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.coco.stick_bottom = false;
                    self.coco.scroll_offset = self.coco.scroll_offset.saturating_sub(2);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    let next = self.coco.scroll_offset.saturating_add(2);
                    if next >= self.coco.max_scroll {
                        self.coco.scroll_offset = self.coco.max_scroll;
                        self.coco.stick_bottom = true;
                    } else {
                        self.coco.scroll_offset = next;
                    }
                }
                KeyCode::PageUp => {
                    self.coco.stick_bottom = false;
                    self.coco.scroll_offset = self.coco.scroll_offset.saturating_sub(10);
                }
                KeyCode::PageDown => {
                    let next = self.coco.scroll_offset.saturating_add(10);
                    if next >= self.coco.max_scroll {
                        self.coco.scroll_offset = self.coco.max_scroll;
                        self.coco.stick_bottom = true;
                    } else {
                        self.coco.scroll_offset = next;
                    }
                }
                KeyCode::Home => {
                    self.coco.stick_bottom = false;
                    self.coco.scroll_offset = 0;
                }
                KeyCode::End => {
                    self.coco.scroll_offset = self.coco.max_scroll;
                    self.coco.stick_bottom = true;
                }
                _ => {}
            },
        }
        self.dirty = true;
    }

    fn handle_chat_pane_key(&mut self, idx: usize, key: KeyEvent, effects: &mut Vec<Effect>) {
        let readonly = self.is_pane_external_readonly(idx);
        let Some((sk, mut focus, group_count)) = self.panes.get(idx).map(|p| {
            (
                p.session_key.clone(),
                p.chat_focus,
                p.chat_tool_groups.len(),
            )
        }) else {
            return;
        };
        if readonly && focus == ChatFocus::Composer {
            focus = ChatFocus::Transcript;
            if let Some(p) = self.panes.get_mut(idx) {
                p.chat_focus = ChatFocus::Transcript;
            }
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        let has_comp = self
            .composer_completion
            .as_ref()
            .is_some_and(|c| c.pane_idx == idx && !c.items.is_empty());

        if matches!(key.code, KeyCode::Char('o') | KeyCode::Char('O')) && ctrl {
            self.open_model_picker_for_pane(idx, effects);
            return;
        }

        let route_to_question = self.panes.get(idx).is_some_and(|p| {
            p.question_panel.is_active()
                && !p.question_panel.collapsed
                && focus != ChatFocus::Transcript
                && (p.question_panel.blocks_input() || p.question_panel.editing_custom)
        });
        if route_to_question {
            self.handle_question_panel_key(idx, key, effects);
            return;
        }

        match focus {
            ChatFocus::Composer => match key.code {
                KeyCode::Esc => {
                    if let Some(comp) = self.composer_completion.take() {
                        if let Some(d) = self.chat_drafts.get(&comp.session_key) {
                            let s0 = comp.token_start.min(d.text.len());
                            let s1 = comp.token_end.min(d.text.len());
                            if s0 <= s1
                                && d.text.is_char_boundary(s0)
                                && d.text.is_char_boundary(s1)
                            {
                                self.composer_completion_dismissed =
                                    Some(d.text[s0..s1].to_string());
                            }
                        }
                    } else if let Some(p) = self.panes.get_mut(idx) {
                        p.chat_focus = ChatFocus::Transcript;
                        p.chat_selected_tool_group = None;
                    }
                }
                KeyCode::Enter => {
                    if has_comp && !shift && !alt {
                        self.accept_composer_completion(idx, None);
                    } else if shift || alt {
                        let draft = self.chat_drafts.entry(sk).or_default();
                        draft.insert_char('\n');
                        draft.history_idx = None;
                        self.composer_completion = None;
                    } else {
                        self.composer_completion = None;
                        self.send_chat_message(idx, effects);
                    }
                }
                KeyCode::Char('j') | KeyCode::Char('J') if ctrl => {
                    let draft = self.chat_drafts.entry(sk).or_default();
                    draft.insert_char('\n');
                    draft.history_idx = None;
                }
                KeyCode::Char('c') | KeyCode::Char('C') if ctrl => {
                    self.interrupt_chat_session(idx, effects);
                }
                KeyCode::Char('a') | KeyCode::Char('A') if ctrl => {
                    self.chat_drafts.entry(sk).or_default().move_line_start();
                }
                KeyCode::Char('e') | KeyCode::Char('E') if ctrl => {
                    self.chat_drafts.entry(sk).or_default().move_line_end();
                }
                KeyCode::Home => {
                    self.chat_drafts.entry(sk).or_default().move_line_start();
                }
                KeyCode::End => {
                    self.chat_drafts.entry(sk).or_default().move_line_end();
                }
                KeyCode::Char('u') | KeyCode::Char('U') if ctrl => {
                    let draft = self.chat_drafts.entry(sk).or_default();
                    draft.kill_to_line_start();
                    draft.history_idx = None;
                }
                KeyCode::Char('k') | KeyCode::Char('K') if ctrl => {
                    let draft = self.chat_drafts.entry(sk).or_default();
                    draft.kill_to_line_end();
                    draft.history_idx = None;
                }
                KeyCode::Char('w') | KeyCode::Char('W') if ctrl => {
                    let draft = self.chat_drafts.entry(sk).or_default();
                    draft.delete_word_back();
                    draft.history_idx = None;
                }
                KeyCode::Backspace => {
                    let draft = self.chat_drafts.entry(sk).or_default();
                    draft.backspace();
                    draft.history_idx = None;
                    self.refresh_composer_completion(idx, effects);
                }
                KeyCode::Delete => {
                    let draft = self.chat_drafts.entry(sk).or_default();
                    draft.delete();
                    draft.history_idx = None;
                    self.refresh_composer_completion(idx, effects);
                }
                KeyCode::Left => {
                    self.chat_drafts.entry(sk).or_default().move_left();
                }
                KeyCode::Right => {
                    self.chat_drafts.entry(sk).or_default().move_right();
                }
                KeyCode::Up | KeyCode::Down if has_comp => {
                    if let Some(comp) = self.composer_completion.as_mut() {
                        comp.move_selection(key.code == KeyCode::Up);
                    }
                }
                KeyCode::Up => {
                    let prompts: Vec<String> = self
                        .conversations
                        .get(&sk)
                        .map(|msgs| {
                            msgs.iter()
                                .filter(|m| crate::ui::pane::is_human_user_prompt(&m.role, &m.text))
                                .map(|m| m.text.clone())
                                .collect()
                        })
                        .unwrap_or_default();
                    let draft = self.chat_drafts.entry(sk).or_default();
                    if !prompts.is_empty()
                        && ((draft.images.is_empty() && draft.text.is_empty())
                            || draft.history_idx.is_some())
                    {
                        let next_idx = match draft.history_idx {
                            None => prompts.len().saturating_sub(1),
                            Some(cur) => cur.saturating_sub(1),
                        };
                        draft.set_text_end(prompts[next_idx].clone());
                        draft.history_idx = Some(next_idx);
                    }
                }
                KeyCode::Down => {
                    let prompts: Vec<String> = self
                        .conversations
                        .get(&sk)
                        .map(|msgs| {
                            msgs.iter()
                                .filter(|m| crate::ui::pane::is_human_user_prompt(&m.role, &m.text))
                                .map(|m| m.text.clone())
                                .collect()
                        })
                        .unwrap_or_default();
                    let draft = self.chat_drafts.entry(sk).or_default();
                    if let Some(cur) = draft.history_idx {
                        if cur + 1 < prompts.len() {
                            let next_idx = cur + 1;
                            draft.set_text_end(prompts[next_idx].clone());
                            draft.history_idx = Some(next_idx);
                        } else {
                            draft.clear();
                        }
                    }
                }
                KeyCode::Tab => {
                    if has_comp {
                        self.accept_composer_completion(idx, None);
                        return;
                    }
                    if group_count > 0 {
                        if let Some(p) = self.panes.get_mut(idx) {
                            let target = group_count - 1;
                            p.chat_focus = ChatFocus::Transcript;
                            p.chat_selected_tool_group = Some(target);
                            if let Some(g) = p.chat_tool_groups.get(target) {
                                p.detail_stick_bottom = false;
                                p.detail_offset = g.line_start.saturating_sub(2);
                            }
                        }
                    }
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    let draft = self.chat_drafts.entry(sk).or_default();
                    draft.insert_char(c);
                    draft.history_idx = None;
                    self.refresh_composer_completion(idx, effects);
                }
                _ => {}
            },
            ChatFocus::Transcript => match key.code {
                KeyCode::Esc => {
                    if let Some(p) = self.panes.get_mut(idx) {
                        p.chat_selected_tool_group = None;
                        p.chat_selected_turn_fold = None;
                    }
                    self.base_focus = BaseFocus::Sidebar;
                }
                KeyCode::Char('i') | KeyCode::Char('a') if !readonly => {
                    if let Some(p) = self.panes.get_mut(idx) {
                        p.chat_focus = ChatFocus::Composer;
                        p.chat_selected_tool_group = None;
                        p.chat_selected_turn_fold = None;
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    let view_h = self
                        .hits
                        .pane_rects
                        .get(idx)
                        .map_or(0, |r| r.height as usize);
                    if let Some(p) = self.panes.get_mut(idx) {
                        let max_scroll = p.preview_total_lines.saturating_sub(view_h);
                        if max_scroll > 0 && p.detail_offset > 0 {
                            p.detail_stick_bottom = false;
                            p.detail_offset = p.detail_offset.saturating_sub(2);
                        }
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    let view_h = self
                        .hits
                        .pane_rects
                        .get(idx)
                        .map_or(0, |r| r.height as usize);
                    if let Some(p) = self.panes.get_mut(idx) {
                        let max_scroll = p.preview_total_lines.saturating_sub(view_h);
                        p.detail_offset = p.detail_offset.saturating_add(2);
                        if p.detail_offset >= max_scroll {
                            p.detail_offset = max_scroll;
                            p.detail_stick_bottom = true;
                        }
                    }
                }
                KeyCode::Char('g') | KeyCode::Home => {
                    let view_h = self
                        .hits
                        .pane_rects
                        .get(idx)
                        .map_or(0, |r| r.height as usize);
                    if let Some(p) = self.panes.get_mut(idx) {
                        let max_scroll = p.preview_total_lines.saturating_sub(view_h);
                        if max_scroll > 0 {
                            p.detail_stick_bottom = false;
                            p.detail_offset = 0;
                        }
                    }
                }
                KeyCode::Char('G') | KeyCode::End => {
                    let view_h = self
                        .hits
                        .pane_rects
                        .get(idx)
                        .map_or(0, |r| r.height as usize);
                    if let Some(p) = self.panes.get_mut(idx) {
                        let max_scroll = p.preview_total_lines.saturating_sub(view_h);
                        p.detail_stick_bottom = true;
                        p.detail_offset = max_scroll;
                    }
                }
                KeyCode::Tab | KeyCode::BackTab => {
                    let forward = matches!(key.code, KeyCode::Tab);
                    if let Some(p) = self.panes.get_mut(idx) {
                        #[derive(Clone, Copy, PartialEq, Eq)]
                        enum Target {
                            Fold(usize),
                            Tool(usize),
                        }
                        let mut targets: Vec<(usize, Target)> = p
                            .chat_turn_folds
                            .iter()
                            .enumerate()
                            .map(|(i, f)| (f.line_start, Target::Fold(i)))
                            .chain(
                                p.chat_tool_groups
                                    .iter()
                                    .enumerate()
                                    .map(|(i, g)| (g.line_start, Target::Tool(i))),
                            )
                            .collect();
                        if !targets.is_empty() {
                            targets.sort_by_key(|(line, _)| *line);
                            let cur = p
                                .chat_selected_turn_fold
                                .map(Target::Fold)
                                .or_else(|| p.chat_selected_tool_group.map(Target::Tool));
                            let next_pos =
                                match cur.and_then(|c| targets.iter().position(|(_, t)| *t == c)) {
                                    Some(pos) if forward => (pos + 1) % targets.len(),
                                    Some(0) => targets.len() - 1,
                                    Some(pos) => pos - 1,
                                    None if forward => 0,
                                    None => targets.len() - 1,
                                };
                            let (line_start, chosen) = targets[next_pos];
                            match chosen {
                                Target::Fold(fi) => {
                                    p.chat_selected_turn_fold = Some(fi);
                                    p.chat_selected_tool_group = None;
                                }
                                Target::Tool(gi) => {
                                    p.chat_selected_tool_group = Some(gi);
                                    p.chat_selected_turn_fold = None;
                                }
                            }
                            p.detail_stick_bottom = false;
                            p.detail_offset = line_start.saturating_sub(2);
                        }
                    }
                }
                KeyCode::Enter | KeyCode::Char(' ') => {
                    if let Some(p) = self.panes.get_mut(idx) {
                        if let Some(fi) = p.chat_selected_turn_fold {
                            if let Some(f) = p.chat_turn_folds.get(fi) {
                                let tk = f.turn_key;
                                let is_bottom = f.is_bottom;
                                if p.chat_expanded_turns.contains(&tk) {
                                    p.chat_expanded_turns.remove(&tk);
                                    if is_bottom {
                                        p.chat_selected_turn_fold = p
                                            .chat_turn_folds
                                            .iter()
                                            .position(|tf| tf.turn_key == tk && !tf.is_bottom);
                                    }
                                } else {
                                    p.chat_expanded_turns.insert(tk);
                                    p.detail_stick_bottom = false;
                                }
                                return;
                            }
                        }
                    }
                    let tools = self.panes.get(idx).and_then(|p| {
                        let gi = p.chat_selected_tool_group?;
                        p.chat_tool_groups.get(gi).map(|g| g.tools.clone())
                    });
                    if let Some(tools) = tools {
                        if !tools.is_empty() {
                            self.push_modal(Modal::ToolActivity {
                                tools,
                                cursor: 0,
                                selected_idx: None,
                                detail_scroll: 0,
                                max_detail_scroll: 0,
                            });
                            return;
                        }
                    }
                    if !readonly {
                        if let Some(p) = self.panes.get_mut(idx) {
                            p.chat_focus = ChatFocus::Composer;
                            p.chat_selected_tool_group = None;
                            p.chat_selected_turn_fold = None;
                        }
                    }
                }
                _ => {}
            },
        }
    }

    fn handle_question_panel_key(&mut self, idx: usize, key: KeyEvent, effects: &mut Vec<Effect>) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let Some(p) = self.panes.get_mut(idx) else {
            return;
        };
        let panel = &mut p.question_panel;
        if !panel.is_active() {
            return;
        }
        if panel.editing_custom {
            match key.code {
                KeyCode::Esc => {
                    panel.editing_custom = false;
                }
                KeyCode::Tab => panel.next_step(),
                KeyCode::BackTab => panel.prev_step(),
                KeyCode::Enter if ctrl => {
                    self.submit_chat_question(idx, effects);
                }
                KeyCode::Enter => {
                    if panel.active_idx + 1 < panel.prompts.len() {
                        panel.next_step();
                    } else if panel.can_submit() {
                        self.submit_chat_question(idx, effects);
                    } else {
                        panel.editing_custom = false;
                    }
                }
                KeyCode::Backspace => panel.backspace_custom(),
                KeyCode::Char(c) if !ctrl && !alt => panel.insert_custom_char(c),
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Esc => {
                panel.collapsed = true;
                panel.editing_custom = false;
            }
            KeyCode::Up => panel.move_option_cursor(-1),
            KeyCode::Down => panel.move_option_cursor(1),
            KeyCode::Left | KeyCode::BackTab => panel.prev_step(),
            KeyCode::Right | KeyCode::Tab => panel.next_step(),
            KeyCode::Enter if ctrl => {
                self.submit_chat_question(idx, effects);
            }
            KeyCode::Char(c @ '1'..='9') if !ctrl && !alt => {
                let opt_idx = (c as usize) - ('1' as usize);
                let q_idx = panel.active_idx;
                let opt_id = panel
                    .prompts
                    .get(q_idx)
                    .and_then(|q| q.options.get(opt_idx))
                    .map(|o| o.id.clone());
                if let Some(oid) = opt_id {
                    panel.select_option(q_idx, &oid);
                }
            }
            KeyCode::Char(' ') if !ctrl && !alt => {
                let q_idx = panel.active_idx;
                let cursor = panel.option_cursor;
                let action = panel
                    .prompts
                    .get(q_idx)
                    .map(|q| q.options.get(cursor).map(|opt| opt.id.clone()));
                match action {
                    Some(Some(oid)) => panel.select_option(q_idx, &oid),
                    Some(None) if panel.active_prompt().is_some_and(|q| q.allow_custom) => {
                        panel.editing_custom = true;
                    }
                    _ => {}
                }
            }
            KeyCode::Enter => {
                let q_idx = panel.active_idx;
                let cursor = panel.option_cursor;
                let meta = panel.prompts.get(q_idx).map(|q| {
                    (
                        q.multi_select,
                        q.allow_custom,
                        q.options.len(),
                        q.options.get(cursor).map(|o| o.id.clone()),
                        panel
                            .selected_options
                            .get(&q.question_id)
                            .is_some_and(|v| !v.is_empty()),
                    )
                });
                let Some((multi, allow_custom, opt_len, opt_id, has_selected)) = meta else {
                    return;
                };
                if cursor == opt_len && allow_custom {
                    panel.editing_custom = true;
                    return;
                }
                if let Some(oid) = opt_id {
                    if !multi {
                        panel.select_option(q_idx, &oid);
                    } else if !has_selected {
                        panel.select_option(q_idx, &oid);
                        return;
                    }
                }
                if q_idx + 1 < panel.prompts.len() {
                    panel.next_step();
                } else if panel.can_submit() {
                    self.submit_chat_question(idx, effects);
                }
            }
            _ => {}
        }
    }
}
