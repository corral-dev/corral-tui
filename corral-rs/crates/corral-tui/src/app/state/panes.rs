use super::*;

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
            let ready = if pane.tmux_name.is_some() {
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
        OpenPane {
            session_key: key.to_string(),
            tmux_name,
            vt,
            synced_size,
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
            preview_cached_lines: Vec::new(),
            hud_expanded: true,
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
        let Some(s) = self.lookup_session(key) else {
            return;
        };
        let tmux_name = s.hosted_tmux_name.clone();
        let cwd = s.cwd.clone();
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
            let mut new_panes = Vec::with_capacity(target_keys.len());
            for key in &target_keys {
                if let Some(s) = self.data.sessions.get(key) {
                    new_panes.push(self.make_open_pane(key, s.hosted_tmux_name.clone()));
                }
            }
            for old in &mut self.panes {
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
        let live_plain = pane.tmux_name.is_some().then(|| pane.vt.plain_lines());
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

    pub(crate) fn resumable_preview(&self, idx: usize) -> Option<&SessionItem> {
        let pane = self.panes.get(idx)?;
        if pane.tmux_name.is_some()
            || pane.pending_launch
            || pane.startup_failure.is_some()
            || pane.restarting
        {
            return None;
        }
        self.lookup_session(&pane.session_key)
            .filter(|session| !session.live || session.hosted_tmux_name.is_some())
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
            messages: vec![ConversationMessage {
                role: "user".into(),
                text: "hi".into(),
                timestamp: None,
            }],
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
