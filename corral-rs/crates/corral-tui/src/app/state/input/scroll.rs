use super::*;

impl AppState {
    pub(in crate::app::state) fn handle_scroll(
        &mut self,
        x: u16,
        y: u16,
        up: bool,
        effects: &mut Vec<Effect>,
    ) -> bool {
        // Reuse the modal's navigation contract (including search pagination and
        // disabled rows). Never let a wheel event fall through at a boundary.
        if let Some(modal) = self.modals.last_mut() {
            if !hit(self.hits.modal_rect, x, y) {
                return true;
            }
            if let Modal::NewSession(ns) = modal {
                if let Some(ref mut form) = ns.custom_runtime_form {
                    if form.step == crate::app::modal::CustomRuntimeStep::PickModel {
                        if let Some(col) = self
                            .hits
                            .model_picker_columns
                            .iter()
                            .position(|&r| hit(r, x, y))
                        {
                            if col == 0 {
                                form.model_column = 0;
                            } else {
                                let filtered =
                                    filtered_model_indices(&form.models, &form.model_filter);
                                if !form.effort_choices_for_current(&filtered).is_empty() {
                                    form.model_column = 1;
                                }
                            }
                        }
                    }
                } else if ns.custom_dir_mode {
                    if let Some(tree) = ns.dir_tree.as_mut() {
                        tree.focus_in_tree = true;
                    }
                } else if let Some(col) = self.hits.ns_columns.iter().position(|&r| hit(r, x, y)) {
                    ns.column = col as u8;
                }
            } else if let Modal::ModelPicker {
                models,
                model_filter,
                model_cursor,
                column,
                ..
            } = modal
            {
                if let Some(col) = self
                    .hits
                    .model_picker_columns
                    .iter()
                    .position(|&r| hit(r, x, y))
                {
                    if col == 0 {
                        *column = 0;
                    } else {
                        let filtered = filtered_model_indices(models, model_filter);
                        let has_efforts = filtered
                            .get(*model_cursor)
                            .and_then(|&mi| models.get(mi))
                            .is_some_and(|m| !m.efforts.is_empty());
                        if has_efforts {
                            *column = 1;
                        }
                    }
                }
            }
            let steps = match modal {
                Modal::Quotas { .. }
                | Modal::ToolActivity {
                    selected_idx: Some(_),
                    ..
                } => 3,
                _ => 1,
            };
            let code = if up { KeyCode::Up } else { KeyCode::Down };
            for _ in 0..steps {
                self.handle_modal_key(KeyEvent::new(code, KeyModifiers::NONE), effects);
            }
            return true;
        }
        if let Some((rect, idx)) = self.hits.chat_completion_popup {
            if hit(rect, x, y) {
                if let Some(comp) = self
                    .composer_completion
                    .as_mut()
                    .filter(|c| c.pane_idx == idx)
                {
                    comp.move_selection(up);
                }
                return true;
            }
        }
        for i in 0..self.hits.hud_rects.len() {
            let (r, pane_idx) = self.hits.hud_rects[i];
            if hit(r, x, y) {
                if !self.panes.get(pane_idx).is_some_and(|p| p.hud_expanded) {
                    continue;
                }
                let limit = self
                    .hits
                    .hud_scroll_limits
                    .iter()
                    .find_map(|&(idx, max)| (idx == pane_idx).then_some(max))
                    .unwrap_or(0);
                if let Some(p) = self.panes.get_mut(pane_idx) {
                    let current = p.hud_scroll.min(limit);
                    p.hud_scroll = if up {
                        current.saturating_add(1).min(limit)
                    } else {
                        current.saturating_sub(1)
                    };
                    return true;
                }
            }
        }
        if self.coco.active && !hit(self.hits.sidebar_rect, x, y) {
            if up {
                self.coco.stick_bottom = false;
                self.coco.scroll_offset = self.coco.scroll_offset.saturating_sub(3);
            } else {
                let next = self.coco.scroll_offset.saturating_add(3);
                if next >= self.coco.max_scroll {
                    self.coco.scroll_offset = self.coco.max_scroll;
                    self.coco.stick_bottom = true;
                } else {
                    self.coco.scroll_offset = next;
                }
            }
            self.dirty = true;
            return true;
        }
        if hit(self.hits.sidebar_rect, x, y) {
            self.list_scroll_lines = if up {
                self.list_scroll_lines.saturating_sub(3)
            } else {
                self.list_scroll_lines.saturating_add(3)
            };
            return true;
        }
        if let Some(sb_hit) = self
            .hits
            .chat_scrollbar_hits
            .iter()
            .copied()
            .find(|h| hit(h.hot_lane, x, y))
        {
            if let Some(p) = self.panes.get_mut(sb_hit.pane_idx) {
                if !p.is_terminal_view() {
                    let max_scroll = sb_hit.max_scroll;
                    if up {
                        if max_scroll > 0 && p.detail_offset > 0 {
                            p.detail_stick_bottom = false;
                            p.detail_offset = p.detail_offset.saturating_sub(3);
                        }
                    } else {
                        p.detail_offset = p.detail_offset.saturating_add(3);
                        if p.detail_offset >= max_scroll {
                            p.detail_offset = max_scroll;
                            p.detail_stick_bottom = true;
                        }
                    }
                    return true;
                }
            }
        }
        for (idx, &r) in self.hits.pane_rects.iter().enumerate() {
            if hit(r, x, y) {
                if let Some(p) = self.panes.get_mut(idx) {
                    if p.is_terminal_view() {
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
                        }
                    } else {
                        let max_scroll = p.preview_total_lines.saturating_sub(r.height as usize);
                        if up {
                            if max_scroll > 0 && p.detail_offset > 0 {
                                p.detail_stick_bottom = false;
                                p.detail_offset = p.detail_offset.saturating_sub(3);
                            }
                        } else {
                            p.detail_offset = p.detail_offset.saturating_add(3);
                            if p.detail_offset >= max_scroll {
                                p.detail_offset = max_scroll;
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
