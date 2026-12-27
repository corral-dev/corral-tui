use super::*;

impl AppState {
    pub(in crate::app::state) fn handle_modal_key(
        &mut self,
        key: KeyEvent,
        effects: &mut Vec<Effect>,
    ) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc {
            if let Some(Modal::NewSession(ns)) = self.modals.last_mut() {
                if let Some(ref mut form) = ns.custom_runtime_form {
                    if form.step == crate::app::modal::CustomRuntimeStep::PickModel {
                        if form.model_column == 0 && !form.model_filter.is_empty() {
                            form.model_filter.clear();
                            form.model_cursor = 0;
                            form.effort_cursor = 0;
                            form.error = None;
                            return;
                        }
                        if form.model_column == 1 {
                            form.model_column = 0;
                            return;
                        }
                    }
                    if form.step_back() {
                        ns.custom_runtime_form = None;
                    }
                    return;
                }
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
            if let Some(Modal::ModelPicker {
                models,
                model_filter,
                model_cursor,
                effort_cursor,
                current_effort,
                ..
            }) = self.modals.last_mut()
            {
                if !model_filter.is_empty() {
                    let prev_filtered = filtered_model_indices(models, model_filter);
                    let prev_model_idx = prev_filtered.get(*model_cursor).copied();
                    let prev_eff = prev_model_idx
                        .and_then(|mi| models.get(mi))
                        .and_then(|m| m.efforts.get(*effort_cursor))
                        .map(String::as_str);
                    let prev_eff_owned = prev_eff.map(ToOwned::to_owned);
                    model_filter.clear();
                    let next_idx = prev_model_idx
                        .unwrap_or(0)
                        .min(models.len().saturating_sub(1));
                    *model_cursor = next_idx;
                    *effort_cursor = sync_effort_cursor(
                        models,
                        if models.is_empty() {
                            None
                        } else {
                            Some(next_idx)
                        },
                        prev_eff_owned.as_deref(),
                        current_effort.as_deref(),
                        *effort_cursor,
                    );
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
            if let Some(Modal::ToolActivity {
                selected_idx,
                detail_scroll,
                ..
            }) = self.modals.last_mut()
            {
                if selected_idx.is_some() {
                    *selected_idx = None;
                    *detail_scroll = 0;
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
                if ns.custom_runtime_form.is_some() {
                    use crate::app::modal::CustomRuntimeStep;
                    enum CrAction {
                        None,
                        Save,
                        Delete(String),
                    }
                    let action = if let Some(ref mut form) = ns.custom_runtime_form {
                        let mut act = CrAction::None;
                        match form.step {
                            CustomRuntimeStep::PickBase => match key.code {
                                KeyCode::Up | KeyCode::Char('k') if !ctrl => {
                                    form.base_idx = form.base_idx.saturating_sub(1);
                                }
                                KeyCode::Down | KeyCode::Char('j') if !ctrl => {
                                    if form.base_idx + 1 < form.base_runtimes.len() {
                                        form.base_idx += 1;
                                    }
                                }
                                KeyCode::Enter | KeyCode::Right => {
                                    form.enter_pick_model();
                                }
                                _ => {}
                            },
                            CustomRuntimeStep::PickModel => {
                                let filtered =
                                    filtered_model_indices(&form.models, &form.model_filter);
                                let custom_row = form.custom_filter_model(&filtered);
                                let total_left = filtered.len() + usize::from(custom_row.is_some());
                                if form.model_cursor >= total_left {
                                    form.model_cursor = total_left.saturating_sub(1);
                                }
                                let efforts = form.effort_choices_for_current(&filtered);
                                let has_efforts = !efforts.is_empty();
                                if form.model_column == 1 && !has_efforts {
                                    form.model_column = 0;
                                }
                                if form.effort_cursor > efforts.len() {
                                    form.effort_cursor = 0;
                                }

                                match key.code {
                                    KeyCode::Left => {
                                        form.model_column = 0;
                                    }
                                    KeyCode::Char('h') if !ctrl && form.model_column == 1 => {
                                        form.model_column = 0;
                                    }
                                    KeyCode::Right => {
                                        if has_efforts {
                                            form.model_column = 1;
                                        }
                                    }
                                    KeyCode::Tab | KeyCode::BackTab => {
                                        if form.model_column == 0 {
                                            if has_efforts {
                                                form.model_column = 1;
                                            }
                                        } else {
                                            form.model_column = 0;
                                        }
                                    }
                                    KeyCode::Up => {
                                        if form.model_column == 0 {
                                            form.model_cursor = form.model_cursor.saturating_sub(1);
                                            form.effort_cursor = 0;
                                        } else {
                                            form.effort_cursor =
                                                form.effort_cursor.saturating_sub(1);
                                        }
                                    }
                                    KeyCode::Char('k') if !ctrl && form.model_column == 1 => {
                                        form.effort_cursor = form.effort_cursor.saturating_sub(1);
                                    }
                                    KeyCode::Down => {
                                        if form.model_column == 0 {
                                            if form.model_cursor + 1 < total_left {
                                                form.model_cursor += 1;
                                                form.effort_cursor = 0;
                                            }
                                        } else if form.effort_cursor < efforts.len() {
                                            form.effort_cursor += 1;
                                        }
                                    }
                                    KeyCode::Char('j') if !ctrl && form.model_column == 1 => {
                                        if form.effort_cursor < efforts.len() {
                                            form.effort_cursor += 1;
                                        }
                                    }
                                    KeyCode::PageUp if form.model_column == 0 && total_left > 0 => {
                                        form.model_cursor = form.model_cursor.saturating_sub(6);
                                        form.effort_cursor = 0;
                                    }
                                    KeyCode::PageDown
                                        if form.model_column == 0 && total_left > 0 =>
                                    {
                                        form.model_cursor =
                                            (form.model_cursor + 6).min(total_left - 1);
                                        form.effort_cursor = 0;
                                    }
                                    KeyCode::Char('d') | KeyCode::Char('D') if ctrl => {
                                        if let Some(ref eid) = form.editing_id {
                                            act = CrAction::Delete(eid.clone());
                                        }
                                    }
                                    KeyCode::Char('u') | KeyCode::Char('U')
                                        if ctrl && form.model_column == 0 =>
                                    {
                                        form.model_filter.clear();
                                        form.model_cursor = 0;
                                        form.effort_cursor = 0;
                                        form.error = None;
                                    }
                                    KeyCode::Backspace if form.model_column == 0 => {
                                        form.model_filter.pop();
                                        form.model_cursor = 0;
                                        form.effort_cursor = 0;
                                        form.error = None;
                                    }
                                    KeyCode::Char(c) if !ctrl && form.model_column == 0 => {
                                        form.model_filter.push(c);
                                        form.model_cursor = 0;
                                        form.effort_cursor = 0;
                                        form.error = None;
                                    }
                                    KeyCode::Enter => {
                                        if let Some(model_id) =
                                            form.selected_model_id_for_cursor(&filtered)
                                        {
                                            if form.model_column == 0 && has_efforts {
                                                form.model_column = 1;
                                            } else {
                                                let eff = if has_efforts && form.effort_cursor > 0 {
                                                    efforts.get(form.effort_cursor - 1).cloned()
                                                } else {
                                                    None
                                                };
                                                form.commit_model_choice(model_id, eff);
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            CustomRuntimeStep::ConfirmName => match key.code {
                                KeyCode::Enter => {
                                    act = CrAction::Save;
                                }
                                KeyCode::Char('s') | KeyCode::Char('S') if ctrl => {
                                    act = CrAction::Save;
                                }
                                KeyCode::Char('d') | KeyCode::Char('D') if ctrl => {
                                    if let Some(ref eid) = form.editing_id {
                                        act = CrAction::Delete(eid.clone());
                                    }
                                }
                                KeyCode::Char('u') | KeyCode::Char('U')
                                    if ctrl && form.editing_id.is_none() =>
                                {
                                    form.id.clear();
                                    form.id_manually_edited = false;
                                    form.error = None;
                                }
                                KeyCode::Backspace if form.editing_id.is_none() => {
                                    form.id.pop();
                                    form.id_manually_edited = !form.id.trim().is_empty();
                                    form.error = None;
                                }
                                KeyCode::Char(c) if !ctrl && form.editing_id.is_none() => {
                                    form.id.push(c);
                                    form.id_manually_edited = !form.id.trim().is_empty();
                                    form.error = None;
                                }
                                _ => {}
                            },
                        }
                        act
                    } else {
                        CrAction::None
                    };
                    match action {
                        CrAction::Save => {
                            let built = ns
                                .custom_runtime_form
                                .as_ref()
                                .map(|form| form.build_custom_runtime());
                            if let Some(item) = built {
                                match corral_core::custom_runtimes::upsert_custom_runtime(
                                    None, item, true,
                                ) {
                                    Ok(saved) => {
                                        let choices = self.launch_runtime_choices();
                                        let new_idx = choices
                                            .iter()
                                            .position(|c| c.id == saved.id)
                                            .unwrap_or(0);
                                        ns.runtimes = choices;
                                        ns.runtime_cursor = new_idx;
                                        ns.column = 1;
                                        ns.custom_runtime_form = None;
                                        ns.error_msg = None;
                                    }
                                    Err(e) => {
                                        if let Some(ref mut f) = ns.custom_runtime_form {
                                            f.error = Some(e.to_string());
                                        }
                                    }
                                }
                            }
                        }
                        CrAction::Delete(eid) => {
                            self.delete_custom_runtime_in_ns(ns, &eid);
                        }
                        CrAction::None => {}
                    }
                } else if ns.custom_dir_mode {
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
                        KeyCode::Char('r') | KeyCode::Char('R') if ctrl => {
                            let bases: Vec<&'static str> = self.installed_runtime_ids().collect();
                            if !bases.is_empty() {
                                let preferred = ns
                                    .runtimes
                                    .get(ns.runtime_cursor)
                                    .map(|r| r.base_runtime.as_str());
                                let existing_ids: Vec<String> = ns
                                    .runtimes
                                    .iter()
                                    .filter(|r| r.is_custom)
                                    .map(|r| r.id.clone())
                                    .collect();
                                ns.custom_runtime_form =
                                    Some(crate::app::modal::CustomRuntimeFormState::new(
                                        bases,
                                        preferred,
                                        existing_ids,
                                    ));
                                ns.error_msg = None;
                            }
                        }
                        KeyCode::Char('e') | KeyCode::Char('E') if !ctrl && ns.column == 1 => {
                            self.open_custom_runtime_edit_in_ns(ns, ns.runtime_cursor);
                        }
                        KeyCode::Char('d') | KeyCode::Char('D') if ctrl && ns.column == 1 => {
                            let custom_id = ns
                                .runtimes
                                .get(ns.runtime_cursor)
                                .filter(|rt| rt.is_custom)
                                .map(|rt| rt.id.clone());
                            if let Some(id) = custom_id {
                                self.delete_custom_runtime_in_ns(ns, &id);
                            }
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
                            } else {
                                let max_n =
                                    ns.runtimes.len() + usize::from(!ns.runtimes.is_empty());
                                if ns.runtime_cursor + 1 < max_n {
                                    ns.runtime_cursor += 1;
                                }
                            }
                        }
                        KeyCode::Enter => {
                            ns.error_msg = None;
                            if let Some(qi) = ns.quick_cursor {
                                if let Some(combo) = ns.quick_starts.get(qi).cloned() {
                                    if !Path::new(&combo.cwd).is_dir() {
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
                            } else if ns.column == 1
                                && !ns.runtimes.is_empty()
                                && ns.runtime_cursor >= ns.runtimes.len()
                            {
                                let bases: Vec<&'static str> =
                                    self.installed_runtime_ids().collect();
                                if !bases.is_empty() {
                                    let preferred = ns
                                        .runtimes
                                        .get(ns.runtime_cursor)
                                        .map(|r| r.base_runtime.as_str());
                                    let existing_ids: Vec<String> = ns
                                        .runtimes
                                        .iter()
                                        .filter(|r| r.is_custom)
                                        .map(|r| r.id.clone())
                                        .collect();
                                    ns.custom_runtime_form =
                                        Some(crate::app::modal::CustomRuntimeFormState::new(
                                            bases,
                                            preferred,
                                            existing_ids,
                                        ));
                                    ns.error_msg = None;
                                }
                            } else if let Some(rt) = ns.runtimes.get(ns.runtime_cursor) {
                                let filtered = filtered_projects(ns);
                                if let Some((_, cwd)) = filtered.get(ns.project_cursor).cloned() {
                                    if !Path::new(&cwd).is_dir() {
                                        ns.error_msg = Some(format!("Directory not found: {cwd}"));
                                    } else {
                                        keep_modal = false;
                                        self.spawn_hosted_effect(
                                            rt.id.clone(),
                                            cwd,
                                            false,
                                            effects,
                                        );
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
                                        ActionChoice::SwitchPaneMode {
                                            to_terminal,
                                            available,
                                            ..
                                        } => {
                                            if available {
                                                let idx = self.active_pane_idx;
                                                let target = if to_terminal {
                                                    PaneViewMode::Terminal
                                                } else {
                                                    PaneViewMode::Chat
                                                };
                                                self.set_pane_view_mode(idx, target, effects);
                                            }
                                        }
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
                                        ActionChoice::CopySessionLink { link, .. } => {
                                            if !link.is_empty() {
                                                effects.push(Effect::CopyClipboard(link.clone()));
                                                self.status_toast =
                                                    Some("Copied session link".to_string());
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
                        KeyCode::Down | KeyCode::Char('j') if *cursor + 1 < rows.len() => {
                            *cursor += 1;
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
                        KeyCode::Char('o') | KeyCode::Char('O') => {
                            if let Some(row) = rows.get(*cursor) {
                                if row.kind == crate::app::modal::PluginRowKind::Installed
                                    && row.enabled
                                    && (row.name == "subswap"
                                        || row.commands.iter().any(|c| c == "quotas"))
                                {
                                    keep_modal = false;
                                    self.open_quotas_modal(effects);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Modal::AgentPicker { cursor } => {
                let items = self.agent_picker_items();
                match key.code {
                    KeyCode::Up => *cursor = cursor.saturating_sub(1),
                    KeyCode::Down if *cursor < items.len() => {
                        *cursor += 1;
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
                    KeyCode::Down if *cursor < proj_len => {
                        *cursor += 1;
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
                    KeyCode::Down | KeyCode::Char('j') if *cursor + 1 < items.len() => {
                        *cursor += 1;
                    }
                    KeyCode::Enter => {
                        keep_modal = false;
                        if let Some((rt_id, _, _)) = items.get(*cursor) {
                            if rt_id == "shell" {
                                if let Some(cwd) = self.current_or_fallback_cwd() {
                                    self.spawn_hosted_effect(rt_id.clone(), cwd, true, effects);
                                }
                            } else if let Some(cwd) = self.current_project_cwd() {
                                self.spawn_hosted_effect(rt_id.clone(), cwd, true, effects);
                            } else {
                                self.open_new_session_modal();
                            }
                        }
                    }
                    _ => {}
                }
            }
            Modal::Settings { ref mut cursor } => {
                let coco_idx = self.settings_coco_row_index();
                let settings_count = coco_idx + 1;
                match key.code {
                    KeyCode::Up => *cursor = cursor.saturating_sub(1),
                    KeyCode::Down if *cursor + 1 < settings_count => {
                        *cursor += 1;
                    }
                    KeyCode::Left | KeyCode::Right if *cursor == 0 => {
                        self.toggle_theme(effects);
                    }
                    KeyCode::Right if *cursor == 1 => {
                        self.modals.push(modal);
                        self.open_language_picker_modal();
                        return;
                    }
                    KeyCode::Left | KeyCode::Right if *cursor == 2 => {
                        self.toggle_default_pane_mode(effects);
                    }
                    KeyCode::Left | KeyCode::Right if *cursor == 3 => {
                        self.toggle_show_agent_activity(effects);
                    }
                    KeyCode::Left | KeyCode::Right if *cursor == 4 => {
                        self.toggle_auto_collapse_completed_turns(effects);
                    }
                    KeyCode::Left | KeyCode::Right if *cursor == coco_idx => {
                        self.toggle_coco_enabled(effects);
                    }
                    KeyCode::Enter | KeyCode::Char(' ') => match *cursor {
                        0 => self.toggle_theme(effects),
                        1 => {
                            self.modals.push(modal);
                            self.open_language_picker_modal();
                            return;
                        }
                        2 => self.toggle_default_pane_mode(effects),
                        3 => self.toggle_show_agent_activity(effects),
                        4 => self.toggle_auto_collapse_completed_turns(effects),
                        5 => {
                            keep_modal = false;
                            self.open_plugins_modal(effects);
                        }
                        6 if self.quotas_available => {
                            keep_modal = false;
                            self.open_quotas_modal(effects);
                        }
                        idx if idx == coco_idx => {
                            self.toggle_coco_enabled(effects);
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            Modal::ToolActivity {
                ref tools,
                ref mut cursor,
                ref mut selected_idx,
                ref mut detail_scroll,
                max_detail_scroll,
            } => {
                if let Some(si) = *selected_idx {
                    match key.code {
                        KeyCode::Up | KeyCode::Char('k') => {
                            *detail_scroll = detail_scroll.saturating_sub(1);
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            *detail_scroll =
                                detail_scroll.saturating_add(1).min(*max_detail_scroll);
                        }
                        KeyCode::PageUp => {
                            *detail_scroll = detail_scroll.saturating_sub(10);
                        }
                        KeyCode::PageDown => {
                            *detail_scroll =
                                detail_scroll.saturating_add(10).min(*max_detail_scroll);
                        }
                        KeyCode::Home | KeyCode::Char('g') => *detail_scroll = 0,
                        KeyCode::End | KeyCode::Char('G') => *detail_scroll = *max_detail_scroll,
                        KeyCode::Backspace | KeyCode::Left => {
                            *selected_idx = None;
                            *detail_scroll = 0;
                        }
                        KeyCode::Char('y') => {
                            if let Some(t) = tools.get(si) {
                                let mut copied = format!("{} — {}", t.name, t.summary);
                                if !t.detail.is_empty() {
                                    copied.push_str(
                                        "

Input:
",
                                    );
                                    copied.push_str(&t.detail);
                                }
                                if !t.output.is_empty() {
                                    copied.push_str(
                                        "

Output:
",
                                    );
                                    copied.push_str(&t.output);
                                }
                                effects.push(Effect::CopyClipboard(copied));
                                self.status_toast = Some("Copied tool detail (OSC 52)".into());
                            }
                        }
                        _ => {}
                    }
                } else {
                    match key.code {
                        KeyCode::Up | KeyCode::Char('k') => {
                            *cursor = cursor.saturating_sub(1);
                        }
                        KeyCode::Down | KeyCode::Char('j') if *cursor + 1 < tools.len() => {
                            *cursor += 1;
                        }
                        KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right
                            if !tools.is_empty() =>
                        {
                            *selected_idx = Some((*cursor).min(tools.len() - 1));
                            *detail_scroll = 0;
                        }
                        KeyCode::Char('y') => {
                            if let Some(t) = tools.get(*cursor) {
                                let text = if t.summary.is_empty() {
                                    t.name.clone()
                                } else {
                                    format!("{}: {}", t.name, t.summary)
                                };
                                effects.push(Effect::CopyClipboard(text));
                                self.status_toast = Some("Copied tool step (OSC 52)".into());
                            }
                        }
                        _ => {}
                    }
                }
            }
            Modal::ModelPicker {
                ref session_key,
                runtime: _,
                ref models,
                ref mut model_filter,
                ref mut model_cursor,
                ref mut effort_cursor,
                ref mut column,
                current_model: _,
                ref current_effort,
            } => {
                let mut chosen: Option<(String, Option<String>, Option<String>)> = None;
                let filtered = filtered_model_indices(models, model_filter);
                if *model_cursor >= filtered.len() {
                    *model_cursor = filtered.len().saturating_sub(1);
                }
                let cur_model_idx = filtered.get(*model_cursor).copied();
                let cur_efforts_len = cur_model_idx
                    .and_then(|mi| models.get(mi))
                    .map_or(0, |m| m.efforts.len());
                let cur_has_efforts = cur_efforts_len > 0;
                if *column == 1 && !cur_has_efforts {
                    *column = 0;
                }
                let cur_eff_str = cur_model_idx
                    .and_then(|mi| models.get(mi))
                    .and_then(|m| m.efforts.get(*effort_cursor))
                    .cloned();

                match key.code {
                    KeyCode::Left => {
                        *column = 0;
                    }
                    KeyCode::Right => {
                        if cur_has_efforts {
                            *column = 1;
                        }
                    }
                    KeyCode::Tab | KeyCode::BackTab => {
                        if *column == 0 {
                            if cur_has_efforts {
                                *column = 1;
                            }
                        } else {
                            *column = 0;
                        }
                    }
                    KeyCode::Char('h') if !ctrl && *column == 1 => {
                        *column = 0;
                    }
                    KeyCode::Up => {
                        if *column == 0 {
                            *model_cursor = model_cursor.saturating_sub(1);
                            let next_idx = filtered.get(*model_cursor).copied();
                            *effort_cursor = sync_effort_cursor(
                                models,
                                next_idx,
                                cur_eff_str.as_deref(),
                                current_effort.as_deref(),
                                *effort_cursor,
                            );
                        } else {
                            *effort_cursor = effort_cursor.saturating_sub(1);
                        }
                    }
                    KeyCode::Char('k') if !ctrl && *column == 1 => {
                        *effort_cursor = effort_cursor.saturating_sub(1);
                    }
                    KeyCode::Down => {
                        if *column == 0 {
                            if *model_cursor + 1 < filtered.len() {
                                *model_cursor += 1;
                                let next_idx = filtered.get(*model_cursor).copied();
                                *effort_cursor = sync_effort_cursor(
                                    models,
                                    next_idx,
                                    cur_eff_str.as_deref(),
                                    current_effort.as_deref(),
                                    *effort_cursor,
                                );
                            }
                        } else if *effort_cursor + 1 < cur_efforts_len {
                            *effort_cursor += 1;
                        }
                    }
                    KeyCode::Char('j') if !ctrl && *column == 1 => {
                        if *effort_cursor + 1 < cur_efforts_len {
                            *effort_cursor += 1;
                        }
                    }
                    KeyCode::PageUp => {
                        if *column == 0 && !filtered.is_empty() {
                            *model_cursor = model_cursor.saturating_sub(6);
                            let next_idx = filtered.get(*model_cursor).copied();
                            *effort_cursor = sync_effort_cursor(
                                models,
                                next_idx,
                                cur_eff_str.as_deref(),
                                current_effort.as_deref(),
                                *effort_cursor,
                            );
                        }
                    }
                    KeyCode::PageDown => {
                        if *column == 0 && !filtered.is_empty() {
                            *model_cursor = (*model_cursor + 6).min(filtered.len() - 1);
                            let next_idx = filtered.get(*model_cursor).copied();
                            *effort_cursor = sync_effort_cursor(
                                models,
                                next_idx,
                                cur_eff_str.as_deref(),
                                current_effort.as_deref(),
                                *effort_cursor,
                            );
                        }
                    }
                    KeyCode::Enter => {
                        if let Some(m) = cur_model_idx.and_then(|mi| models.get(mi)) {
                            if *column == 0 && !m.efforts.is_empty() {
                                *column = 1;
                            } else {
                                let eff = m.efforts.get(*effort_cursor).cloned();
                                chosen = Some((session_key.clone(), Some(m.id.clone()), eff));
                            }
                        }
                    }
                    KeyCode::Backspace if *column == 0 => {
                        model_filter.pop();
                        let new_filtered = filtered_model_indices(models, model_filter);
                        *model_cursor = 0;
                        let next_idx = new_filtered.first().copied();
                        *effort_cursor = sync_effort_cursor(
                            models,
                            next_idx,
                            cur_eff_str.as_deref(),
                            current_effort.as_deref(),
                            0,
                        );
                    }
                    KeyCode::Char(c) if !ctrl && *column == 0 => {
                        model_filter.push(c);
                        let new_filtered = filtered_model_indices(models, model_filter);
                        *model_cursor = 0;
                        let next_idx = new_filtered.first().copied();
                        *effort_cursor = sync_effort_cursor(
                            models,
                            next_idx,
                            cur_eff_str.as_deref(),
                            current_effort.as_deref(),
                            0,
                        );
                    }
                    _ => {}
                }
                if let Some((sk, model_id, effort)) = chosen {
                    keep_modal = false;
                    self.apply_model_picker_choice(sk, model_id, effort, effects);
                }
            }
            Modal::LanguagePicker { ref mut cursor } => {
                let count = crate::core::i18n::UiLangPref::ALL.len();
                match key.code {
                    KeyCode::Up => *cursor = cursor.saturating_sub(1),
                    KeyCode::Down if *cursor + 1 < count => {
                        *cursor += 1;
                    }
                    KeyCode::Enter | KeyCode::Char(' ') => {
                        if let Some(&pref) = crate::core::i18n::UiLangPref::ALL.get(*cursor) {
                            self.set_language_pref(pref, effects);
                        }
                        keep_modal = false;
                    }
                    _ => {}
                }
            }
            Modal::Quotas { ref mut scroll } => match key.code {
                KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => {
                    *scroll = scroll.saturating_add(1).min(self.quotas_max_scroll);
                }
                KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                KeyCode::PageDown => {
                    *scroll = scroll.saturating_add(10).min(self.quotas_max_scroll);
                }
                KeyCode::Home => *scroll = 0,
                KeyCode::End => *scroll = self.quotas_max_scroll,
                KeyCode::Char('r') | KeyCode::Char('R')
                    if !self.is_demo && !self.quotas_loading && !self.quotas_refreshing =>
                {
                    if self.quotas_snapshot.is_none() {
                        self.quotas_loading = true;
                    } else {
                        self.quotas_refreshing = true;
                    }
                    self.quotas_error = None;
                    effects.push(Effect::LoadQuotas { refresh: true });
                }
                KeyCode::Char('c') | KeyCode::Char('C')
                    if self.quotas_snapshot.is_none()
                        && self.quotas_error.as_ref().is_some_and(|(reason, _)| {
                            reason == "subswap_not_installed" || reason == "subswap_unavailable"
                        }) =>
                {
                    effects.push(Effect::CopyClipboard(SUBSWAP_INSTALL_CMD.to_string()));
                    self.status_toast = Some(self.lang.quotas_copied_install_toast().into());
                }
                _ => {}
            },
            Modal::CocoMemory {
                ref records,
                ref mut query,
                ref mut cursor,
                ref mut status,
            } => {
                let q_low = query.trim().to_ascii_lowercase();
                let filtered: Vec<String> = records
                    .iter()
                    .filter(|r| {
                        q_low.is_empty()
                            || r.id.to_ascii_lowercase().contains(&q_low)
                            || r.content.to_ascii_lowercase().contains(&q_low)
                            || r.kind.as_str().to_ascii_lowercase().contains(&q_low)
                    })
                    .map(|r| r.id.clone())
                    .collect();
                match key.code {
                    KeyCode::Up | KeyCode::Char('k')
                        if key.code == KeyCode::Up || query.is_empty() =>
                    {
                        *cursor = cursor.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j')
                        if key.code == KeyCode::Down || query.is_empty() =>
                    {
                        if !filtered.is_empty() {
                            *cursor = (*cursor + 1).min(filtered.len() - 1);
                        }
                    }
                    KeyCode::Backspace => {
                        query.pop();
                        *cursor = 0;
                    }
                    KeyCode::Char('x') | KeyCode::Delete
                        if (key.code == KeyCode::Delete || query.is_empty())
                            && !self.is_demo
                            && !self.read_only =>
                    {
                        if let Some(id) = filtered.get(*cursor).cloned() {
                            *status = format!("Removing {id}…");
                            effects.push(Effect::DeleteCocoMemory(id));
                        }
                    }
                    KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                        query.push(c);
                        *cursor = 0;
                    }
                    _ => {}
                }
            }
            Modal::CocoJobs {
                ref jobs,
                ref mut cursor,
                ref mut status,
            } => match key.code {
                KeyCode::Up | KeyCode::Char('k') => *cursor = cursor.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => {
                    if !jobs.is_empty() {
                        *cursor = (*cursor + 1).min(jobs.len() - 1);
                    }
                }
                KeyCode::Char('x') | KeyCode::Delete if !self.is_demo && !self.read_only => {
                    if let Some(job) = jobs.get(*cursor) {
                        if job.is_active() {
                            *status = format!("Canceling {}…", job.job_id);
                            effects.push(Effect::CancelCocoJob(job.job_id.clone()));
                        }
                    }
                }
                _ => {}
            },
            Modal::ImageViewer { ref open_path, .. } => match key.code {
                KeyCode::Char('q') | KeyCode::Enter | KeyCode::Char(' ') => keep_modal = false,
                KeyCode::Char('o') | KeyCode::Char('O') => {
                    if let Some(path) = open_path.clone() {
                        effects.push(Effect::OpenExternalPath(path));
                    }
                }
                _ => {}
            },
        }

        if keep_modal {
            self.modals.push(modal);
        }
    }
}
