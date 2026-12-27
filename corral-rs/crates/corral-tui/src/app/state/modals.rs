use super::*;
use crate::app::state::sidebar::canonical_project_cwd;

fn find_literal_spans(text: &str, terms: &[String]) -> Vec<[usize; 2]> {
    let lower = text.to_lowercase();
    let mut ranges: Vec<[usize; 2]> = Vec::new();
    for term in terms {
        if term.is_empty() {
            continue;
        }
        let mut search_from = 0usize;
        while let Some(byte_idx) = lower[search_from..].find(term.as_str()) {
            let abs_b = search_from + byte_idx;
            let char_start = lower[..abs_b].chars().count();
            let char_len = term.chars().count();
            ranges.push([char_start, char_start + char_len]);
            search_from = abs_b + term.len().max(1);
        }
    }
    ranges.sort_by_key(|r| r[0]);
    ranges
}

impl AppState {
    pub fn open_search_modal(&mut self, effects: &mut Vec<Effect>) {
        let initial = self.filter_query.trim().to_string();
        let has_q = !initial.is_empty();
        self.push_modal(Modal::Search {
            query: initial,
            hits: Vec::new(),
            cursor: 0,
            searching_disk: has_q && !self.is_demo,
            total_matched: 0,
            index_progress: None,
        });
        self.refresh_search_modal(effects);
    }

    pub fn refresh_search_modal(&mut self, effects: &mut Vec<Effect>) {
        let query = match self.modals.last() {
            Some(Modal::Search { query, .. }) => query.clone(),
            _ => return,
        };
        let q = query.trim();
        let mut hits = Vec::new();
        let total_matched;
        if q.is_empty() {
            for key in &self.data.order {
                if hits.len() >= 60 {
                    break;
                }
                if self.tombstones.contains(key) {
                    continue;
                }
                let Some(s) = self.lookup_session(key) else {
                    continue;
                };
                let default_excerpt = if !s.last_user_msg.is_empty() {
                    s.last_user_msg.lines().next().unwrap_or("").to_string()
                } else {
                    s.first_user_msg.lines().next().unwrap_or("").to_string()
                };
                let mut lines = Vec::new();
                if !default_excerpt.is_empty() {
                    lines.push(SearchMatchLine {
                        role: if !s.last_user_msg.is_empty() {
                            "user".into()
                        } else {
                            "assistant".into()
                        },
                        text: default_excerpt.clone(),
                        spans: Vec::new(),
                    });
                }
                hits.push(SearchHit {
                    key: key.clone(),
                    score: 0,
                    title_indices: Vec::new(),
                    snippet: default_excerpt,
                    lines,
                    total_hits: 0,
                });
            }
            total_matched = self
                .data
                .order
                .iter()
                .filter(|key| !self.tombstones.contains(*key) && self.lookup_session(key).is_some())
                .count();
        } else {
            let fq = FuzzyQuery::new(q);
            let terms: Vec<String> = q
                .split_whitespace()
                .map(|t| t.to_lowercase())
                .filter(|t| !t.is_empty())
                .collect();
            let mut scored: Vec<(SearchHit, usize)> = Vec::new();
            for (ord_idx, key) in self.data.order.iter().enumerate() {
                if self.tombstones.contains(key) {
                    continue;
                }
                let Some(s) = self.lookup_session(key) else {
                    continue;
                };
                let default_excerpt = || {
                    if !s.last_user_msg.is_empty() {
                        s.last_user_msg.lines().next().unwrap_or("").to_string()
                    } else {
                        s.first_user_msg.lines().next().unwrap_or("").to_string()
                    }
                };
                // 1. Exact literal match in title (highest priority)
                if fq.contains_all_literal(&s.title) {
                    let indices = fq
                        .match_text(&s.title)
                        .map(|m| m.indices)
                        .unwrap_or_default();
                    let ex = default_excerpt();
                    let lines = if ex.is_empty() {
                        Vec::new()
                    } else {
                        vec![SearchMatchLine {
                            role: "user".into(),
                            text: ex.clone(),
                            spans: find_literal_spans(&ex, &terms),
                        }]
                    };
                    scored.push((
                        SearchHit {
                            key: key.clone(),
                            score: 300,
                            title_indices: indices,
                            snippet: ex,
                            lines,
                            total_hits: 1,
                        },
                        ord_idx,
                    ));
                    continue;
                }
                // 2. Exact literal match in cached conversation messages
                if let Some(msgs) = self.conversations.get(key) {
                    let mut matched_lines: Vec<SearchMatchLine> = Vec::new();
                    let mut msg_hits = 0usize;
                    for m in msgs {
                        if fq.contains_all_literal(&m.text) {
                            msg_hits += 1;
                            if matched_lines.len() < 3 {
                                let line_txt: String = m
                                    .text
                                    .lines()
                                    .find(|l| {
                                        let ll = l.to_lowercase();
                                        terms.iter().any(|t| ll.contains(t.as_str()))
                                    })
                                    .or_else(|| m.text.lines().find(|l| !l.trim().is_empty()))
                                    .unwrap_or("")
                                    .trim()
                                    .chars()
                                    .take(140)
                                    .collect();
                                let spans = find_literal_spans(&line_txt, &terms);
                                matched_lines.push(SearchMatchLine {
                                    role: m.role.clone(),
                                    text: line_txt,
                                    spans,
                                });
                            }
                        }
                    }
                    if msg_hits > 0 {
                        let snippet = matched_lines
                            .first()
                            .map(|l| l.text.clone())
                            .unwrap_or_else(default_excerpt);
                        scored.push((
                            SearchHit {
                                key: key.clone(),
                                score: 200 + (msg_hits.min(10) as i32) * 5,
                                title_indices: Vec::new(),
                                snippet,
                                lines: matched_lines,
                                total_hits: msg_hits,
                            },
                            ord_idx,
                        ));
                        continue;
                    }
                }
                // 3. Exact literal match in summary fields (project / first / last user / agent msg)
                let summary_fields = [
                    ("user", s.project_label.as_str()),
                    ("user", s.first_user_msg.as_str()),
                    ("user", s.last_user_msg.as_str()),
                    ("assistant", s.last_agent_msg.as_str()),
                ];
                if let Some(&(role, matched_field)) = summary_fields
                    .iter()
                    .find(|(_, f)| fq.contains_all_literal(f))
                {
                    let snippet: String = if matched_field == s.project_label.as_str() {
                        default_excerpt()
                    } else {
                        matched_field
                            .lines()
                            .next()
                            .unwrap_or("")
                            .trim()
                            .chars()
                            .take(140)
                            .collect()
                    };
                    let spans = find_literal_spans(&snippet, &terms);
                    let lines = if snippet.is_empty() {
                        Vec::new()
                    } else {
                        vec![SearchMatchLine {
                            role: role.to_string(),
                            text: snippet.clone(),
                            spans,
                        }]
                    };
                    scored.push((
                        SearchHit {
                            key: key.clone(),
                            score: 180,
                            title_indices: Vec::new(),
                            snippet,
                            lines,
                            total_hits: 1,
                        },
                        ord_idx,
                    ));
                    continue;
                }
                // 4. Tight fuzzy match on title/project only
                if let Some(m) = fq.match_text(&s.title) {
                    if m.score >= 20 {
                        let ex = default_excerpt();
                        let lines = if ex.is_empty() {
                            Vec::new()
                        } else {
                            vec![SearchMatchLine {
                                role: "user".into(),
                                text: ex.clone(),
                                spans: Vec::new(),
                            }]
                        };
                        scored.push((
                            SearchHit {
                                key: key.clone(),
                                score: m.score.min(120),
                                title_indices: m.indices,
                                snippet: ex,
                                lines,
                                total_hits: 1,
                            },
                            ord_idx,
                        ));
                        continue;
                    }
                }
                if let Some(m) = fq.match_text(&s.project_label) {
                    if m.score >= 20 {
                        let ex = default_excerpt();
                        scored.push((
                            SearchHit {
                                key: key.clone(),
                                score: m.score.min(100),
                                title_indices: Vec::new(),
                                snippet: ex,
                                lines: Vec::new(),
                                total_hits: 1,
                            },
                            ord_idx,
                        ));
                    }
                }
            }
            total_matched = scored.len();
            scored.sort_by_key(|(h, ord)| (std::cmp::Reverse(h.score), *ord));
            scored.truncate(60);
            hits = scored.into_iter().map(|(h, _)| h).collect();
        }
        let dispatch_disk = !q.is_empty() && !self.is_demo;
        if let Some(Modal::Search {
            hits: ref mut slot,
            cursor,
            searching_disk,
            total_matched: ref mut tm,
            ..
        }) = self.modals.last_mut()
        {
            *slot = hits;
            *cursor = 0;
            *searching_disk = dispatch_disk;
            *tm = total_matched;
        }
        if dispatch_disk {
            effects.push(Effect::RunFulltextSearch {
                query: q.to_string(),
            });
        }
    }

    pub fn launch_runtime_choices(&self) -> Vec<crate::app::modal::LaunchRuntimeChoice> {
        let mut choices: Vec<_> = self
            .installed_runtime_ids()
            .map(crate::app::modal::LaunchRuntimeChoice::builtin)
            .collect();
        if let Ok(customs) = corral_core::custom_runtimes::load_effective_custom_runtimes(
            None,
            Some(&self.installed_runtimes),
            false,
        ) {
            for entry in customs {
                let rt = entry.runtime;
                choices.push(crate::app::modal::LaunchRuntimeChoice {
                    label: rt.display_name(),
                    id: rt.id,
                    base_runtime: rt.base_runtime,
                    model: Some(rt.model),
                    effort: rt.effort,
                    is_custom: true,
                });
            }
        }
        choices
    }

    pub fn open_new_session_modal(&mut self) {
        corral_core::model_switch::warm_model_catalogs();
        let runtimes = self.launch_runtime_choices();
        let quick_starts = load_recent_combos(&self.data.sessions, &self.data.order, |rt| {
            runtimes.iter().any(|c| c.id == rt)
        });
        let projects = self.all_project_pairs();
        let preferred_cwd = self
            .current_project_cwd()
            .map(|c| canonical_project_cwd(&c))
            .filter(|c| std::path::Path::new(c).is_dir());
        let mut ns = NewSessionModalState {
            quick_starts,
            quick_cursor: None,
            visible_qs_count: 0,
            project_filter: self.filter_query.clone(),
            projects,
            project_cursor: 0,
            runtimes,
            runtime_cursor: 0,
            column: 0,
            custom_dir_mode: false,
            custom_dir_input: String::new(),
            custom_dir_error: None,
            dir_tree: None,
            custom_runtime_form: None,
            error_msg: None,
        };
        if let Some(pref) = preferred_cwd {
            let filtered = filtered_projects(&ns);
            if let Some(pos) = filtered.iter().position(|(_, cwd)| cwd == &pref) {
                ns.project_cursor = pos;
            }
        }
        self.push_modal(Modal::NewSession(Box::new(ns)));
    }

    pub(in crate::app::state) fn open_custom_runtime_edit_in_ns(
        &self,
        ns: &mut NewSessionModalState,
        rt_idx: usize,
    ) {
        let Some(rt) = ns.runtimes.get(rt_idx) else {
            return;
        };
        if !rt.is_custom {
            return;
        }
        let existing = corral_core::custom_runtimes::find_custom_runtime(None, &rt.id)
            .ok()
            .flatten()
            .unwrap_or_else(|| corral_core::custom_runtimes::CustomRuntime {
                id: rt.id.clone(),
                name: (rt.label != rt.id).then(|| rt.label.clone()),
                base_runtime: rt.base_runtime.clone(),
                model: rt.model.clone().unwrap_or_default(),
                effort: rt.effort.clone(),
                extra_args: Vec::new(),
                enabled: true,
            });
        let bases: Vec<&'static str> = self.installed_runtime_ids().collect();
        if bases.is_empty() {
            return;
        }
        let existing_ids: Vec<String> = ns
            .runtimes
            .iter()
            .filter(|r| r.is_custom)
            .map(|r| r.id.clone())
            .collect();
        ns.runtime_cursor = rt_idx;
        ns.column = 1;
        ns.custom_runtime_form = Some(crate::app::modal::CustomRuntimeFormState::new_edit(
            bases,
            &existing,
            existing_ids,
        ));
        ns.error_msg = None;
    }

    pub(in crate::app::state) fn delete_custom_runtime_in_ns(
        &self,
        ns: &mut NewSessionModalState,
        id: &str,
    ) {
        if let Err(err) = corral_core::custom_runtimes::remove_custom_runtime(None, id) {
            if let Some(form) = ns.custom_runtime_form.as_mut() {
                form.error = Some(err.to_string());
            } else {
                ns.error_msg = Some(err.to_string());
            }
            return;
        }
        let choices = self.launch_runtime_choices();
        ns.runtime_cursor = ns.runtime_cursor.min(choices.len().saturating_sub(1));
        ns.runtimes = choices;
        ns.custom_runtime_form = None;
        ns.error_msg = None;
    }

    pub fn filtered_project_picker_items(&self, query: &str) -> Vec<(String, String)> {
        let q = query.trim();
        if q.is_empty() {
            return self.cached_projects.clone();
        }
        let fq = FuzzyQuery::new(q);
        self.cached_projects
            .iter()
            .filter(|(lbl, cwd)| {
                fq.contains_all_literal(lbl)
                    || fq.contains_all_literal(cwd)
                    || fq.match_text(lbl).is_some()
                    || fq.match_text(cwd).is_some()
            })
            .cloned()
            .collect()
    }

    pub fn agent_picker_items(&self) -> Vec<&'static str> {
        self.installed_runtime_ids().collect()
    }

    pub fn new_pane_menu_items(&self) -> Vec<(String, String, String)> {
        std::iter::once((
            "shell".to_string(),
            "shell".to_string(),
            self.lang.terminal_label().to_string(),
        ))
        .chain(self.launch_runtime_choices().into_iter().map(|c| {
            let lbl = if c.is_custom {
                match c.detail_suffix() {
                    Some(suf) => format!("{} ({suf})", c.label),
                    None => c.label,
                }
            } else {
                c.label
            };
            (c.id, c.base_runtime, lbl)
        }))
        .collect()
    }

    pub fn current_or_fallback_cwd(&self) -> Option<String> {
        self.current_project_cwd()
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            })
            .or_else(|| {
                Some(
                    corral_core::paths::home_dir()
                        .to_string_lossy()
                        .into_owned(),
                )
            })
    }

    pub fn open_actions_modal(&mut self) {
        let Some(key) = self.active_or_selected_key() else {
            return;
        };
        let Some(s) = self.lookup_session(&key) else {
            return;
        };
        let is_shell = s.runtime == "shell";
        let fork_supported = matches!(
            s.runtime.as_str(),
            "claude" | "codex" | "pi" | "opencode" | "cursor"
        );
        let copy_avail = !is_shell && fork_supported;
        let restart_avail = s.hosted_tmux_name.is_some() && !is_shell;
        let corral_id = derive_corral_id(&s.runtime, &s.id);
        let corral_id_avail = !corral_id.is_empty();
        let session_link = corral_core::deep_link::session_link(&s.runtime, &s.id);
        let session_link_avail = !session_link.is_empty();

        let open_pane = self.panes.iter().find(|p| p.session_key == key);
        let cur_mode = open_pane
            .map(|p| p.view_mode)
            .or_else(|| self.session_view_modes.get(&key).copied())
            .unwrap_or(self.default_pane_mode);
        let to_terminal = cur_mode == PaneViewMode::Chat;
        let is_external_live = s.live && s.hosted_tmux_name.is_none();

        let mut choices = vec![ActionChoice::Header("This session".to_string())];
        if !is_shell {
            let switch_avail = !to_terminal || !is_external_live;
            choices.push(ActionChoice::SwitchPaneMode {
                to_terminal,
                available: switch_avail,
                unavailable_text: (!switch_avail)
                    .then(|| self.lang.chat_external_readonly_hint().to_string()),
            });
        }
        choices.extend([
            ActionChoice::ExportJsonl,
            ActionChoice::CopySession {
                available: copy_avail,
                unavailable_text: (!copy_avail).then(|| "not supported".to_string()),
            },
            ActionChoice::RestartSession {
                available: restart_avail,
                unavailable_text: if restart_avail {
                    None
                } else {
                    Some("not hosted".to_string())
                },
            },
            ActionChoice::CopyCorralId {
                corral_id,
                available: corral_id_avail,
                unavailable_text: if corral_id_avail {
                    None
                } else if is_shell {
                    Some("terminal pane".to_string())
                } else {
                    Some("unavailable".to_string())
                },
            },
            ActionChoice::CopySessionLink {
                link: session_link,
                available: session_link_avail,
                unavailable_text: if session_link_avail {
                    None
                } else if is_shell {
                    Some("terminal pane".to_string())
                } else {
                    Some("unavailable".to_string())
                },
            },
            ActionChoice::DeleteSession,
        ]);
        let runtimes: Vec<_> = self.installed_runtime_ids().collect();
        if !runtimes.is_empty() {
            choices.push(ActionChoice::Header(
                "New session from this history".to_string(),
            ));
            choices.extend(runtimes.into_iter().map(|rt| ActionChoice::NewFromHistory {
                runtime: rt.to_string(),
                same_assistant: rt == s.runtime,
            }));
        }
        let cursor = choices
            .iter()
            .position(|c| {
                matches!(
                    c,
                    ActionChoice::SwitchPaneMode {
                        available: true,
                        ..
                    }
                )
            })
            .or_else(|| {
                choices.iter().position(|c| {
                    matches!(
                        c,
                        ActionChoice::NewFromHistory {
                            same_assistant: false,
                            ..
                        }
                    )
                })
            })
            .or_else(|| {
                choices.iter().position(|c| {
                    matches!(
                        c,
                        ActionChoice::NewFromHistory {
                            same_assistant: true,
                            ..
                        }
                    )
                })
            })
            .or_else(|| choices.iter().position(|c| c.is_selectable()))
            .unwrap_or(1);

        self.push_modal(Modal::Actions { choices, cursor });
    }

    pub fn open_delete_modal(&mut self) {
        if matches!(self.base_focus, BaseFocus::Pane(_)) {
            if let Some(key) = self
                .panes
                .get(self.active_pane_idx)
                .map(|p| p.session_key.clone())
            {
                self.push_modal(Modal::ConfirmDelete {
                    target_keys: vec![key],
                    group_name: None,
                });
                return;
            }
        }
        match self.rows.get(self.selected_row).cloned() {
            Some(SidebarRow::GroupCard {
                project_label,
                member_keys,
                ..
            }) if !member_keys.is_empty() => {
                self.push_modal(Modal::ConfirmDelete {
                    target_keys: member_keys,
                    group_name: Some(project_label),
                });
            }
            _ => {
                if let Some(key) = self.active_or_selected_key() {
                    self.push_modal(Modal::ConfirmDelete {
                        target_keys: vec![key],
                        group_name: None,
                    });
                }
            }
        }
    }

    pub fn open_plugins_modal(&mut self, effects: &mut Vec<Effect>) {
        self.push_modal(Modal::Plugins {
            rows: Vec::new(),
            cursor: 0,
            pending_remove: None,
            status: "Loading plugins…".to_string(),
        });
        effects.push(Effect::LoadPlugins);
    }

    pub fn open_quotas_modal(&mut self, effects: &mut Vec<Effect>) {
        if self.is_demo {
            if self.quotas_snapshot.is_none() {
                self.quotas_snapshot = Some(demo_quotas_snapshot());
            }
            self.quotas_loading = false;
            self.quotas_refreshing = false;
            self.quotas_error = None;
        } else {
            if self.quotas_snapshot.is_none() {
                if let Some(cached) = load_cached_quotas() {
                    self.quotas_snapshot = Some(cached);
                }
            }
            self.quotas_loading = self.quotas_snapshot.is_none();
            self.quotas_refreshing = self.quotas_snapshot.is_some();
            self.quotas_error = None;
            effects.push(Effect::LoadQuotas { refresh: false });
        }
        self.push_modal(Modal::Quotas { scroll: 0 });
    }

    pub(super) fn trigger_toggle_pin(&mut self, effects: &mut Vec<Effect>) {
        if self.is_smart_mode_active() {
            return;
        }
        if matches!(self.base_focus, BaseFocus::Pane(_)) {
            if let Some(key) = self
                .panes
                .get(self.active_pane_idx)
                .map(|p| p.session_key.clone())
            {
                if let Some(group_id) = self
                    .data
                    .groups
                    .iter()
                    .find(|g| g.members.iter().any(|m| m == &key))
                    .map(|g| g.group_id.clone())
                {
                    self.toggle_pin_group_id(&group_id, effects);
                } else {
                    self.toggle_pin_session_key(&key, effects);
                }
                return;
            }
        }
        match self.rows.get(self.selected_row).cloned() {
            Some(SidebarRow::GroupCard { group_id, .. }) => {
                self.toggle_pin_group_id(&group_id, effects);
            }
            Some(SidebarRow::SessionCard {
                in_group: Some(group_id),
                ..
            }) => {
                self.toggle_pin_group_id(&group_id, effects);
            }
            _ => {
                let Some(key) = self.active_or_selected_key() else {
                    return;
                };
                self.toggle_pin_session_key(&key, effects);
            }
        }
    }

    fn toggle_pin_group_id(&mut self, group_id: &str, effects: &mut Vec<Effect>) {
        if self.read_only {
            let member_keys: Vec<String> = self
                .data
                .groups
                .iter()
                .find(|g| g.group_id == group_id)
                .map(|g| g.members.clone())
                .unwrap_or_default();
            let any_pin = self
                .data
                .groups
                .iter()
                .find(|g| g.group_id == group_id)
                .is_some_and(|g| g.pinned_at.is_some())
                || member_keys
                    .iter()
                    .any(|k| self.data.pinned_sessions.contains_key(k));
            if any_pin {
                for k in &member_keys {
                    self.data.pinned_sessions.remove(k);
                }
                if let Some(g) = self.data.groups.iter_mut().find(|g| g.group_id == group_id) {
                    g.pinned_at = None;
                }
                self.status_toast = Some("Unpinned group".into());
            } else {
                if let Some(g) = self.data.groups.iter_mut().find(|g| g.group_id == group_id) {
                    g.pinned_at = Some(now_epoch());
                }
                self.status_toast = Some("Pinned group".into());
            }
            self.rebuild_rows(None);
        } else {
            effects.push(Effect::TogglePinGroup(group_id.to_string()));
        }
    }

    fn toggle_pin_session_key(&mut self, key: &str, effects: &mut Vec<Effect>) {
        if key.starts_with("shell:") {
            return;
        }
        if self.read_only {
            if self.data.pinned_sessions.remove(key).is_some() {
                self.status_toast = Some("Unpinned".into());
            } else {
                self.data
                    .pinned_sessions
                    .insert(key.to_string(), now_epoch());
                self.status_toast = Some("Pinned".into());
            }
            self.rebuild_rows(Some(key));
        } else {
            effects.push(Effect::TogglePinSession(key.to_string()));
        }
    }

    pub(super) fn spawn_hosted_effect(
        &mut self,
        runtime: String,
        cwd: String,
        as_split: bool,
        effects: &mut Vec<Effect>,
    ) {
        if self.is_demo {
            self.status_toast = Some(format!("Demo: would launch {runtime} in {cwd}"));
            return;
        }
        let (width, height) = self.default_pane_size();
        let pending_key = format!(
            "__pending__:{runtime}:{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_micros())
                .unwrap_or(0)
        );
        self.open_pending_pane(&pending_key, &runtime, as_split);
        self.status_toast = Some(self.lang.starting_pending(&runtime));
        effects.push(Effect::SpawnHosted {
            pending_key: Some(pending_key),
            runtime,
            cwd,
            width,
            height,
            as_split,
        });
    }

    pub(super) fn resume_session_effect(
        &mut self,
        session: crate::infra::data::SessionItem,
        effects: &mut Vec<Effect>,
    ) {
        if session.live && session.hosted_tmux_name.is_none() {
            self.status_toast = Some("Running in external terminal — preview only".into());
            return;
        }
        if self.is_demo {
            self.status_toast = Some(format!("Demo: would resume {}", session.key));
            return;
        }
        let (width, height) = self.default_pane_size();
        self.status_toast = Some(format!("Resuming {}…", session.runtime));
        effects.push(Effect::ResumeSession {
            session,
            width,
            height,
        });
    }

    pub(super) fn restart_session_effect(
        &mut self,
        session: crate::infra::data::SessionItem,
        effects: &mut Vec<Effect>,
    ) {
        if self.is_demo {
            self.status_toast = Some(format!("Demo: would restart {}", session.key));
            return;
        }
        for p in &mut self.panes {
            if p.session_key == session.key {
                p.restarting = true;
                p.startup_failure = None;
            }
        }
        let (width, height) = self.default_pane_size();
        self.status_toast = Some(format!("Restarting {}…", session.title));
        effects.push(Effect::RestartSession {
            session,
            width,
            height,
        });
    }

    fn prepare_handoff_split(&mut self, source_key: &str) {
        if !self.panes.iter().any(|p| p.session_key == source_key) {
            self.open_single_pane(source_key, false);
        }
    }

    pub(super) fn copy_session_effect(
        &mut self,
        source: crate::infra::data::SessionItem,
        effects: &mut Vec<Effect>,
    ) {
        if self.is_demo {
            self.status_toast = Some(format!("Demo: would fork {}", source.key));
            return;
        }
        self.prepare_handoff_split(&source.key);
        let (width, height) = self.default_pane_size();
        self.status_toast = Some(format!("Forking {} session…", source.runtime));
        effects.push(Effect::CopySession {
            source,
            width,
            height,
        });
    }

    pub(super) fn handoff_session_effect(
        &mut self,
        target_runtime: String,
        source: crate::infra::data::SessionItem,
        effects: &mut Vec<Effect>,
    ) {
        if self.is_demo {
            self.status_toast = Some(format!(
                "Demo: would hand off {} to {target_runtime}",
                source.key
            ));
            return;
        }
        self.prepare_handoff_split(&source.key);
        let (width, height) = self.default_pane_size();
        let messages = self
            .conversations
            .get(&source.key)
            .cloned()
            .unwrap_or_default();
        self.status_toast = Some(format!("Handing off to {target_runtime}…"));
        effects.push(Effect::HandoffSession {
            target_runtime,
            source,
            messages,
            width,
            height,
        });
    }
}

pub fn filtered_projects(ns: &NewSessionModalState) -> Vec<(String, String)> {
    let q = ns.project_filter.trim();
    if q.is_empty() {
        return ns.projects.clone();
    }
    let fq = FuzzyQuery::new(q);
    ns.projects
        .iter()
        .filter(|(label, cwd)| fq.score_only(label).is_some() || fq.score_only(cwd).is_some())
        .cloned()
        .collect()
}

pub fn filtered_model_indices(
    models: &[corral_core::model_switch::ModelOption],
    filter: &str,
) -> Vec<usize> {
    let q = filter.trim();
    if q.is_empty() {
        return (0..models.len()).collect();
    }
    let fq = FuzzyQuery::new(q);
    models
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            let short = crate::app::chat_features::shorten_model_label(&m.label);
            let provider = m.provider.as_deref().unwrap_or("");
            fq.score_only(&m.label).is_some()
                || fq.score_only(&m.id).is_some()
                || fq.score_only(&short).is_some()
                || (!provider.is_empty() && fq.score_only(provider).is_some())
        })
        .map(|(i, _)| i)
        .collect()
}

pub fn sync_effort_cursor(
    models: &[corral_core::model_switch::ModelOption],
    model_idx: Option<usize>,
    preferred_effort: Option<&str>,
    current_effort: Option<&str>,
    prev_cursor: usize,
) -> usize {
    let Some(model) = model_idx.and_then(|i| models.get(i)) else {
        return 0;
    };
    if model.efforts.is_empty() {
        return 0;
    }
    for candidate in [
        preferred_effort,
        current_effort,
        model.default_effort.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(pos) = model
            .efforts
            .iter()
            .position(|e| e.eq_ignore_ascii_case(candidate))
        {
            return pos;
        }
    }
    prev_cursor.min(model.efforts.len() - 1)
}

impl AppState {
    pub(in crate::app::state) fn apply_model_picker_choice(
        &mut self,
        session_key: String,
        model_id: Option<String>,
        effort: Option<String>,
        effects: &mut Vec<Effect>,
    ) {
        if self.is_demo {
            if let Some(info) = self.session_models.get_mut(&session_key) {
                info.model = model_id;
                info.effort = effort;
                if let Some(lbl) = info.format_badge(false) {
                    self.status_toast = Some(format!("Model: {lbl} (demo)"));
                }
            }
        } else if let Some(session) = self.lookup_session(&session_key).cloned() {
            let tmux_name = self
                .panes
                .iter()
                .find(|p| p.session_key == session_key)
                .and_then(|p| p.tmux_name.clone())
                .or_else(|| session.hosted_tmux_name.clone());
            // Optimistic offline-first display: immediately show the chosen
            // model/effort on frame 0 while the switch runs asynchronously.
            let info = self.session_models.entry(session_key).or_default();
            if let Some(ref m) = model_id {
                if info.model.as_deref() != Some(m.as_str()) {
                    info.model = Some(m.clone());
                    if effort.is_none() {
                        info.effort = None;
                    }
                }
            }
            if let Some(ref e) = effort {
                info.effort = Some(e.clone());
            }
            info.switching = true;
            let (width, height) = self.default_pane_size();
            effects.push(Effect::SwitchSessionModel {
                session,
                tmux_name,
                model: model_id,
                effort,
                width,
                height,
            });
        }
    }
}
