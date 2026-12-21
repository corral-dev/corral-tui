use super::*;

impl AppState {
    pub(in crate::app::state) fn handle_mouse(
        &mut self,
        mouse: MouseEvent,
        effects: &mut Vec<Effect>,
    ) -> bool {
        let x = mouse.column;
        let y = mouse.row;
        if self.update_panel_visible {
            if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
                if hit(self.hits.update_panel_primary_rect, x, y) {
                    self.update_primary(effects);
                } else if hit(self.hits.update_panel_secondary_rect, x, y) {
                    self.update_secondary();
                }
            }
            return true;
        }
        let has_path_mod = mouse
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);

        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let over_scrollbar = if self.modals.is_empty() {
                    chat_scrollbar_hover_pane(&self.hits, x, y)
                } else {
                    None
                };
                self.hovering_chat_scrollbar = over_scrollbar;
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
                                let rt_opt = match self.modals.last() {
                                    Some(Modal::NewSession(ns)) => ns.runtimes.get(ri).copied(),
                                    _ => None,
                                };
                                if let Some(rt) = rt_opt {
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
                    if let Some(Modal::ToolActivity {
                        selected_idx,
                        detail_scroll,
                        ..
                    }) = self.modals.last_mut()
                    {
                        if selected_idx.is_some() && hit(self.hits.tool_modal_back_rect, x, y) {
                            *selected_idx = None;
                            *detail_scroll = 0;
                            return true;
                        }
                    }
                    // Support clicking reasoning effort pills inside ModelPicker without closing modal
                    for &(r, eff_idx) in &self.hits.model_effort_rects.clone() {
                        if hit(r, x, y) {
                            if let Some(Modal::ModelPicker {
                                models,
                                model_cursor,
                                effort_cursor,
                                ..
                            }) = self.modals.last_mut()
                            {
                                let eff_len =
                                    models.get(*model_cursor).map_or(0, |m| m.efforts.len());
                                if eff_idx < eff_len {
                                    *effort_cursor = eff_idx;
                                }
                            }
                            return true;
                        }
                    }
                    // Support direct mouse click selection inside active modals
                    for &(r, item_idx) in &self.hits.modal_item_rects.clone() {
                        if hit(r, x, y) {
                            if let Some(Modal::ModelPicker {
                                models,
                                model_cursor,
                                effort_cursor,
                                ..
                            }) = self.modals.last_mut()
                            {
                                *model_cursor = item_idx;
                                let eff_len =
                                    models.get(*model_cursor).map_or(0, |m| m.efforts.len());
                                if eff_len == 0 {
                                    *effort_cursor = 0;
                                } else if *effort_cursor >= eff_len {
                                    *effort_cursor = eff_len - 1;
                                }
                            } else if let Some(
                                Modal::Search { cursor, .. }
                                | Modal::Actions { cursor, .. }
                                | Modal::Plugins { cursor, .. }
                                | Modal::AgentPicker { cursor }
                                | Modal::ProjectPicker { cursor, .. }
                                | Modal::NewPaneMenu { cursor }
                                | Modal::Settings { cursor }
                                | Modal::LanguagePicker { cursor }
                                | Modal::ToolActivity { cursor, .. },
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
                if self.update_toast_visible() {
                    if hit(self.hits.update_toast_close_rect, x, y) {
                        if let Some(offer) = &self.update_offer {
                            effects.push(Effect::DismissUpdate(offer.latest.clone()));
                        }
                        self.update_panel = None;
                        self.update_dismissed = true;
                        self.dirty = true;
                        return true;
                    }
                    if hit(self.hits.update_toast_rect, x, y) {
                        self.open_update_panel();
                        return true;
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
                            FooterAction::Quotas => self.open_quotas_modal(effects),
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
                if let Some(hit_geo) = self
                    .hits
                    .chat_scrollbar_hits
                    .iter()
                    .copied()
                    .find(|h| hit(h.hot_lane, x, y))
                {
                    let rel_y = y.saturating_sub(hit_geo.lane.y) as usize;
                    let thumb_top = hit_geo.thumb_top.saturating_sub(hit_geo.lane.y) as usize;
                    let thumb_len = hit_geo.thumb_len as usize;
                    let pane_idx = hit_geo.pane_idx;
                    self.active_pane_idx = pane_idx;
                    self.base_focus = BaseFocus::Pane(pane_idx);
                    self.hovering_chat_scrollbar = Some(pane_idx);
                    self.selection = None;
                    self.mouse_down_in_pane = None;
                    if rel_y >= thumb_top && rel_y < thumb_top.saturating_add(thumb_len) {
                        self.dragging_chat_scrollbar = Some(ChatScrollbarDrag {
                            pane_idx,
                            grab_offset: (rel_y - thumb_top) as u16,
                            lane_y: hit_geo.lane.y,
                            track_h: hit_geo.lane.height,
                            view_h: hit_geo.view_h,
                            max_scroll: hit_geo.max_scroll,
                            thumb_len: hit_geo.thumb_len,
                        });
                    } else if let Some(p) = self.panes.get_mut(pane_idx) {
                        let page = hit_geo.view_h.max(1);
                        let cur = if p.detail_stick_bottom {
                            hit_geo.max_scroll
                        } else {
                            p.detail_offset.min(hit_geo.max_scroll)
                        };
                        let next = if rel_y < thumb_top {
                            cur.saturating_sub(page)
                        } else {
                            cur.saturating_add(page).min(hit_geo.max_scroll)
                        };
                        p.detail_offset = next;
                        p.detail_stick_bottom = next >= hit_geo.max_scroll;
                    }
                    return true;
                }

                for &(r, pane_idx, prompt_idx) in &self.hits.hud_prompt_rects.clone() {
                    if hit(r, x, y) {
                        if let Some(p) = self.panes.get_mut(pane_idx) {
                            if p.is_terminal_view() {
                                if let Some(ref tname) = p.tmux_name {
                                    if tname != "__demo_live__" {
                                        let runtime = self
                                            .data
                                            .sessions
                                            .get(&p.session_key)
                                            .map(|s| s.runtime.clone())
                                            .unwrap_or_default();
                                        let prompt_lookup = self
                                            .conversations
                                            .get(&p.session_key)
                                            .and_then(|msgs| {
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
                                                let total = prompts
                                                    .iter()
                                                    .filter(|t| *t == &target)
                                                    .count();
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
                            if p.is_terminal_view() {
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
                for &(r, pane_idx, item_idx) in &self.hits.chat_completion_rects.clone() {
                    if hit(r, x, y) {
                        self.active_pane_idx = pane_idx;
                        self.base_focus = BaseFocus::Pane(pane_idx);
                        self.accept_composer_completion(pane_idx, Some(item_idx));
                        return true;
                    }
                }
                for &(r, pane_idx) in &self.hits.pane_model_rects.clone() {
                    if hit(r, x, y) {
                        self.active_pane_idx = pane_idx;
                        self.base_focus = BaseFocus::Pane(pane_idx);
                        self.open_model_picker_for_pane(pane_idx, effects);
                        return true;
                    }
                }
                for &(r, pane_idx, target_mode) in &self.hits.pane_mode_toggle_rects.clone() {
                    if hit(r, x, y) {
                        self.active_pane_idx = pane_idx;
                        self.set_pane_view_mode(pane_idx, target_mode, effects);
                        return true;
                    }
                }
                for &(r, pane_idx) in &self.hits.pane_close_rects {
                    if hit(r, x, y) {
                        self.close_pane(pane_idx);
                        return true;
                    }
                }
                for &(r, pane_idx) in &self.hits.chat_stop_rects.clone() {
                    if hit(r, x, y) {
                        self.active_pane_idx = pane_idx;
                        self.interrupt_chat_session(pane_idx, effects);
                        return true;
                    }
                }
                for &(r, pane_idx) in &self.hits.chat_latest_rects.clone() {
                    if hit(r, x, y) {
                        if let Some(p) = self.panes.get_mut(pane_idx) {
                            p.detail_stick_bottom = true;
                            p.detail_offset = p.preview_total_lines;
                        }
                        self.active_pane_idx = pane_idx;
                        self.base_focus = BaseFocus::Pane(pane_idx);
                        return true;
                    }
                }
                for &(r, pane_idx, group_idx) in &self.hits.chat_tool_capsule_rects.clone() {
                    if hit(r, x, y) {
                        self.active_pane_idx = pane_idx;
                        self.base_focus = BaseFocus::Pane(pane_idx);
                        let tools = self.panes.get_mut(pane_idx).and_then(|p| {
                            p.chat_focus = ChatFocus::Transcript;
                            p.chat_selected_tool_group = Some(group_idx);
                            p.chat_tool_groups.get(group_idx).map(|g| g.tools.clone())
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
                            }
                        }
                        return true;
                    }
                }
                for &(r, pane_idx, q_idx) in &self.hits.chat_question_step_rects.clone() {
                    if hit(r, x, y) {
                        self.active_pane_idx = pane_idx;
                        self.base_focus = BaseFocus::Pane(pane_idx);
                        if let Some(p) = self.panes.get_mut(pane_idx) {
                            p.chat_focus = ChatFocus::Composer;
                            p.question_panel.collapsed = false;
                            p.question_panel.set_step(q_idx);
                        }
                        return true;
                    }
                }
                for &(r, pane_idx) in &self.hits.chat_question_header_rects.clone() {
                    if hit(r, x, y) {
                        self.active_pane_idx = pane_idx;
                        self.base_focus = BaseFocus::Pane(pane_idx);
                        if let Some(p) = self.panes.get_mut(pane_idx) {
                            p.question_panel.collapsed = !p.question_panel.collapsed;
                            if p.question_panel.collapsed {
                                p.question_panel.editing_custom = false;
                            }
                        }
                        return true;
                    }
                }
                for (r, pane_idx, opt_id) in self.hits.chat_question_option_rects.clone() {
                    if hit(r, x, y) {
                        self.active_pane_idx = pane_idx;
                        self.base_focus = BaseFocus::Pane(pane_idx);
                        if let Some(p) = self.panes.get_mut(pane_idx) {
                            let q_idx = p.question_panel.active_idx;
                            p.chat_focus = ChatFocus::Composer;
                            p.question_panel.collapsed = false;
                            p.question_panel.select_option(q_idx, &opt_id);
                        }
                        return true;
                    }
                }
                for &(r, pane_idx) in &self.hits.chat_question_custom_rects.clone() {
                    if hit(r, x, y) {
                        self.active_pane_idx = pane_idx;
                        self.base_focus = BaseFocus::Pane(pane_idx);
                        if let Some(p) = self.panes.get_mut(pane_idx) {
                            p.chat_focus = ChatFocus::Composer;
                            p.question_panel.collapsed = false;
                            if let Some(q) = p.question_panel.active_prompt() {
                                if q.allow_custom {
                                    p.question_panel.option_cursor = q.options.len();
                                    p.question_panel.editing_custom = true;
                                }
                            }
                        }
                        return true;
                    }
                }
                for &(r, pane_idx) in &self.hits.chat_question_submit_rects.clone() {
                    if hit(r, x, y) {
                        self.active_pane_idx = pane_idx;
                        self.base_focus = BaseFocus::Pane(pane_idx);
                        self.submit_chat_question(pane_idx, effects);
                        return true;
                    }
                }
                for &(r, pane_idx) in &self.hits.chat_question_card_rects.clone() {
                    if hit(r, x, y) {
                        self.active_pane_idx = pane_idx;
                        self.base_focus = BaseFocus::Pane(pane_idx);
                        return true;
                    }
                }
                for &(r, pane_idx) in &self.hits.chat_composer_rects.clone() {
                    if hit(r, x, y) {
                        self.active_pane_idx = pane_idx;
                        self.base_focus = BaseFocus::Pane(pane_idx);
                        self.selection = None;
                        let readonly = self.is_pane_external_readonly(pane_idx);
                        if let Some(p) = self.panes.get_mut(pane_idx) {
                            p.chat_focus = if readonly {
                                ChatFocus::Transcript
                            } else {
                                ChatFocus::Composer
                            };
                            p.chat_selected_tool_group = None;
                            p.question_panel.editing_custom = false;
                        }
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
                                let row_text = if p.is_terminal_view() {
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
                            if p.is_terminal_view() {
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
                                    let next_collapsed = !collapsed;
                                    if next_collapsed {
                                        self.clear_recent_created_in_section(&section_id);
                                    }
                                    self.smart_section_collapsed
                                        .insert(section_id, next_collapsed);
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
                                SidebarRow::Separator { .. }
                                | SidebarRow::Divider
                                | SidebarRow::Spacer => {}
                            }
                        }
                        return true;
                    }
                }
                false
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(drag) = self.dragging_chat_scrollbar {
                    let track_h = drag.track_h as usize;
                    let thumb_len = drag.thumb_len as usize;
                    let max_top = track_h.saturating_sub(thumb_len);
                    let desired_top =
                        (y as isize - drag.lane_y as isize - drag.grab_offset as isize)
                            .clamp(0, max_top as isize) as usize;
                    let offset = chat_scrollbar_offset_for_thumb_top(
                        desired_top,
                        track_h,
                        drag.view_h,
                        drag.max_scroll,
                    );
                    if let Some(p) = self.panes.get_mut(drag.pane_idx) {
                        let prev_offset = p.detail_offset;
                        let prev_stick = p.detail_stick_bottom;
                        p.detail_offset = offset.min(drag.max_scroll);
                        p.detail_stick_bottom = p.detail_offset >= drag.max_scroll;
                        return p.detail_offset != prev_offset
                            || p.detail_stick_bottom != prev_stick;
                    }
                    return true;
                }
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
                            if p.is_terminal_view() {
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
                let over_scrollbar = if self.modals.is_empty() {
                    chat_scrollbar_hover_pane(&self.hits, x, y)
                } else {
                    None
                };
                let hover_changed = self.hovering_chat_scrollbar != over_scrollbar;
                self.hovering_chat_scrollbar = over_scrollbar;
                if self.dragging_chat_scrollbar.take().is_some() {
                    return true;
                }
                let mut changed = hover_changed;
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
                                if p.is_terminal_view() {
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
                }
                changed
            }
            MouseEventKind::Down(btn @ (MouseButton::Middle | MouseButton::Right))
            | MouseEventKind::Up(btn @ (MouseButton::Middle | MouseButton::Right))
            | MouseEventKind::Drag(btn @ (MouseButton::Middle | MouseButton::Right)) => {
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
                            if p.is_terminal_view() {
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
                }
                false
            }
            MouseEventKind::ScrollUp => self.handle_scroll(x, y, true, effects),
            MouseEventKind::ScrollDown => self.handle_scroll(x, y, false, effects),
            MouseEventKind::Moved => {
                let over = hit(self.hits.resizer_rect, x, y);
                let over_scrollbar = if self.dragging_chat_scrollbar.is_some() {
                    self.dragging_chat_scrollbar.map(|d| d.pane_idx)
                } else if self.modals.is_empty() {
                    chat_scrollbar_hover_pane(&self.hits, x, y)
                } else {
                    None
                };
                let mut changed = false;
                if over != self.hovering_resizer {
                    self.hovering_resizer = over;
                    changed = true;
                }
                if over_scrollbar != self.hovering_chat_scrollbar {
                    self.hovering_chat_scrollbar = over_scrollbar;
                    changed = true;
                }
                changed
            }
            _ => false,
        }
    }
}
