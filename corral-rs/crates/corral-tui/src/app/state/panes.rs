use super::*;

impl OpenPane {
    pub fn is_terminal_view(&self) -> bool {
        self.tmux_name.is_some()
            && (self.session_key.starts_with("shell:") || self.view_mode == PaneViewMode::Terminal)
    }

    pub fn is_chat_view(&self) -> bool {
        !self.session_key.starts_with("shell:")
            && self.view_mode == PaneViewMode::Chat
            && !self.pending_launch
            && self.startup_failure.is_none()
    }
}

impl AppState {
    pub(super) fn collect_missing_pane_effects(&mut self, effects: &mut Vec<Effect>) {
        if self.is_demo {
            return;
        }
        for dead_shell in self.pending_kill_shells.drain(..) {
            effects.push(Effect::KillTmuxSession(dead_shell));
        }
        for old_tname in self.pending_release_views.drain(..) {
            if !self
                .panes
                .iter()
                .any(|p| p.tmux_name.as_deref() == Some(old_tname.as_str()))
            {
                effects.push(Effect::ReleaseHostView(old_tname));
            }
        }
        for (rt, sid) in Vec::<(String, String)>::new() {
            let _ = (rt, sid);
        }
        if !self.read_only {
            if let Some((project_cwd, focus_key)) = self.pending_focus_meta.take() {
                effects.push(Effect::SetFocusMeta {
                    project_cwd,
                    focus_key,
                });
            }
            for removed_key in self.pending_remove_from_group.drain(..) {
                effects.push(Effect::RemoveFromSplitGroup(removed_key));
            }
            if self.pending_sync_split_group {
                self.pending_sync_split_group = false;
                let member_keys: Vec<String> = self
                    .panes
                    .iter()
                    .map(|p| p.session_key.clone())
                    .filter(|k| !k.starts_with("shell:"))
                    .collect();
                if member_keys.len() >= 2 {
                    let project_cwd = member_keys
                        .first()
                        .and_then(|k| self.data.sessions.get(k))
                        .map(|s| s.cwd.clone())
                        .unwrap_or_default();
                    let focus_key = self
                        .panes
                        .get(self.active_pane_idx)
                        .map(|p| p.session_key.clone())
                        .filter(|k| !k.starts_with("shell:"));
                    effects.push(Effect::SyncSplitGroup {
                        member_keys,
                        project_cwd,
                        focus_key,
                    });
                }
            }
        } else {
            self.pending_focus_meta = None;
            self.pending_sync_split_group = false;
            self.pending_remove_from_group.clear();
        }
        self.flush_visible_read_acks();
        for (rt, sid) in self.pending_mark_read.drain(..) {
            effects.push(Effect::MarkSessionRead {
                runtime: rt,
                session_id: sid,
            });
        }
        for pane in &mut self.panes {
            let key = &pane.session_key;
            if key.starts_with("shell:") || pane.pending_launch || self.pending_convs.contains(key)
            {
                continue;
            }
            if let Some(session) = self.data.sessions.get(key).cloned() {
                let desired = SessionConvStamp::from_session(&session);
                let needs_load = !self.conversations.contains_key(key)
                    || self.conv_stamps.get(key) != Some(&desired);
                if needs_load {
                    self.pending_convs.insert(key.clone());
                    effects.push(Effect::LoadConversation(session));
                }
            }
        }
    }

    pub fn cancel_prompt_locate_on_pane(&mut self, idx: usize) {
        if let Some(p) = self.panes.get_mut(idx) {
            if let Some(flag) = p.prompt_cancel.take() {
                flag.store(true, Ordering::Relaxed);
            }
            p.hud_locating = None;
        }
    }

    pub fn try_restore_startup_layout(&mut self) -> bool {
        let focus = self.data.last_focus_key.clone();
        if !focus.is_empty() && self.lookup_session(&focus).is_some_and(|s| s.live) {
            self.open_session_or_group(&focus, false);
            return !self.panes.is_empty();
        }
        let last_proj = self
            .data
            .last_project
            .trim()
            .trim_end_matches('/')
            .to_string();
        if !last_proj.is_empty() {
            let candidate = self.data.groups.iter().find_map(|g| {
                g.members.iter().find(|mk| {
                    self.lookup_session(mk)
                        .is_some_and(|s| s.live && s.cwd.trim().trim_end_matches('/') == last_proj)
                })
            });
            if let Some(k) = candidate.cloned() {
                self.open_session_or_group(&k, false);
                return !self.panes.is_empty();
            }
        }
        false
    }

    /// Marks ALL visible panes in the right split grid read ONLY when `window_focused`
    /// is true AND each pane's visible content (live VT frame or loaded conversation) is ready.
    pub fn flush_visible_read_acks(&mut self) {
        if !self.window_focused || self.is_demo {
            return;
        }
        let mut to_ack: Vec<String> = Vec::new();
        for pane in &self.panes {
            let sk = &pane.session_key;
            if sk.starts_with("shell:") || pane.pending_launch {
                continue;
            }
            let ready = if pane.is_terminal_view() {
                pane.live_content_ready
            } else {
                self.conversations.contains_key(sk)
            };
            if ready
                && self
                    .data
                    .sessions
                    .get(sk)
                    .is_some_and(|s| s.dot == AttentionDot::Unread)
            {
                to_ack.push(sk.clone());
            }
        }
        for key in to_ack {
            self.queue_mark_read_for_key(&key);
        }
    }

    /// Invalidates cached pane sizes so the next post-render pass resyncs all live panes.
    pub fn invalidate_pane_sizes(&mut self) {
        for p in &mut self.panes {
            p.synced_size = None;
        }
    }

    /// Called AFTER `render()` computes exact `hits.pane_rects`: resizes and captures any live
    /// pane whose rendered `(width, height)` changed (first mount, sidebar toggle/drag, window resize).
    pub fn collect_pane_size_sync_effects(&mut self) -> Vec<Effect> {
        let mut effects = Vec::new();
        if self.is_demo {
            return effects;
        }
        for (i, pane) in self.panes.iter_mut().enumerate() {
            let Some(ref tname) = pane.tmux_name else {
                continue;
            };
            if tname == "__demo_live__" {
                continue;
            }
            let Some(rect) = self.hits.pane_rects.get(i) else {
                continue;
            };
            if rect.width < 10 || rect.height < 4 {
                continue;
            }
            let target = (rect.width, rect.height);
            if pane.synced_size != Some(target) {
                pane.synced_size = Some(target);
                pane.vt.resize(rect.width as usize, rect.height as usize);
                effects.push(Effect::SyncLivePaneSize {
                    tmux_name: tname.clone(),
                    width: rect.width,
                    height: rect.height,
                    history_offset: pane.history_offset,
                });
            }
        }
        effects
    }

    pub(super) fn group_members_for_session(&self, key: &str) -> Option<Vec<String>> {
        self.data.groups.iter().find_map(|g| {
            if g.members.iter().any(|m| m == key) {
                let present: Vec<String> = g
                    .members
                    .iter()
                    .filter(|m| self.data.sessions.contains_key(m.as_str()))
                    .cloned()
                    .collect();
                if present.len() >= 2 {
                    return Some(present);
                }
            }
            None
        })
    }

    /// Opens a session; if it belongs to a split group, keeps/opens the entire group
    /// and focuses that member's pane so the sidebar projects the full split-group highlight.
    pub fn open_session_or_group(&mut self, key: &str, focus_live: bool) {
        if let Some(members) = self.group_members_for_session(key) {
            self.open_group_panes_focus(&members, Some(key), focus_live);
        } else {
            self.open_single_pane(key, focus_live);
        }
    }

    pub(super) fn make_open_pane(&self, key: &str, tmux_name: Option<String>) -> OpenPane {
        let mut vt = VtScreen::new(90, 28);
        let mut synced_size = None;
        let is_demo_live = tmux_name.as_deref() == Some("__demo_live__");
        if is_demo_live {
            if let Some(ref raw) = self.demo_ansi {
                vt.load_full_capture(raw);
            }
            synced_size = Some((90, 28));
        }
        let is_shell = key.starts_with("shell:");
        let is_external_live = tmux_name.is_none()
            && self
                .lookup_session(key)
                .is_some_and(|s| s.live && s.hosted_tmux_name.is_none());
        let view_mode = if is_shell {
            PaneViewMode::Terminal
        } else if is_external_live {
            PaneViewMode::Chat
        } else if let Some(&saved) = self.session_view_modes.get(key) {
            if saved == PaneViewMode::Terminal && tmux_name.is_none() {
                PaneViewMode::Chat
            } else {
                saved
            }
        } else if self.default_pane_mode == PaneViewMode::Terminal && tmux_name.is_some() {
            PaneViewMode::Terminal
        } else {
            PaneViewMode::Chat
        };
        OpenPane {
            session_key: key.to_string(),
            tmux_name,
            view_mode,
            chat_focus: ChatFocus::Composer,
            chat_selected_tool_group: None,
            chat_tool_groups: Vec::new(),
            chat_turn_folds: Vec::new(),
            chat_image_blocks: Vec::new(),
            chat_expanded_turns: HashSet::new(),
            chat_selected_turn_fold: None,
            chat_cache_image_gen: 0,
            chat_sending: false,
            chat_streaming_text: String::new(),
            chat_stream_anchor_prompt: None,
            chat_stream_base_assistant_count: 0,
            chat_working_status: None,
            question_panel: crate::app::question::QuestionPanelState::default(),
            vt,
            synced_size,
            size_heal: crate::app::state::PaneSizeHeal::default(),
            rendered_plain_lines: Vec::new(),
            pane_state: PaneState::default(),
            history_offset: 0,
            last_snapshot_gen: 0,
            detail_offset: 0,
            detail_stick_bottom: true,
            preview_prompt_anchors: Vec::new(),
            preview_total_lines: 0,
            preview_cache_width: 0,
            preview_cache_msg_count: 0,
            preview_cache_gen: 0,
            preview_cache_dark: self.palette.is_dark,
            chat_cache_show_activity: self.show_agent_activity,
            chat_cache_selected_tool: None,
            chat_cache_auto_collapse: self.auto_collapse_completed_turns,
            chat_cache_expanded_sig: 0,
            chat_cache_selected_fold: None,
            chat_cache_is_working: false,
            chat_cache_is_tool_working: false,
            chat_cache_optimistic_sig: 0,
            chat_cache_streaming_hash: 0,
            preview_cached_lines: Vec::new(),
            hud_expanded: view_mode != PaneViewMode::Chat,
            hud_scroll: 0,
            hud_locating: None,
            hud_locate_error: None,
            prompt_cancel: None,
            live_content_ready: is_demo_live,
            pending_launch: false,
            pending_runtime: None,
            startup_failure: None,
            restarting: false,
        }
    }

    pub(super) fn queue_mark_read_for_key(&mut self, key: &str) {
        if let Some(s) = self.data.sessions.get_mut(key) {
            if s.dot == AttentionDot::Unread {
                s.dot = AttentionDot::None;
            }
            self.pending_mark_read
                .push((s.runtime.clone(), s.id.clone()));
        }
    }

    pub fn open_single_pane(&mut self, key: &str, focus_live: bool) {
        self.coco.active = false;
        let Some(s) = self.lookup_session(key) else {
            return;
        };
        let tmux_name = s.hosted_tmux_name.clone();
        let cwd = s.cwd.clone();
        let reuse_existing = self.panes.len() == 1
            && self.panes[0].session_key == key
            && !self.panes[0].pending_launch
            && self.panes[0].startup_failure.is_none();
        if reuse_existing {
            if self.panes[0].tmux_name != tmux_name {
                if let Some(ref old_t) = self.panes[0].tmux_name {
                    self.pending_release_views.push(old_t.clone());
                }
                self.panes[0].tmux_name = tmux_name.clone();
                self.panes[0].synced_size = None;
                self.panes[0].live_content_ready = tmux_name.as_deref() == Some("__demo_live__");
                if tmux_name.is_none() && !key.starts_with("shell:") {
                    self.panes[0].view_mode = PaneViewMode::Chat;
                }
            }
        } else {
            for old in &mut self.panes {
                if let Some(flag) = old.prompt_cancel.take() {
                    flag.store(true, Ordering::Relaxed);
                }
                if let Some(ref t) = old.tmux_name {
                    if Some(t) != tmux_name.as_ref() {
                        self.pending_release_views.push(t.clone());
                    }
                }
            }
            self.panes = vec![self.make_open_pane(key, tmux_name.clone())];
        }
        self.active_pane_idx = 0;
        self.selection = None;
        if !key.starts_with("shell:") {
            self.pending_focus_meta = Some((cwd, key.to_string()));
        }
        self.flush_visible_read_acks();
        if focus_live && tmux_name.is_some() {
            self.base_focus = BaseFocus::Pane(0);
        }
    }

    pub fn open_group_panes(&mut self, member_keys: &[String]) {
        self.open_group_panes_focus(member_keys, None, false);
    }

    pub fn open_group_panes_focus(
        &mut self,
        member_keys: &[String],
        focus_key: Option<&str>,
        focus_live: bool,
    ) {
        self.coco.active = false;
        let target_keys: Vec<String> = member_keys
            .iter()
            .filter(|k| self.lookup_session(k).is_some())
            .take(MAX_PANES)
            .cloned()
            .collect();
        if target_keys.is_empty() {
            return;
        }
        let current_keys: Vec<&str> = self.panes.iter().map(|p| p.session_key.as_str()).collect();
        let same_group = current_keys.len() == target_keys.len()
            && current_keys
                .iter()
                .zip(target_keys.iter())
                .all(|(a, b)| *a == b.as_str());
        if !same_group {
            let mut old_by_key: HashMap<String, OpenPane> = HashMap::new();
            for mut old in self.panes.drain(..) {
                if !old.pending_launch && old.startup_failure.is_none() {
                    old_by_key.insert(old.session_key.clone(), old);
                } else {
                    if let Some(flag) = old.prompt_cancel.take() {
                        flag.store(true, Ordering::Relaxed);
                    }
                    if let Some(ref t) = old.tmux_name {
                        self.pending_release_views.push(t.clone());
                    }
                }
            }
            let mut new_panes = Vec::with_capacity(target_keys.len());
            for key in &target_keys {
                if let Some(s) = self.data.sessions.get(key) {
                    let tname = s.hosted_tmux_name.clone();
                    if let Some(mut reused) = old_by_key.remove(key) {
                        if reused.tmux_name != tname {
                            if let Some(ref old_t) = reused.tmux_name {
                                self.pending_release_views.push(old_t.clone());
                            }
                            reused.tmux_name = tname.clone();
                            reused.synced_size = None;
                            reused.live_content_ready = tname.as_deref() == Some("__demo_live__");
                            if tname.is_none() && !key.starts_with("shell:") {
                                reused.view_mode = PaneViewMode::Chat;
                            }
                        }
                        new_panes.push(reused);
                    } else {
                        new_panes.push(self.make_open_pane(key, tname));
                    }
                }
            }
            for (_, mut old) in old_by_key {
                if let Some(flag) = old.prompt_cancel.take() {
                    flag.store(true, Ordering::Relaxed);
                }
                if let Some(ref t) = old.tmux_name {
                    if !new_panes
                        .iter()
                        .any(|np| np.tmux_name.as_deref() == Some(t.as_str()))
                    {
                        self.pending_release_views.push(t.clone());
                    }
                }
            }
            self.panes = new_panes;
        }
        let active_idx = focus_key
            .and_then(|fk| self.panes.iter().position(|p| p.session_key == fk))
            .unwrap_or(0);
        self.active_pane_idx = active_idx;
        self.selection = None;
        if let Some(active_pane) = self.panes.get(active_idx) {
            let is_live = active_pane.tmux_name.is_some();
            let sk = active_pane.session_key.clone();
            if !sk.starts_with("shell:") {
                let cwd = self
                    .data
                    .sessions
                    .get(&sk)
                    .map(|s| s.cwd.clone())
                    .unwrap_or_default();
                self.pending_focus_meta = Some((cwd, sk));
            }
            if is_live && focus_live {
                self.base_focus = BaseFocus::Pane(active_idx);
            }
        }
        self.flush_visible_read_acks();
    }

    pub fn add_split_pane(&mut self, key: &str) {
        if self.panes.len() >= MAX_PANES || self.panes.iter().any(|p| p.session_key == key) {
            return;
        }
        if let Some(s) = self.data.sessions.get(key) {
            let tmux_name = s.hosted_tmux_name.clone();
            let cwd = s.cwd.clone();
            self.panes.push(self.make_open_pane(key, tmux_name.clone()));
            self.active_pane_idx = self.panes.len() - 1;
            let non_shell_count = self
                .panes
                .iter()
                .filter(|p| !p.session_key.starts_with("shell:"))
                .count();
            if non_shell_count >= 2 && !key.starts_with("shell:") {
                self.pending_sync_split_group = true;
            }
            if !key.starts_with("shell:") {
                self.pending_focus_meta = Some((cwd, key.to_string()));
            }
            self.flush_visible_read_acks();
        }
    }

    pub fn open_pending_pane(&mut self, pending_key: &str, runtime: &str, as_split: bool) {
        let mut p = self.make_open_pane(pending_key, None);
        p.pending_launch = true;
        p.pending_runtime = Some(runtime.to_string());
        if as_split && self.panes.len() < MAX_PANES {
            self.panes.push(p);
            self.active_pane_idx = self.panes.len() - 1;
        } else {
            for old in &mut self.panes {
                if let Some(flag) = old.prompt_cancel.take() {
                    flag.store(true, Ordering::Relaxed);
                }
                if let Some(ref t) = old.tmux_name {
                    self.pending_release_views.push(t.clone());
                }
            }
            self.panes = vec![p];
            self.active_pane_idx = 0;
        }
        self.selection = None;
    }

    pub fn close_pane(&mut self, idx: usize) {
        if idx >= self.panes.len() {
            return;
        }
        let was_split = self.panes.len() >= 2;
        let removed = self.panes.remove(idx);
        let is_shell = removed.session_key.starts_with("shell:");
        if let Some(t) = removed.tmux_name {
            if is_shell {
                self.pending_kill_shells.push(t.clone());
                self.data.sessions.remove(&removed.session_key);
            }
            self.pending_release_views.push(t);
        }
        if was_split && !is_shell {
            self.pending_remove_from_group.push(removed.session_key);
        }
        self.selection = None;
        if self.panes.is_empty() {
            self.active_pane_idx = 0;
            self.base_focus = BaseFocus::Sidebar;
        } else {
            let next_active = if idx < self.active_pane_idx {
                self.active_pane_idx - 1
            } else if idx > self.active_pane_idx {
                self.active_pane_idx.min(self.panes.len() - 1)
            } else {
                idx.saturating_sub(1).min(self.panes.len() - 1)
            };
            self.active_pane_idx = next_active;
            if matches!(self.base_focus, BaseFocus::Pane(_)) {
                self.base_focus = BaseFocus::Pane(next_active);
            }
        }
    }

    pub fn extract_selected_text(&self) -> Option<String> {
        let sel = self.selection?;
        let pane = self.panes.get(sel.pane_idx)?;
        let live_plain = pane.is_terminal_view().then(|| pane.vt.plain_lines());
        let source_lines: &[String] = match live_plain.as_deref() {
            Some(v) => v,
            None => &pane.rendered_plain_lines,
        };
        let (r0, c0, r1, c1) = normalize_selection(sel.start, sel.end);
        let mut lines_out = Vec::new();
        for r in r0..=r1 {
            let Some(line) = source_lines.get(r as usize) else {
                continue;
            };
            let start_c = if r == r0 { c0 as usize } else { 0 };
            let end_c = if r == r1 {
                (c1 as usize) + 1
            } else {
                usize::MAX
            };
            lines_out.push(
                slice_by_display_cols(line, start_c, end_c)
                    .trim_end()
                    .to_string(),
            );
        }
        let joined = lines_out.join("\n");
        if joined.trim().is_empty() {
            None
        } else {
            Some(joined)
        }
    }

    pub fn is_pane_external_readonly(&self, idx: usize) -> bool {
        let Some(pane) = self.panes.get(idx) else {
            return false;
        };
        pane.tmux_name.is_none()
            && self
                .lookup_session(&pane.session_key)
                .is_some_and(|s| s.live && s.hosted_tmux_name.is_none())
    }

    pub fn set_pane_view_mode(
        &mut self,
        idx: usize,
        mode: PaneViewMode,
        effects: &mut Vec<Effect>,
    ) {
        let Some(pane) = self.panes.get(idx) else {
            return;
        };
        let sk = pane.session_key.clone();
        if sk.starts_with("shell:") {
            return;
        }
        if mode == PaneViewMode::Terminal && self.is_pane_external_readonly(idx) {
            self.status_toast = Some(self.lang.chat_external_readonly_hint().to_string());
            return;
        }
        if mode == PaneViewMode::Terminal
            && !self.panes.get(idx).is_some_and(|p| p.tmux_name.is_some())
            && corral_core::acp_mux::is_active_acp_key(&sk)
        {
            self.status_toast = Some(
                "Session is finishing a turn over ACP — wait for it to finish before opening Terminal"
                    .to_string(),
            );
            return;
        }
        self.session_view_modes.insert(sk.clone(), mode);
        match mode {
            PaneViewMode::Chat => {
                let has_override = self.hud_overrides.contains_key(&sk);
                if let Some(p) = self.panes.get_mut(idx) {
                    p.view_mode = PaneViewMode::Chat;
                    p.chat_focus = ChatFocus::Composer;
                    p.detail_stick_bottom = true;
                    if !has_override {
                        p.hud_expanded = false;
                    }
                }
                self.active_pane_idx = idx;
                self.base_focus = BaseFocus::Pane(idx);
                self.selection = None;
                if !self.is_demo {
                    effects.push(Effect::CheckConversationFreshness);
                    self.queue_session_model_refresh(&sk, false, effects);
                }
            }
            PaneViewMode::Terminal => {
                let has_tmux = self.panes.get(idx).is_some_and(|p| p.tmux_name.is_some());
                let has_override = self.hud_overrides.contains_key(&sk);
                if let Some(p) = self.panes.get_mut(idx) {
                    p.view_mode = PaneViewMode::Terminal;
                    p.synced_size = None;
                    if !has_override {
                        p.hud_expanded = true;
                    }
                }
                self.active_pane_idx = idx;
                self.base_focus = BaseFocus::Pane(idx);
                self.selection = None;
                if !has_tmux {
                    if let Some(session) = self.lookup_session(&sk).cloned() {
                        self.resume_session_effect(session, effects);
                    }
                }
            }
        }
    }

    pub fn send_chat_message(&mut self, idx: usize, effects: &mut Vec<Effect>) {
        if self.is_pane_external_readonly(idx) {
            self.status_toast = Some(self.lang.chat_external_readonly_hint().to_string());
            return;
        }
        if !self.panes.get(idx).is_some_and(OpenPane::is_chat_view) {
            return;
        }
        if self.try_execute_chat_slash_command(idx, effects) {
            return;
        }
        let Some(pane) = self.panes.get(idx) else {
            return;
        };
        if !pane.is_chat_view() || pane.chat_sending {
            return;
        }
        if pane.question_panel.blocks_input() && !pane.question_panel.submitting {
            let notice = self.lang.chat_question_blocked_hint().to_string();
            if let Some(p) = self.panes.get_mut(idx) {
                p.question_panel.mark_blocked_notice(notice.clone());
            }
            self.status_toast = Some(notice);
            return;
        }
        let sk = pane.session_key.clone();
        let tmux_name = pane.tmux_name.clone();
        let text = self
            .chat_drafts
            .get(&sk)
            .map(|d| {
                corral_core::chat_projection::normalize_chat_line_endings(&d.message()).into_owned()
            })
            .unwrap_or_default();
        if text.is_empty() {
            return;
        }
        let Some(session) = self.lookup_session(&sk).cloned() else {
            return;
        };
        if let Some(draft) = self.chat_drafts.get_mut(&sk) {
            draft.clear();
        }
        let now_ts = now_epoch();
        let hhmm = chrono::Local::now().format("%H:%M").to_string();
        let optimistic = ConversationMessage {
            role: "user".to_string(),
            text: text.clone(),
            timestamp: Some(hhmm.clone()),
            ts_epoch: Some(now_ts),
            tools: Vec::new(),
            ..Default::default()
        };
        if self.is_demo {
            let entry = self.conversations.entry(sk.clone()).or_default();
            entry.push(optimistic);
            entry.push(ConversationMessage {
                role: "assistant".to_string(),
                text: format!(
                    "Demo chat reply received: `{}`

Switch to **>_ TUI** anytime from the pane footer or `^t` Actions.",
                    super::split_pasted_images(&text)
                        .1
                        .lines()
                        .next()
                        .unwrap_or("")
                ),
                timestamp: Some(hhmm),
                ts_epoch: Some(now_ts + 1.0),
                tools: Vec::new(),
                ..Default::default()
            });
            *self.conv_generations.entry(sk.clone()).or_insert(0) += 1;
            self.hud_prompt_cache.remove(&sk);
            if let Some(p) = self.panes.get_mut(idx) {
                p.detail_stick_bottom = true;
            }
            return;
        }
        let is_actively_working = session.live
            && (session.dot == AttentionDot::Working
                || self.panes.get(idx).is_some_and(|p| {
                    p.chat_working_status.is_some()
                        || !p.chat_streaming_text.is_empty()
                        || p.chat_stream_anchor_prompt.is_some()
                }));
        let attention_hint = if session.live && session.dot == AttentionDot::Waiting {
            Some("waiting".to_string())
        } else if is_actively_working {
            Some("working".to_string())
        } else {
            None
        };
        let baseline_known = self.conversations.contains_key(&sk);
        let (after_msg_count, after_user_count, base_asst, anchor_turn_id, transcript_mid_turn) =
            self.conversations
                .get(&sk)
                .map_or((0, 0, 0, None, false), |ms| {
                    let users = ms.iter().filter(|m| m.role == "user").count();
                    let assts = ms
                        .iter()
                        .filter(|m| m.role != "user" && !m.text.trim().is_empty())
                        .count();
                    let last = ms.last();
                    let anchor_tid = last.and_then(|m| m.turn_id);
                    let mid_turn = session.live
                        && last.is_some_and(|m| {
                            m.role == "user" || m.tools.iter().any(|t| t.status == "running")
                        });
                    (ms.len(), users, assts, anchor_tid, mid_turn)
                });
        let has_prior_unconfirmed = !self.optimistic_msgs_for(&sk).is_empty();
        let sent_while_working =
            is_actively_working || has_prior_unconfirmed || transcript_mid_turn;
        let opt_id = self.push_optimistic_message(
            &sk,
            optimistic,
            after_user_count,
            after_msg_count,
            anchor_turn_id,
            sent_while_working,
            baseline_known,
        );
        if let Some(p) = self.panes.get_mut(idx) {
            p.chat_streaming_text.clear();
            p.chat_stream_anchor_prompt = Some(text.clone());
            p.chat_stream_base_assistant_count = base_asst;
            p.chat_working_status = None;
            p.chat_sending = true;
            p.detail_stick_bottom = true;
        }
        self.chat_fast_poll_until =
            Some(std::time::Instant::now() + std::time::Duration::from_secs(30));
        let (width, height) = self.default_pane_size();
        effects.push(Effect::SendChatMessage {
            session,
            tmux_name,
            opt_id,
            text,
            attention_hint,
            width,
            height,
        });
    }

    pub fn submit_chat_question(&mut self, idx: usize, effects: &mut Vec<Effect>) {
        let Some((sk, tmux_name, request_id, answers)) = self.panes.get(idx).and_then(|p| {
            if !p.question_panel.can_submit() {
                return None;
            }
            let req = p.question_panel.request_id()?.to_string();
            Some((
                p.session_key.clone(),
                p.tmux_name.clone(),
                req,
                p.question_panel.build_answers(),
            ))
        }) else {
            return;
        };
        let Some(session) = self.lookup_session(&sk).cloned() else {
            return;
        };
        if !crate::app::question::QuestionPanelState::can_answer_runtime(&session.runtime) {
            let msg = self.lang.chat_question_open_tui_hint().to_string();
            if let Some(p) = self.panes.get_mut(idx) {
                p.question_panel.status_notice = Some(msg.clone());
            }
            self.status_toast = Some(msg);
            return;
        }
        if self.is_demo {
            let sent_msg = self.lang.chat_question_sent().to_string();
            if let Some(p) = self.panes.get_mut(idx) {
                p.question_panel.clear();
            }
            self.status_toast = Some(sent_msg);
            return;
        }
        if let Some(p) = self.panes.get_mut(idx) {
            p.question_panel.submitting = true;
            p.question_panel.editing_custom = false;
            p.question_panel.status_notice = None;
        }
        effects.push(Effect::AnswerChatQuestion {
            session,
            tmux_name,
            request_id,
            answers,
        });
    }

    pub fn interrupt_chat_session(&mut self, idx: usize, effects: &mut Vec<Effect>) {
        let Some(pane) = self.panes.get(idx) else {
            return;
        };
        let Some(tmux_name) = pane.tmux_name.clone() else {
            return;
        };
        if tmux_name == "__demo_live__" || self.is_demo {
            self.status_toast = Some("Stopped (demo)".into());
            return;
        }
        let runtime = self
            .lookup_session(&pane.session_key)
            .map(|s| s.runtime.clone())
            .unwrap_or_default();
        let key = pane.session_key.clone();
        if let Some(p) = self.panes.get_mut(idx) {
            p.chat_sending = false;
            p.chat_working_status = None;
        }
        effects.push(Effect::InterruptSession {
            key,
            runtime,
            tmux_name,
        });
        self.status_toast = Some("Sent interrupt signal".into());
    }

    pub fn toggle_default_pane_mode(&mut self, effects: &mut Vec<Effect>) {
        self.default_pane_mode = match self.default_pane_mode {
            PaneViewMode::Chat => PaneViewMode::Terminal,
            PaneViewMode::Terminal => PaneViewMode::Chat,
        };
        self.data.default_pane_mode = self.default_pane_mode;
        if !self.read_only && !self.is_demo {
            effects.push(Effect::SetDefaultPaneMode(self.default_pane_mode));
        }
        let lbl = match self.default_pane_mode {
            PaneViewMode::Chat => self.lang.chat_mode_label(),
            PaneViewMode::Terminal => self.lang.tui_mode_label(),
        };
        self.status_toast = Some(format!(
            "{}: {lbl}",
            self.lang.settings_default_view_label()
        ));
    }

    pub fn toggle_show_agent_activity(&mut self, effects: &mut Vec<Effect>) {
        self.show_agent_activity = !self.show_agent_activity;
        self.data.show_agent_activity = self.show_agent_activity;
        if !self.read_only && !self.is_demo {
            effects.push(Effect::SetShowAgentActivity(self.show_agent_activity));
        }
        let lbl = if self.show_agent_activity {
            self.lang.toggle_on_label()
        } else {
            self.lang.toggle_off_label()
        };
        self.status_toast = Some(format!(
            "{}: {lbl}",
            self.lang.settings_show_activity_label()
        ));
    }

    pub fn toggle_auto_collapse_completed_turns(&mut self, effects: &mut Vec<Effect>) {
        self.auto_collapse_completed_turns = !self.auto_collapse_completed_turns;
        self.data.auto_collapse_completed_turns = self.auto_collapse_completed_turns;
        if !self.read_only && !self.is_demo {
            effects.push(Effect::SetAutoCollapseCompletedTurns(
                self.auto_collapse_completed_turns,
            ));
        }
        let lbl = if self.auto_collapse_completed_turns {
            self.lang.toggle_collapse_on_label()
        } else {
            self.lang.toggle_collapse_off_label()
        };
        self.status_toast = Some(format!(
            "{}: {lbl}",
            self.lang.settings_auto_collapse_turns_label()
        ));
    }

    pub fn settings_coco_row_index(&self) -> usize {
        if self.quotas_available {
            7
        } else {
            6
        }
    }

    pub fn toggle_coco_enabled(&mut self, effects: &mut Vec<Effect>) {
        self.coco_enabled = !self.coco_enabled;
        if !self.read_only && !self.is_demo {
            effects.push(Effect::SetCocoEnabled(self.coco_enabled));
        }
        if !self.coco_enabled {
            self.close_coco_surface();
        } else {
            effects.push(Effect::LoadCocoState);
        }
        self.rebuild_rows(None);
        let lbl = if self.coco_enabled {
            self.lang.toggle_collapse_on_label()
        } else {
            self.lang.toggle_collapse_off_label()
        };
        self.status_toast = Some(format!("{}: {lbl}", self.lang.settings_coco_label()));
        self.dirty = true;
    }

    pub fn default_pane_size(&self) -> (u16, u16) {
        let width = self
            .hits
            .pane_rects
            .first()
            .map(|r| r.width)
            .unwrap_or(90)
            .max(40);
        let height = self
            .hits
            .pane_rects
            .first()
            .map(|r| r.height)
            .unwrap_or(28)
            .max(12);
        (width, height)
    }
}

pub(super) fn is_standalone_slash_token(
    text: &str,
    has_images: bool,
    token_start: usize,
    token_end: usize,
) -> bool {
    !has_images
        && text.get(..token_start).is_some_and(|s| s.trim().is_empty())
        && text.get(token_end..).is_some_and(|s| s.trim().is_empty())
}

fn slice_by_display_cols(line: &str, start_col: usize, end_col: usize) -> String {
    let mut out = String::new();
    let mut col = 0usize;
    for ch in line.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if col >= end_col {
            break;
        }
        if col + cw > start_col {
            out.push(ch);
        }
        col += cw;
    }
    out
}

impl AppState {
    pub fn queue_session_model_refresh(
        &mut self,
        key: &str,
        allow_blocking: bool,
        effects: &mut Vec<Effect>,
    ) {
        if self.is_demo || key.starts_with("shell:") {
            return;
        }
        if !allow_blocking && self.pending_session_models.contains(key) {
            return;
        }
        if let Some(session) = self.lookup_session(key).cloned() {
            self.pending_session_models.insert(key.to_string());
            effects.push(Effect::LoadSessionModel {
                key: key.to_string(),
                runtime: session.runtime,
                id: session.id,
                path: session.path,
                allow_blocking,
            });
        }
    }

    fn visible_chat_model_keys(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        self.panes
            .iter()
            .filter(|p| p.is_chat_view() && !p.session_key.starts_with("shell:"))
            .map(|p| p.session_key.clone())
            .filter(|key| seen.insert(key.clone()))
            .collect()
    }

    fn session_model_is_resolved(&self, key: &str) -> bool {
        self.session_models
            .get(key)
            .and_then(|info| info.model.as_deref())
            .is_some_and(|model| !model.trim().is_empty())
    }

    pub fn refresh_open_chat_models(&mut self, effects: &mut Vec<Effect>) {
        if self.is_demo {
            return;
        }
        for key in self.visible_chat_model_keys() {
            self.queue_session_model_refresh(&key, false, effects);
        }
    }

    /// Drain queued async Markdown image render requests after a draw pass.
    pub fn collect_pending_chat_image_effects(&mut self) -> Vec<Effect> {
        self.chat_images
            .take_pending()
            .into_iter()
            .map(Effect::RenderChatImage)
            .collect()
    }

    /// Initial post-draw fast path: fetch once for Chat panes with no cached
    /// model row yet. Empty results stay cached so the draw path cannot loop.
    pub fn collect_missing_model_effects(&mut self) -> Vec<Effect> {
        let mut effects = Vec::new();
        if self.is_demo {
            return effects;
        }
        for key in self.visible_chat_model_keys() {
            if self.session_models.contains_key(&key) || self.pending_session_models.contains(&key)
            {
                continue;
            }
            self.queue_session_model_refresh(&key, false, &mut effects);
        }
        effects
    }

    /// Idle retry path: re-query visible Chat panes that still lack real
    /// session model evidence (absent or blank cache, even with a catalog),
    /// using the latest session snapshot and non-blocking resolution.
    pub fn collect_unresolved_model_effects(&mut self) -> Vec<Effect> {
        let mut effects = Vec::new();
        if self.is_demo {
            return effects;
        }
        for key in self.visible_chat_model_keys() {
            if self.pending_session_models.contains(&key) {
                continue;
            }
            if self
                .session_models
                .get(&key)
                .is_some_and(|info| info.switching)
            {
                continue;
            }
            if self.session_model_is_resolved(&key) {
                continue;
            }
            self.queue_session_model_refresh(&key, false, &mut effects);
        }
        effects
    }

    pub fn runtime_supports_model_picker(&self, key: &str, runtime: &str) -> bool {
        matches!(
            runtime,
            "antigravity" | "codex" | "pi" | "claude" | "cursor"
        ) || self
            .session_models
            .get(key)
            .is_some_and(|info| !info.model_options().is_empty() || info.model.is_some())
    }

    pub fn open_model_picker_for_pane(&mut self, idx: usize, effects: &mut Vec<Effect>) {
        self.open_model_picker_for_pane_with_filter(idx, None, effects);
    }

    pub fn open_model_picker_for_pane_with_filter(
        &mut self,
        idx: usize,
        initial_filter: Option<String>,
        effects: &mut Vec<Effect>,
    ) {
        let Some(pane) = self.panes.get(idx) else {
            return;
        };
        let sk = pane.session_key.clone();
        if sk.starts_with("shell:") {
            return;
        }
        let Some(session) = self.lookup_session(&sk).cloned() else {
            return;
        };
        if !self.is_demo {
            self.queue_session_model_refresh(&sk, true, effects);
        }
        let info = self.session_models.get(&sk).cloned().unwrap_or_default();
        let mut models = info.model_options();
        if models.is_empty() {
            if let Some(m) = info.model.clone() {
                models.push(corral_core::model_switch::ModelOption {
                    id: m.clone(),
                    label: crate::app::chat_features::shorten_model_label(&m),
                    efforts: info.effort.clone().into_iter().collect(),
                    ..Default::default()
                });
            }
        }
        let supports_catalog = matches!(
            session.runtime.as_str(),
            "antigravity" | "codex" | "pi" | "claude" | "cursor"
        );
        if models.is_empty() && (self.is_demo || !supports_catalog) {
            self.status_toast = Some("No switchable models available for this session".into());
            return;
        }
        let cur_model = info.model.clone();
        let cur_effort = info.effort.clone();
        let model_filter = initial_filter.unwrap_or_default();
        let filtered = filtered_model_indices(&models, &model_filter);
        let model_cursor = cur_model
            .as_deref()
            .and_then(|cm| {
                filtered.iter().position(|&mi| {
                    models.get(mi).is_some_and(|m| {
                        crate::app::chat_features::SessionModelInfo::matches_option(m, cm)
                    })
                })
            })
            .unwrap_or(0);
        let effort_cursor = sync_effort_cursor(
            &models,
            filtered.get(model_cursor).copied(),
            None,
            cur_effort.as_deref(),
            0,
        );
        self.push_modal(Modal::ModelPicker {
            session_key: sk,
            runtime: session.runtime,
            models,
            model_filter,
            model_cursor,
            effort_cursor,
            column: 0,
            current_model: cur_model,
            current_effort: cur_effort,
        });
    }

    pub fn try_execute_chat_slash_command(
        &mut self,
        idx: usize,
        effects: &mut Vec<Effect>,
    ) -> bool {
        if self.is_pane_external_readonly(idx) {
            return false;
        }
        let Some(sk) = self
            .panes
            .get(idx)
            .filter(|p| p.is_chat_view())
            .map(|p| p.session_key.clone())
        else {
            return false;
        };
        let Some(cmd) = self.chat_drafts.get(&sk).and_then(|d| {
            if !d.images.is_empty() {
                return None;
            }
            crate::app::chat_features::parse_chat_slash_command(&d.text)
        }) else {
            return false;
        };
        match cmd {
            crate::app::chat_features::ChatSlashCommand::Model { filter } => {
                if let Some(draft) = self.chat_drafts.get_mut(&sk) {
                    draft.clear();
                }
                self.composer_completion = None;
                self.composer_completion_dismissed = None;
                self.open_model_picker_for_pane_with_filter(idx, filter, effects);
                true
            }
        }
    }

    pub fn refresh_composer_completion(&mut self, idx: usize, effects: &mut Vec<Effect>) {
        let Some(pane) = self.panes.get(idx) else {
            self.composer_completion = None;
            return;
        };
        if !pane.is_chat_view() || self.is_pane_external_readonly(idx) {
            self.composer_completion = None;
            return;
        }
        let sk = pane.session_key.clone();
        let (text, cursor_byte, has_images) = self
            .chat_drafts
            .get(&sk)
            .map(|d| (d.text.clone(), d.cursor_byte, !d.images.is_empty()))
            .unwrap_or_default();
        let Some((kind, token_start, token_end, query)) =
            crate::app::chat_features::detect_completion_trigger(&text, cursor_byte)
        else {
            self.composer_completion = None;
            self.composer_completion_dismissed = None;
            return;
        };
        let raw_tok = text[token_start..token_end].to_string();
        if self.composer_completion_dismissed.as_deref() == Some(raw_tok.as_str()) {
            return;
        }
        self.composer_completion_dismissed = None;

        let is_standalone = is_standalone_slash_token(&text, has_images, token_start, token_end);
        let allow_model_picker =
            kind == crate::app::chat_features::CompletionKind::Skill && is_standalone && {
                if let Some(s) = self.lookup_session(&sk) {
                    self.runtime_supports_model_picker(&sk, &s.runtime)
                } else {
                    self.is_demo
                }
            };
        let builtins = crate::app::chat_features::builtin_slash_command_items(
            &query,
            self.lang,
            allow_model_picker,
        );

        if self.is_demo {
            let demo_items = crate::app::chat_features::demo_completions(kind, &query);
            let items = if kind == crate::app::chat_features::CompletionKind::Skill {
                crate::app::chat_features::merge_builtin_slash_completions(
                    &query, builtins, demo_items,
                )
            } else {
                demo_items
            };
            self.composer_completion = Some(crate::app::chat_features::ComposerCompletionState {
                pane_idx: idx,
                session_key: sk,
                kind,
                token_start,
                token_end,
                query,
                items,
                cursor: 0,
            });
            return;
        }

        let Some(session) = self.lookup_session(&sk).cloned() else {
            self.composer_completion = None;
            return;
        };
        // Keep existing skill items while loading to prevent flicker on rapid typing,
        // while recomputing built-in slash commands synchronously.
        let prev_skills: Vec<_> = self
            .composer_completion
            .as_ref()
            .filter(|c| c.session_key == sk && c.kind == kind)
            .map(|c| {
                c.items
                    .iter()
                    .filter(|it| it.action.is_none())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let items = if kind == crate::app::chat_features::CompletionKind::Skill {
            crate::app::chat_features::merge_builtin_slash_completions(
                &query,
                builtins,
                prev_skills,
            )
        } else {
            prev_skills
        };
        self.composer_completion = Some(crate::app::chat_features::ComposerCompletionState {
            pane_idx: idx,
            session_key: sk.clone(),
            kind,
            token_start,
            token_end,
            query: query.clone(),
            items,
            cursor: 0,
        });
        effects.push(Effect::LoadComposerCompletions {
            key: sk,
            kind,
            runtime: session.runtime,
            cwd: session.cwd,
            query,
        });
    }

    pub fn accept_composer_completion(
        &mut self,
        idx: usize,
        item_idx: Option<usize>,
        execute_actions: bool,
        effects: &mut Vec<Effect>,
    ) -> bool {
        let Some(comp) = self.composer_completion.clone() else {
            return false;
        };
        if comp.pane_idx != idx || comp.items.is_empty() {
            return false;
        }
        let chosen_idx = item_idx.unwrap_or(comp.cursor).min(comp.items.len() - 1);
        let item = comp.items[chosen_idx].clone();
        if execute_actions
            && item.action == Some(crate::app::chat_features::CompletionAction::OpenModelPicker)
        {
            if let Some(draft) = self.chat_drafts.get_mut(&comp.session_key) {
                draft.clear();
            }
            self.composer_completion = None;
            self.composer_completion_dismissed = None;
            self.open_model_picker_for_pane(idx, effects);
            return true;
        }
        let draft = self.chat_drafts.entry(comp.session_key).or_default();
        let start = comp.token_start.min(draft.text.len());
        let end = comp.token_end.min(draft.text.len());
        if start <= end && draft.text.is_char_boundary(start) && draft.text.is_char_boundary(end) {
            draft.text.replace_range(start..end, &item.insert_text);
            draft.cursor_byte = start + item.insert_text.len();
            draft.history_idx = None;
        }
        self.composer_completion = None;
        self.composer_completion_dismissed = None;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infra::data::{AttentionDot, SessionItem, WorkspaceData};

    #[test]
    fn opening_non_hosted_unread_session_waits_for_focus_and_content_before_read_ack() {
        let mut ws = WorkspaceData::default();
        let key = "claude:unread-nonhosted".to_string();
        ws.order.push(key.clone());
        ws.sessions.insert(
            key.clone(),
            SessionItem {
                key: key.clone(),
                runtime: "claude".into(),
                id: "unread-nonhosted".into(),
                path: "/tmp/unread.jsonl".into(),
                cwd: "/tmp/proj".into(),
                project_label: "proj".into(),
                title: "Unread History".into(),
                mtime: 1_796_500_000.0,
                live: false,
                hosted_tmux_name: None,
                loop_count: Some(1),
                first_user_msg: "hi".into(),
                last_user_msg: "hi".into(),
                last_agent_msg: "done".into(),
                status_tag: "✅已完成".into(),
                completion_id: String::new(),
                terminal_error_retryable: None,
                event_time: None,
                question_token: None,
                dot: AttentionDot::Unread,
                needs_attention: true,
                delegated_run: None,
            },
        );
        let mut app = AppState::new(
            ws,
            Palette::dark(),
            HashMap::new(),
            None,
            0.0,
            HashMap::from([("claude".into(), true)]),
            false,
            false,
        );
        app.window_focused = false;
        app.open_single_pane(&key, false);

        assert_eq!(
            app.data.sessions.get(&key).unwrap().dot,
            AttentionDot::Unread,
            "unread dot must stay while unfocused or conversation not yet loaded"
        );
        app.update(Action::ConversationLoaded {
            key: key.clone(),
            messages: vec![ConversationMessage::text_only("user", "hi", None)],
            stamp: SessionConvStamp::default(),
            file_fp: 1,
        });
        assert_eq!(
            app.data.sessions.get(&key).unwrap().dot,
            AttentionDot::Unread,
            "unread dot must remain while window is unfocused"
        );
        let effects = app.update(Action::FocusChanged(true));
        assert_eq!(app.data.sessions.get(&key).unwrap().dot, AttentionDot::None);
        assert!(effects.iter().any(|e| matches!(
            e,
            Effect::MarkSessionRead { runtime, session_id }
            if runtime == "claude" && session_id == "unread-nonhosted"
        )));
    }

    #[test]
    fn split_group_marks_all_visible_siblings_read_when_focused_and_ready() {
        let mut ws = WorkspaceData::default();
        for id in ["s1", "s2"] {
            let k = format!("claude:{id}");
            ws.order.push(k.clone());
            ws.sessions.insert(
                k.clone(),
                SessionItem {
                    key: k,
                    runtime: "claude".into(),
                    id: id.into(),
                    path: format!("/tmp/{id}.jsonl"),
                    cwd: "/tmp/proj".into(),
                    project_label: "proj".into(),
                    title: id.into(),
                    mtime: 1_796_500_000.0,
                    live: true,
                    hosted_tmux_name: Some(format!("corral-claude-{id}")),
                    loop_count: None,
                    first_user_msg: String::new(),
                    last_user_msg: String::new(),
                    last_agent_msg: String::new(),
                    status_tag: String::new(),
                    completion_id: String::new(),
                    terminal_error_retryable: None,
                    event_time: None,
                    question_token: None,
                    dot: AttentionDot::Unread,
                    needs_attention: true,
                    delegated_run: None,
                },
            );
        }
        ws.groups.push(SplitGroup {
            group_id: "g1".into(),
            collapsed: false,
            pinned_at: None,
            members: vec!["claude:s1".into(), "claude:s2".into()],
        });
        ws.last_focus_key = "claude:s1".into();
        let app = AppState::new(
            ws,
            Palette::dark(),
            HashMap::new(),
            None,
            0.0,
            HashMap::from([("claude".into(), true)]),
            false,
            false,
        );
        assert_eq!(
            app.panes.len(),
            2,
            "startup must restore split group from last_focus_key"
        );
        assert_eq!(app.data.sessions["claude:s1"].dot, AttentionDot::Unread);
        assert_eq!(app.data.sessions["claude:s2"].dot, AttentionDot::Unread);
        let mut app = app;
        for p in &mut app.panes {
            p.view_mode = PaneViewMode::Terminal;
        }
        app.update(Action::LiveSnapshot {
            tmux_name: "corral-claude-s1".into(),
            raw_ansi: "ready1".into(),
            state: PaneState::default(),
            history_offset: 0,
            gen: 1,
        });
        app.update(Action::LiveSnapshot {
            tmux_name: "corral-claude-s2".into(),
            raw_ansi: "ready2".into(),
            state: PaneState::default(),
            history_offset: 0,
            gen: 1,
        });
        assert_eq!(app.data.sessions["claude:s1"].dot, AttentionDot::None);
        assert_eq!(app.data.sessions["claude:s2"].dot, AttentionDot::None);
    }
}
