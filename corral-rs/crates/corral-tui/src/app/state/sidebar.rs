use super::*;

pub fn canonical_project_cwd(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        String::new()
    } else {
        trimmed.to_string()
    }
}

pub fn shorten_home_path(path: &str) -> String {
    let home = corral_core::paths::home_dir();
    let home_str = home.to_string_lossy();
    let h = home_str.trim_end_matches(['/', '\\']);
    if !h.is_empty() {
        if path == h {
            return "~".to_string();
        }
        if let Some(rest) = path.strip_prefix(&format!("{h}/")) {
            return format!("~/{rest}");
        }
        if let Some(rest) = path.strip_prefix(&format!("{h}\\")) {
            return format!("~\\{rest}");
        }
    }
    path.to_string()
}

pub fn head_truncate_path(path: &str, max_width: usize) -> String {
    let short = shorten_home_path(path);
    if max_width == 0 {
        return String::new();
    }
    let w: usize = short
        .chars()
        .map(|c| UnicodeWidthChar::width(c).unwrap_or(0))
        .sum();
    if w <= max_width {
        return short;
    }
    if max_width == 1 {
        return "…".to_string();
    }
    let chars: Vec<char> = short.chars().collect();
    let mut kept = Vec::new();
    let mut used = 1usize; // leading '…'
    for &c in chars.iter().rev() {
        let cw = UnicodeWidthChar::width(c).unwrap_or(0);
        if used + cw > max_width {
            break;
        }
        used += cw;
        kept.push(c);
    }
    kept.reverse();
    let mut out = String::from("…");
    for c in kept {
        out.push(c);
    }
    out
}

pub(crate) fn sidebar_row_anim_keys(rows: &[SidebarRow]) -> Vec<String> {
    let mut out = Vec::with_capacity(rows.len());
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut current_smart: Option<String> = None;
    for (i, row) in rows.iter().enumerate() {
        let base = match row {
            SidebarRow::CocoPinned => "coco:pinned".to_string(),
            SidebarRow::GroupCard { group_id, .. } => format!("group:{group_id}"),
            SidebarRow::SessionCard { session_key, .. } => format!("session:{session_key}"),
            SidebarRow::Separator { label } => format!("separator:{label}"),
            SidebarRow::OlderStack { .. } => "older-stack".to_string(),
            SidebarRow::SmartSectionHeader { section_id, .. } => {
                current_smart = Some(section_id.clone());
                format!("smart.header:{section_id}")
            }
            SidebarRow::Divider => {
                let next = rows[i + 1..]
                    .iter()
                    .find_map(|r| match r {
                        SidebarRow::SmartSectionHeader { section_id, .. } => {
                            Some(section_id.clone())
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| format!("end-{i}"));
                format!("smart.divider:{next}")
            }
            SidebarRow::Spacer => format!(
                "smart.spacer:{}",
                current_smart.as_deref().unwrap_or("root")
            ),
        };
        let count = seen.entry(base.clone()).or_insert(0);
        *count += 1;
        if *count == 1 {
            out.push(base);
        } else {
            out.push(format!("{base}#{count}"));
        }
    }
    out
}

impl AppState {
    pub fn has_sidebar_animation(&self) -> bool {
        self.sidebar_animation.is_some()
    }

    /// Advances/clears the brief sidebar transition clock. Returns true while the
    /// animation was active so the caller can schedule one final dirty frame.
    pub fn advance_sidebar_animation_at(&mut self, now: std::time::Instant) -> bool {
        let Some(anim) = self.sidebar_animation.as_ref() else {
            return false;
        };
        if now.saturating_duration_since(anim.started_at) >= anim.duration {
            self.sidebar_animation = None;
        }
        true
    }

    pub fn rebuild_rows_without_animation(&mut self, keep_key: Option<&str>) {
        self.suppress_sidebar_animation_next = true;
        self.rebuild_rows(keep_key);
    }

    /// Returns true when background structural sidebar rebuilds must defer
    /// because the pointer is hovering over the populated list viewport.
    pub fn should_freeze_sidebar(&self) -> bool {
        self.hovering_sidebar
            && self.sidebar_visible
            && self.modals.is_empty()
            && !self.update_panel_visible
            && !self.rows.is_empty()
    }

    /// Defers background structural sidebar rebuilds while the pointer hovers
    /// inside the sidebar list so rows never shift under the user's cursor.
    /// In-place session metadata (`self.data.sessions`) remains live and renders
    /// fresh on each frame; deferred structural mutations flush on pointer exit
    /// or immediately on any explicit user action.
    pub fn rebuild_rows_background(&mut self, keep_key: Option<&str>, without_animation: bool) {
        if self.should_freeze_sidebar() {
            self.sidebar_rebuild_deferred = true;
            if let Some(k) = keep_key {
                self.sidebar_deferred_keep_key = Some(k.to_string());
            }
            return;
        }
        if without_animation {
            self.rebuild_rows_without_animation(keep_key);
        } else {
            self.rebuild_rows(keep_key);
        }
    }

    /// Substitutes a provisional key with its canonical key inside the currently
    /// frozen `self.rows` slots so a migrated session never turns blank while
    /// the pointer hovers over the sidebar.
    pub(crate) fn migrate_frozen_row_key(&mut self, old_k: &str, new_k: &str) {
        if old_k == new_k {
            return;
        }
        if self.sidebar_deferred_keep_key.as_deref() == Some(old_k) {
            self.sidebar_deferred_keep_key = Some(new_k.to_string());
        }
        for row in &mut self.rows {
            match row {
                SidebarRow::SessionCard { session_key, .. } => {
                    if session_key == old_k {
                        *session_key = new_k.to_string();
                    }
                }
                SidebarRow::GroupCard { member_keys, .. } => {
                    for k in member_keys.iter_mut() {
                        if k == old_k {
                            *k = new_k.to_string();
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Updates pointer-hover state over the sidebar container and flushes any
    /// deferred background structural rebuild when the pointer exits.
    pub fn set_hovering_sidebar(&mut self, hovering: bool) -> bool {
        if hovering == self.hovering_sidebar {
            return false;
        }
        self.hovering_sidebar = hovering;
        if !hovering && self.sidebar_rebuild_deferred {
            self.sidebar_rebuild_deferred = false;
            let keep = self.sidebar_deferred_keep_key.take();
            let deferred_scroll = self.sidebar_deferred_scroll_to_selected;
            self.sidebar_deferred_scroll_to_selected = false;
            self.rebuild_rows(keep.as_deref());
            if deferred_scroll {
                self.scroll_to_selected = true;
            }
            self.dirty = true;
            return true;
        }
        false
    }

    /// Updates pointer-hover state over `Modal::Search` result items and flushes
    /// any deferred disk-search re-sorting when the pointer exits.
    pub fn set_hovering_search_results(&mut self, hovering: bool) -> bool {
        if hovering == self.hovering_search_results {
            return false;
        }
        self.hovering_search_results = hovering;
        if !hovering {
            return self.flush_deferred_search_results();
        }
        false
    }

    pub(crate) fn flush_deferred_search_results(&mut self) -> bool {
        let Some(deferred) = self.deferred_search_results.take() else {
            return false;
        };
        if let Some(Modal::Search {
            query,
            hits,
            cursor,
            searching_disk,
            total_matched,
            index_progress,
        }) = self.modals.last_mut()
        {
            if query.trim() == deferred.query.trim() {
                *hits = deferred.hits;
                *total_matched = deferred.total_matched;
                *index_progress = deferred.index_progress;
                if *cursor >= hits.len() {
                    *cursor = 0;
                }
                *searching_disk = false;
                self.dirty = true;
                return true;
            }
        }
        false
    }

    pub fn installed_runtime_ids(&self) -> impl Iterator<Item = &'static str> + '_ {
        corral_core::control::installed_runtime_ids(&self.installed_runtimes)
    }

    pub fn runtime_is_visible(&self, runtime: &str) -> bool {
        runtime == "shell" || self.installed_runtimes.get(runtime) == Some(&true)
    }

    pub fn lookup_session(&self, key: &str) -> Option<&SessionItem> {
        self.data
            .sessions
            .get(key)
            .or_else(|| self.extra_search_sessions.get(key))
            .or_else(|| self.smart_fallback_sessions.get(key))
            .filter(|s| self.runtime_is_visible(&s.runtime))
    }

    pub fn session_matches_project_filter(&self, s: &SessionItem) -> bool {
        if self.project_filters.is_empty() {
            return true;
        }
        let canon = canonical_project_cwd(&s.cwd);
        if !canon.is_empty() && self.project_filters.contains(&canon) {
            return true;
        }
        self.project_filters.contains(&s.project_label)
    }

    pub fn queue_sidebar_catalog_search(&self, effects: &mut Vec<Effect>) {
        let q = self.filter_query.trim();
        if !q.is_empty() && !self.is_demo {
            effects.push(Effect::RunSidebarCatalogSearch {
                query: q.to_string(),
            });
        }
    }

    pub fn visible_session_entries(&self) -> Vec<(String, Vec<usize>)> {
        let q = self.filter_query.trim();
        if q.is_empty() {
            let mut out = Vec::with_capacity(self.data.order.len());
            for key in &self.data.order {
                if self.tombstones.contains(key) {
                    continue;
                }
                let Some(s) = self.lookup_session(key) else {
                    continue;
                };
                if !self.runtime_filters.is_empty() && !self.runtime_filters.contains(&s.runtime) {
                    continue;
                }
                if !self.session_matches_project_filter(s) {
                    continue;
                }
                match self.quick_filter {
                    QuickFilterMode::Off => {}
                    QuickFilterMode::Focus => {
                        if !s.needs_attention {
                            continue;
                        }
                    }
                    QuickFilterMode::Active => {
                        if !matches!(s.dot, AttentionDot::Waiting | AttentionDot::Working) {
                            continue;
                        }
                    }
                }
                out.push((key.clone(), Vec::new()));
            }
            return out;
        }

        let fq = FuzzyQuery::new(q);
        let mut out: Vec<(String, i32, Vec<usize>)> = Vec::new();
        let all_keys = self.data.order.iter().chain(self.extra_search_order.iter());
        let mut seen_keys: HashSet<&str> = HashSet::new();
        for key in all_keys {
            if !seen_keys.insert(key.as_str()) || self.tombstones.contains(key) {
                continue;
            }
            let Some(s) = self.lookup_session(key) else {
                continue;
            };
            if !self.runtime_filters.is_empty() && !self.runtime_filters.contains(&s.runtime) {
                continue;
            }
            if !self.session_matches_project_filter(s) {
                continue;
            }
            match self.quick_filter {
                QuickFilterMode::Off => {}
                QuickFilterMode::Focus => {
                    if !s.needs_attention {
                        continue;
                    }
                }
                QuickFilterMode::Active => {
                    if !matches!(s.dot, AttentionDot::Waiting | AttentionDot::Working) {
                        continue;
                    }
                }
            }
            if let Some(m) = fq.match_text(&s.title) {
                out.push((key.clone(), m.score + 50, m.indices));
            } else if let Some(score) = fq.score_fields(&[&s.project_label, &s.runtime, &s.cwd]) {
                out.push((key.clone(), score, Vec::new()));
            } else if self.extra_search_sessions.contains_key(key) {
                out.push((key.clone(), 1, Vec::new()));
            }
        }
        out.sort_by_key(|a| std::cmp::Reverse(a.1));
        out.into_iter().map(|(k, _, idx)| (k, idx)).collect()
    }

    pub fn visible_session_keys(&self) -> Vec<String> {
        self.visible_session_entries()
            .into_iter()
            .map(|(k, _)| k)
            .collect()
    }

    pub fn refresh_cached_projects(&mut self) {
        let mut seen_cwd: HashSet<String> = HashSet::new();
        let mut raw: Vec<(String, String)> = Vec::new();
        let mut label_counts: HashMap<String, usize> = HashMap::new();
        for key in &self.data.order {
            if let Some(s) = self.lookup_session(key) {
                let canon = canonical_project_cwd(&s.cwd);
                let id_key = if !canon.is_empty() {
                    canon.clone()
                } else {
                    s.project_label.clone()
                };
                if seen_cwd.insert(id_key.clone()) {
                    *label_counts.entry(s.project_label.clone()).or_insert(0) += 1;
                    raw.push((s.project_label.clone(), id_key));
                }
            }
        }
        self.cached_projects = raw
            .into_iter()
            .map(|(lbl, cwd)| {
                let disamb =
                    if label_counts.get(&lbl).copied().unwrap_or(0) > 1 && cwd.starts_with('/') {
                        let parent = std::path::Path::new(&cwd)
                            .parent()
                            .and_then(|p| p.file_name())
                            .and_then(|n| n.to_str())
                            .filter(|s| !s.is_empty());
                        match parent {
                            Some(p) => format!("{lbl} ({p}/{lbl})"),
                            None => format!("{lbl} ({})", shorten_home_path(&cwd)),
                        }
                    } else {
                        lbl
                    };
                (disamb, cwd)
            })
            .collect();
    }

    pub fn all_projects(&self) -> Vec<String> {
        self.cached_projects
            .iter()
            .map(|(lbl, _)| lbl.clone())
            .collect()
    }

    pub fn project_chip_display(&self, filter_val: &str) -> String {
        if let Some((lbl, _)) = self
            .cached_projects
            .iter()
            .find(|(_, cwd)| cwd == filter_val)
        {
            return lbl.clone();
        }
        filter_val
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(filter_val)
            .to_string()
    }

    pub fn all_project_pairs(&self) -> Vec<(String, String)> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        if let Ok(cur) = std::env::current_dir() {
            let canon = canonical_project_cwd(&cur.to_string_lossy());
            if canon.starts_with('/') && seen.insert(canon.clone()) {
                let label = cur
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("current")
                    .to_string();
                out.push((label, canon));
            }
        }
        for key in &self.data.order {
            if let Some(s) = self.lookup_session(key) {
                let canon = canonical_project_cwd(&s.cwd);
                if canon.starts_with('/') && seen.insert(canon.clone()) {
                    out.push((s.project_label.clone(), canon));
                }
            }
        }
        out
    }

    pub fn current_project_cwd(&self) -> Option<String> {
        let key = self.active_or_selected_key()?;
        self.lookup_session(&key)
            .map(|s| s.cwd.clone())
            .filter(|c| c.starts_with('/'))
    }

    pub fn active_or_selected_key(&self) -> Option<String> {
        self.panes
            .get(self.active_pane_idx)
            .map(|p| p.session_key.clone())
            .or_else(|| self.selected_session_key())
    }

    pub fn shows_coco_pinned(&self) -> bool {
        if !self.coco_enabled {
            return false;
        }
        let q = self.filter_query.trim().to_ascii_lowercase();
        q.is_empty() || "coco".contains(&q)
    }

    pub fn open_coco(&mut self, effects: &mut Vec<Effect>) {
        if !self.coco_enabled {
            return;
        }
        self.coco.active = true;
        self.coco.chat_focus = ChatFocus::Composer;
        self.coco.summary.unread = false;
        self.coco.stick_bottom = true;
        self.coco.scroll_offset = usize::MAX;
        self.base_focus = BaseFocus::Coco;
        if let Some(pos) = self
            .rows
            .iter()
            .position(|r| matches!(r, SidebarRow::CocoPinned))
        {
            self.selected_row = pos;
        }
        if !self.is_demo && !self.read_only {
            effects.push(Effect::MarkCocoRead);
        }
        effects.push(Effect::LoadCocoState);
        self.dirty = true;
    }

    pub fn close_coco_surface(&mut self) {
        self.coco.active = false;
        if self.base_focus == BaseFocus::Coco {
            self.base_focus = BaseFocus::Sidebar;
        }
        self.dirty = true;
    }

    pub fn selected_session_key(&self) -> Option<String> {
        match self.rows.get(self.selected_row) {
            Some(SidebarRow::SessionCard { session_key, .. }) => Some(session_key.clone()),
            Some(SidebarRow::GroupCard { member_keys, .. }) => member_keys.first().cloned(),
            _ => None,
        }
    }

    pub fn delete_session_optimistic(&mut self, key: &str) -> Option<String> {
        self.tombstones.insert(key.to_string());
        let tmux_name = self
            .data
            .sessions
            .remove(key)
            .and_then(|s| s.hosted_tmux_name);
        self.extra_search_sessions.remove(key);
        self.smart_fallback_sessions.remove(key);
        self.data.order.retain(|k| k != key);
        self.extra_search_order.retain(|k| k != key);
        self.data.pinned_sessions.remove(key);
        self.panes.retain(|p| p.session_key != key);
        if self.active_pane_idx >= self.panes.len() {
            self.active_pane_idx = self.panes.len().saturating_sub(1);
        }
        self.refresh_cached_projects();
        self.rebuild_rows(None);
        if self.panes.is_empty() {
            if let Some(next_k) = self.selected_session_key() {
                self.open_single_pane(&next_k, false);
            }
        }
        tmux_name
    }

    pub fn rebuild_rows(&mut self, keep_key: Option<&str>) {
        self.sidebar_rebuild_deferred = false;
        self.sidebar_deferred_keep_key = None;
        self.sidebar_deferred_scroll_to_selected = false;
        let suppress_anim = self.suppress_sidebar_animation_next;
        self.suppress_sidebar_animation_next = false;
        let prev_key = keep_key
            .map(|s| s.to_string())
            .or_else(|| self.selected_session_key());

        if self.is_smart_mode_active() {
            self.rebuild_smart_rows(prev_key, suppress_anim);
            return;
        }

        let has_query = !self.filter_query.trim().is_empty();
        let entries = self.visible_session_entries();
        self.visible_session_count = entries.len();

        let mut match_map: HashMap<String, Vec<usize>> = if has_query {
            HashMap::with_capacity(entries.len())
        } else {
            HashMap::new()
        };
        let mut visible: Vec<String> = Vec::with_capacity(entries.len());
        for (k, idxs) in entries {
            if has_query && !idxs.is_empty() {
                match_map.insert(k.clone(), idxs);
            }
            visible.push(k);
        }

        // O(N) position table eliminates the O(G * N) nested scan for group anchor resolution.
        let mut visible_pos: HashMap<&str, usize> = HashMap::with_capacity(visible.len());
        for (pos, k) in visible.iter().enumerate() {
            visible_pos.insert(k.as_str(), pos);
        }

        let now = now_epoch();
        let bounds = recent_day_bounds(now);

        let mut group_by_first_member: HashMap<&str, usize> = HashMap::new();
        let mut grouped_members: HashSet<&str> = HashSet::new();
        let mut active_groups: Vec<(&SplitGroup, Vec<String>)> = Vec::new();

        for g in &self.data.groups {
            let mut vis_members: Vec<String> = Vec::new();
            let mut best_anchor_pos = usize::MAX;
            let mut best_anchor_key: Option<&str> = None;
            for m in &g.members {
                if let Some(&pos) = visible_pos.get(m.as_str()) {
                    vis_members.push(m.clone());
                    if pos < best_anchor_pos {
                        best_anchor_pos = pos;
                        best_anchor_key = Some(visible[pos].as_str());
                    }
                }
            }
            if vis_members.len() >= 2 {
                let idx = active_groups.len();
                for m in &g.members {
                    if let Some(&pos) = visible_pos.get(m.as_str()) {
                        grouped_members.insert(visible[pos].as_str());
                    }
                }
                if let Some(anchor) = best_anchor_key {
                    group_by_first_member.insert(anchor, idx);
                }
                active_groups.push((g, vis_members));
            }
        }

        enum Block {
            Group {
                group_id: String,
                project_label: String,
                collapsed: bool,
                pinned_at: Option<f64>,
                members: Vec<String>,
                latest_mtime: f64,
                any_live: bool,
            },
            Session {
                key: String,
                pinned_at: Option<f64>,
                mtime: f64,
                live: bool,
            },
        }

        let mut pinned_blocks: Vec<Block> = Vec::with_capacity(self.data.pinned_sessions.len());
        let mut unpinned_blocks: Vec<Block> = Vec::with_capacity(visible.len());
        let mut emitted_groups: HashSet<usize> = HashSet::with_capacity(active_groups.len());

        for key in &visible {
            let ks = key.as_str();
            if let Some(&gidx) = group_by_first_member.get(ks) {
                if emitted_groups.insert(gidx) {
                    let (g, members) = &active_groups[gidx];
                    let project_label = members
                        .first()
                        .and_then(|k| self.lookup_session(k))
                        .map(|s| s.project_label.clone())
                        .unwrap_or_else(|| "project".to_string());
                    let latest_mtime = members
                        .iter()
                        .filter_map(|k| self.lookup_session(k).map(|s| s.mtime))
                        .fold(0.0_f64, f64::max);
                    let any_live = members
                        .iter()
                        .any(|k| self.lookup_session(k).is_some_and(|s| s.live));
                    let member_pin = members
                        .iter()
                        .filter_map(|k| self.data.pinned_sessions.get(k).copied())
                        .fold(None, |acc: Option<f64>, v| {
                            Some(acc.map_or(v, |a| a.max(v)))
                        });
                    let pinned_at = g.pinned_at.or(member_pin);
                    let block = Block::Group {
                        group_id: g.group_id.clone(),
                        project_label,
                        collapsed: g.collapsed,
                        pinned_at,
                        members: members.clone(),
                        latest_mtime,
                        any_live,
                    };
                    if pinned_at.is_some() {
                        pinned_blocks.push(block);
                    } else {
                        unpinned_blocks.push(block);
                    }
                }
                continue;
            }
            if grouped_members.contains(ks) {
                continue;
            }
            let Some(s) = self.lookup_session(ks) else {
                continue;
            };
            let pinned_at = self.data.pinned_sessions.get(ks).copied();
            let block = Block::Session {
                key: key.clone(),
                pinned_at,
                mtime: s.mtime,
                live: s.live,
            };
            if pinned_at.is_some() {
                pinned_blocks.push(block);
            } else {
                unpinned_blocks.push(block);
            }
        }

        pinned_blocks.sort_by(|a, b| {
            let (pa, ka) = match a {
                Block::Group {
                    pinned_at,
                    group_id,
                    ..
                } => (pinned_at.unwrap_or(0.0), group_id.as_str()),
                Block::Session { pinned_at, key, .. } => (pinned_at.unwrap_or(0.0), key.as_str()),
            };
            let (pb, kb) = match b {
                Block::Group {
                    pinned_at,
                    group_id,
                    ..
                } => (pinned_at.unwrap_or(0.0), group_id.as_str()),
                Block::Session { pinned_at, key, .. } => (pinned_at.unwrap_or(0.0), key.as_str()),
            };
            pb.total_cmp(&pa).then_with(|| ka.cmp(kb))
        });

        let mut rows: Vec<SidebarRow> = Vec::with_capacity(visible.len() + 17);
        if self.shows_coco_pinned() {
            rows.push(SidebarRow::CocoPinned);
        }
        let emit_blocks = |blocks: Vec<Block>,
                           match_map: &mut HashMap<String, Vec<usize>>,
                           rows: &mut Vec<SidebarRow>| {
            let n = blocks.len();
            for (idx, b) in blocks.into_iter().enumerate() {
                let stripe = (n - 1 - idx) % 2 == 1;
                match b {
                    Block::Group {
                        group_id,
                        project_label,
                        collapsed,
                        pinned_at,
                        members,
                        ..
                    } => {
                        let mlen = members.len();
                        if !collapsed {
                            rows.reserve(mlen + 1);
                        }
                        rows.push(SidebarRow::GroupCard {
                            group_id: group_id.clone(),
                            project_label,
                            member_count: mlen,
                            collapsed,
                            pinned: pinned_at.is_some(),
                            member_keys: members,
                            stripe,
                        });
                        if !collapsed {
                            if let Some(SidebarRow::GroupCard { member_keys, .. }) = rows.last() {
                                let mkeys = member_keys.clone();
                                for (mi, mk) in mkeys.into_iter().enumerate() {
                                    let idxs = match_map.remove(&mk).unwrap_or_default();
                                    rows.push(SidebarRow::SessionCard {
                                        session_key: mk,
                                        in_group: Some(group_id.clone()),
                                        is_last_member: mi + 1 == mlen,
                                        stripe,
                                        title_match_indices: idxs,
                                    });
                                }
                            }
                        }
                    }
                    Block::Session { key, .. } => {
                        let idxs = match_map.remove(&key).unwrap_or_default();
                        rows.push(SidebarRow::SessionCard {
                            session_key: key,
                            in_group: None,
                            is_last_member: false,
                            stripe,
                            title_match_indices: idxs,
                        });
                    }
                }
            }
        };

        let mut raw_sections: Vec<(String, usize, usize, usize)> = Vec::with_capacity(8);
        let has_unpinned = !unpinned_blocks.is_empty();
        if !pinned_blocks.is_empty() {
            let first_row = rows.len();
            let count = pinned_blocks.len();
            emit_blocks(pinned_blocks, &mut match_map, &mut rows);
            if has_unpinned {
                rows.push(SidebarRow::Separator {
                    label: self.lang.pinned_label().to_string(),
                });
            }
            raw_sections.push((
                self.lang.pinned_section_name().to_string(),
                count,
                first_row,
                rows.len(),
            ));
        }

        let mut today = Vec::new();
        let mut yesterday = Vec::new();
        let mut weekday_buckets: [Vec<Block>; 5] = Default::default();
        let mut older = Vec::new();
        for b in unpinned_blocks {
            let (mtime, live) = match &b {
                Block::Group {
                    latest_mtime,
                    any_live,
                    ..
                } => (*latest_mtime, *any_live),
                Block::Session { mtime, live, .. } => (*mtime, *live),
            };
            if live || mtime >= bounds.today_start {
                today.push(b);
            } else if mtime >= bounds.yesterday_start {
                yesterday.push(b);
            } else if let Some(wi) = bounds
                .weekdays
                .iter()
                .position(|&(start_ts, _)| mtime >= start_ts)
            {
                weekday_buckets[wi].push(b);
            } else {
                older.push(b);
            }
        }

        let has_older = !older.is_empty();
        let any_weekday = weekday_buckets.iter().any(|b| !b.is_empty());
        let has_recent = !today.is_empty() || !yesterday.is_empty();
        let older_block_count: usize =
            weekday_buckets.iter().map(Vec::len).sum::<usize>() + older.len();
        let narrowing = !self.filter_query.trim().is_empty()
            || !self.runtime_filters.is_empty()
            || !self.project_filters.is_empty()
            || self.quick_filter != QuickFilterMode::Off;
        let expand_older = self.older_expanded || narrowing;

        if !today.is_empty() {
            let first_row = rows.len();
            let count = today.len();
            emit_blocks(today, &mut match_map, &mut rows);
            if !yesterday.is_empty() || older_block_count > 0 {
                rows.push(SidebarRow::Separator {
                    label: self.lang.today_label().to_string(),
                });
            }
            raw_sections.push((
                self.lang.today_section_name().to_string(),
                count,
                first_row,
                rows.len(),
            ));
        }
        if !yesterday.is_empty() {
            let first_row = rows.len();
            let count = yesterday.len();
            emit_blocks(yesterday, &mut match_map, &mut rows);
            if older_block_count > 0 {
                rows.push(SidebarRow::Separator {
                    label: self.lang.yesterday_label().to_string(),
                });
            }
            raw_sections.push((
                self.lang.yesterday_section_name().to_string(),
                count,
                first_row,
                rows.len(),
            ));
        }
        let mut older_collapsed_dot = AttentionDot::None;
        if older_block_count > 0 && has_recent && !expand_older {
            for b in weekday_buckets.iter().flatten().chain(older.iter()) {
                match b {
                    Block::Session { key, .. } => {
                        if let Some(s) = self.data.sessions.get(key) {
                            older_collapsed_dot = older_collapsed_dot.merge_rollup(s.dot);
                        }
                    }
                    Block::Group { members, .. } => {
                        for k in members {
                            if let Some(s) = self.data.sessions.get(k) {
                                older_collapsed_dot = older_collapsed_dot.merge_rollup(s.dot);
                            }
                        }
                    }
                }
            }
        }
        if older_block_count > 0 {
            let stack_row = rows.len();
            if has_recent {
                rows.push(SidebarRow::OlderStack {
                    count: older_block_count,
                    expanded: expand_older,
                });
            }
            if !has_recent || expand_older {
                let mut attached_stack = has_recent;
                if any_weekday {
                    let mut remaining_weekdays: usize =
                        weekday_buckets.iter().filter(|b| !b.is_empty()).count();
                    for (wi, bucket) in weekday_buckets.into_iter().enumerate() {
                        if bucket.is_empty() {
                            continue;
                        }
                        remaining_weekdays -= 1;
                        let first_row = if attached_stack {
                            attached_stack = false;
                            stack_row
                        } else {
                            rows.len()
                        };
                        let count = bucket.len();
                        let wday_num = bounds.weekdays[wi].1;
                        let wday_name = self.lang.weekday_label(wday_num);
                        emit_blocks(bucket, &mut match_map, &mut rows);
                        if remaining_weekdays > 0 || has_older {
                            rows.push(SidebarRow::Separator {
                                label: format!("{wday_name}↑"),
                            });
                        }
                        raw_sections.push((wday_name.to_string(), count, first_row, rows.len()));
                    }
                }
                if has_older {
                    let first_row = if attached_stack {
                        stack_row
                    } else {
                        rows.len()
                    };
                    let count = older.len();
                    emit_blocks(older, &mut match_map, &mut rows);
                    raw_sections.push((
                        self.lang.older_section_name().to_string(),
                        count,
                        first_row,
                        rows.len(),
                    ));
                }
            } else {
                raw_sections.push((
                    self.lang.older_section_name().to_string(),
                    older_block_count,
                    stack_row,
                    rows.len(),
                ));
            }
        }

        // Precompute cumulative line offsets once so `render_sidebar` jumps directly in O(log N)
        let mut offsets = Vec::with_capacity(rows.len() + 1);
        let mut acc = 0usize;
        offsets.push(0);
        for r in &rows {
            acc += r.height() as usize;
            offsets.push(acc);
        }
        let anchors: Vec<SidebarSectionAnchor> = raw_sections
            .into_iter()
            .map(|(label, count, first_row_idx, end_row_idx)| {
                let mut status_dot = AttentionDot::None;
                for row in &rows[first_row_idx..end_row_idx.min(rows.len())] {
                    match row {
                        SidebarRow::SessionCard { session_key, .. } => {
                            if let Some(s) = self.data.sessions.get(session_key) {
                                status_dot = status_dot.merge_rollup(s.dot);
                            }
                        }
                        SidebarRow::GroupCard { member_keys, .. } => {
                            for k in member_keys {
                                if let Some(s) = self.data.sessions.get(k) {
                                    status_dot = status_dot.merge_rollup(s.dot);
                                }
                            }
                        }
                        SidebarRow::OlderStack {
                            expanded: false, ..
                        } => {
                            status_dot = status_dot.merge_rollup(older_collapsed_dot);
                        }
                        _ => {}
                    }
                }
                let collapsed = matches!(
                    rows.get(first_row_idx),
                    Some(SidebarRow::OlderStack {
                        expanded: false,
                        ..
                    })
                );
                SidebarSectionAnchor {
                    label,
                    count,
                    start_line: offsets.get(first_row_idx).copied().unwrap_or(0),
                    end_line: offsets.get(end_row_idx).copied().unwrap_or(acc),
                    first_row_idx,
                    status_dot,
                    collapsed,
                }
            })
            .collect();

        let selected_row = if self.coco.active {
            rows.iter()
                .position(|r| matches!(r, SidebarRow::CocoPinned))
                .unwrap_or(0)
        } else if let Some(pk) = prev_key {
            if let Some(pos) = rows.iter().position(|r| match r {
                SidebarRow::SessionCard { session_key, .. } => session_key == &pk,
                SidebarRow::GroupCard { member_keys, .. } => member_keys.contains(&pk),
                _ => false,
            }) {
                pos
            } else {
                rows.iter()
                    .position(|r| {
                        matches!(
                            r,
                            SidebarRow::SessionCard { .. } | SidebarRow::GroupCard { .. }
                        )
                    })
                    .or_else(|| rows.iter().position(|r| r.is_selectable()))
                    .unwrap_or(0)
            }
        } else {
            rows.iter()
                .position(|r| {
                    matches!(
                        r,
                        SidebarRow::SessionCard { .. } | SidebarRow::GroupCard { .. }
                    )
                })
                .or_else(|| rows.iter().position(|r| r.is_selectable()))
                .unwrap_or(0)
        };
        self.commit_rows(rows, offsets, anchors, selected_row, suppress_anim);
    }

    fn rebuild_smart_rows(&mut self, prev_key: Option<String>, suppress_anim: bool) {
        use corral_core::smartlist::{
            project_smart_sections, SmartCandidate, SmartProjectionState, SmartSectionLabels,
        };

        let has_scope = !self.runtime_filters.is_empty() || !self.project_filters.is_empty();
        let now = now_epoch();

        // Build filtered live candidates respecting runtime/project filters and tombstones.
        let mut live_candidates: Vec<SmartCandidate> = Vec::new();
        for key in &self.data.order {
            if self.tombstones.contains(key) {
                continue;
            }
            let Some(s) = self.lookup_session(key) else {
                continue;
            };
            if !self.runtime_filters.is_empty() && !self.runtime_filters.contains(&s.runtime) {
                continue;
            }
            if !self.session_matches_project_filter(s) {
                continue;
            }
            live_candidates.push(SmartCandidate {
                key: key.clone(),
                mtime: s.mtime,
                live: s.live,
                has_first_user_msg: !s.first_user_msg.trim().is_empty(),
            });
        }

        let open_pane_keys: HashSet<&str> = self
            .panes
            .iter()
            .map(|p| p.session_key.as_str())
            .filter(|k| !k.starts_with("shell:"))
            .collect();

        let installed_runtimes = &self.installed_runtimes;
        let runtime_filters = &self.runtime_filters;
        let project_filters = &self.project_filters;
        let mut smart_excluded = self.tombstones.clone();
        smart_excluded.extend(self.data.excluded_coco_keys.iter().cloned());
        if !self.is_demo {
            smart_excluded.extend(corral_core::coco_timeline::list_all_coco_loop_session_keys(
                &corral_core::paths::coco_workspace_dir(),
            ));
        }
        let mut fallback_store: HashMap<String, SessionItem> = HashMap::new();
        let mut proj_state = SmartProjectionState {
            group_order: &mut self.smart_group_order,
            member_order: &mut self.smart_member_order,
            section_collapsed: &mut self.smart_section_collapsed,
        };
        let sections = project_smart_sections(
            self.smart_snapshot.as_ref(),
            &live_candidates,
            &smart_excluded,
            &open_pane_keys,
            &self.recent_created_keys,
            has_scope,
            now,
            SmartSectionLabels {
                staging: self.lang.smart_fallback_title(),
                pinned_active: self.lang.smart_pinned_active_title(),
                fallback: self.lang.smart_fallback_title(),
            },
            &mut proj_state,
            |member| {
                if member.key.starts_with("coco:")
                    || smart_excluded.contains(&member.key)
                    || smart_excluded.contains(&member.key.to_ascii_lowercase())
                {
                    return None;
                }
                let fb = crate::infra::smartlist::fallback_session_item(member);
                if corral_core::paths::is_coco_workspace_cwd(&fb.cwd) {
                    return None;
                }
                if installed_runtimes.get(&fb.runtime) != Some(&true) {
                    return None;
                }
                if !runtime_filters.is_empty() && !runtime_filters.contains(&fb.runtime) {
                    return None;
                }
                if !project_filters.is_empty() {
                    let canon = canonical_project_cwd(&fb.cwd);
                    let matched_cwd = !canon.is_empty() && project_filters.contains(&canon);
                    if !matched_cwd && !project_filters.contains(&fb.project_label) {
                        return None;
                    }
                }
                let mtime = fb.mtime;
                fallback_store.insert(fb.key.clone(), fb);
                Some(mtime)
            },
        );
        self.smart_fallback_sessions = fallback_store;

        let mut rows: Vec<SidebarRow> = Vec::with_capacity(65);
        if self.shows_coco_pinned() {
            rows.push(SidebarRow::CocoPinned);
        }
        let mut raw_sections: Vec<(String, usize, usize, usize, AttentionDot, bool)> =
            Vec::with_capacity(sections.len());
        let mut total_visible = 0usize;
        let flat_only_other = sections.len() == 1 && sections[0].id == "smart.fallback";

        for (sec_idx, sec) in sections.into_iter().enumerate() {
            let count = sec.keys.len();
            total_visible += count;

            if flat_only_other {
                for (idx, key) in sec.keys.iter().enumerate() {
                    let stripe = (count - 1 - idx) % 2 == 1;
                    rows.push(SidebarRow::SessionCard {
                        session_key: key.clone(),
                        in_group: None,
                        is_last_member: false,
                        stripe,
                        title_match_indices: Vec::new(),
                    });
                }
                continue;
            }

            let rollup_dot =
                sec.keys
                    .iter()
                    .fold(AttentionDot::None, |acc, k| match self.lookup_session(k) {
                        Some(s) => acc.merge_rollup(s.dot),
                        None => acc,
                    });

            if sec_idx > 0 {
                rows.push(SidebarRow::Divider);
            }
            let status_dot =
                rollup_dot.header_dot(crate::infra::data::SmartHeaderSurface::Inline {
                    collapsed: sec.collapsed,
                });
            let first_row = rows.len();
            rows.push(SidebarRow::SmartSectionHeader {
                section_id: sec.id.clone(),
                title: sec.title.clone(),
                count,
                collapsed: sec.collapsed,
                is_staging: sec.is_staging,
                status_dot,
            });

            if !sec.collapsed {
                if count > 0 {
                    rows.push(SidebarRow::Spacer);
                }
                for (idx, key) in sec.keys.iter().enumerate() {
                    let stripe = (count - 1 - idx) % 2 == 1;
                    rows.push(SidebarRow::SessionCard {
                        session_key: key.clone(),
                        in_group: None,
                        is_last_member: false,
                        stripe,
                        title_match_indices: Vec::new(),
                    });
                }
            }

            raw_sections.push((
                sec.title,
                count,
                first_row,
                rows.len(),
                rollup_dot,
                sec.collapsed,
            ));
        }

        self.visible_session_count = total_visible;

        let mut offsets = Vec::with_capacity(rows.len() + 1);
        let mut acc = 0usize;
        offsets.push(0);
        for r in &rows {
            acc += r.height() as usize;
            offsets.push(acc);
        }
        let anchors: Vec<SidebarSectionAnchor> = raw_sections
            .into_iter()
            .map(
                |(label, count, first_row_idx, end_row_idx, status_dot, collapsed)| {
                    SidebarSectionAnchor {
                        label,
                        count,
                        start_line: offsets.get(first_row_idx).copied().unwrap_or(0),
                        end_line: offsets.get(end_row_idx).copied().unwrap_or(acc),
                        first_row_idx,
                        status_dot,
                        collapsed,
                    }
                },
            )
            .collect();

        let selected_row = if self.coco.active {
            rows.iter()
                .position(|r| matches!(r, SidebarRow::CocoPinned))
                .unwrap_or(0)
        } else if let Some(pk) = prev_key {
            if let Some(pos) = rows.iter().position(|r| match r {
                SidebarRow::SessionCard { session_key, .. } => session_key == &pk,
                _ => false,
            }) {
                pos
            } else {
                rows.iter()
                    .position(|r| matches!(r, SidebarRow::SessionCard { .. }))
                    .or_else(|| rows.iter().position(|r| r.is_selectable()))
                    .unwrap_or(0)
            }
        } else {
            rows.iter()
                .position(|r| matches!(r, SidebarRow::SessionCard { .. }))
                .or_else(|| rows.iter().position(|r| r.is_selectable()))
                .unwrap_or(0)
        };
        self.commit_rows(rows, offsets, anchors, selected_row, suppress_anim);
    }

    fn commit_rows(
        &mut self,
        new_rows: Vec<SidebarRow>,
        new_offsets: Vec<usize>,
        new_anchors: Vec<SidebarSectionAnchor>,
        selected_row: usize,
        suppress_animation: bool,
    ) {
        let old_rows = std::mem::replace(&mut self.rows, new_rows);
        let old_offsets = std::mem::replace(&mut self.row_line_offsets, new_offsets);
        self.section_anchors = new_anchors;
        self.selected_row = selected_row;

        let old_scroll = self.list_scroll_lines;
        let old_keys = sidebar_row_anim_keys(&old_rows);
        let new_keys = sidebar_row_anim_keys(&self.rows);
        let structural_change = old_keys != new_keys;
        let new_total = self.row_line_offsets.last().copied().unwrap_or(0);

        // Preserve the reading position by keeping the first visible row anchored at
        // the same offset unless the user is navigating selection or already at the top.
        let mut new_scroll = old_scroll;
        if self.rows.is_empty() {
            new_scroll = 0;
        } else if !self.scroll_to_selected && old_scroll > 0 && !old_rows.is_empty() {
            let anchor_idx = old_offsets[1..]
                .partition_point(|&end| end <= old_scroll)
                .min(old_rows.len().saturating_sub(1));
            let intra = old_scroll.saturating_sub(old_offsets[anchor_idx]);
            let new_map: HashMap<&str, usize> = new_keys
                .iter()
                .enumerate()
                .map(|(i, k)| (k.as_str(), i))
                .collect();
            let mut chosen: Option<(usize, usize)> = None;
            for d in 0..old_keys.len() {
                if anchor_idx + d < old_keys.len() {
                    if let Some(&ni) = new_map.get(old_keys[anchor_idx + d].as_str()) {
                        chosen = Some((ni, if d == 0 { intra } else { 0 }));
                        break;
                    }
                }
                if d > 0 && anchor_idx >= d {
                    if let Some(&ni) = new_map.get(old_keys[anchor_idx - d].as_str()) {
                        chosen = Some((ni, 0));
                        break;
                    }
                }
            }
            if let Some((ni, off)) = chosen {
                let row_start = self.row_line_offsets.get(ni).copied().unwrap_or(0);
                let max_line = new_total.saturating_sub(1);
                new_scroll = row_start.saturating_add(off).min(max_line);
            }
        } else if old_scroll > 0 && new_total > 0 {
            new_scroll = old_scroll.min(new_total.saturating_sub(1));
        }
        self.list_scroll_lines = new_scroll;

        let old_anim = self.sidebar_animation.take();
        let now = std::time::Instant::now();
        let can_animate = !suppress_animation
            && self.sidebar_animations_primed
            && !old_rows.is_empty()
            && structural_change;
        let mut next_anim = None;
        if can_animate {
            let old_map: HashMap<&str, usize> = old_keys
                .iter()
                .enumerate()
                .map(|(i, k)| (k.as_str(), i))
                .collect();
            let new_map: HashMap<&str, usize> = new_keys
                .iter()
                .enumerate()
                .map(|(i, k)| (k.as_str(), i))
                .collect();
            let old_t = old_anim.as_ref().map(|a| a.eased_progress_at(now));
            let old_visual = |key: &str, old_top: f64| -> f64 {
                if let (Some(a), Some(t)) = (old_anim.as_ref(), old_t) {
                    if let Some(m) = a.rows.get(key) {
                        return m.from_visual
                            + (m.to_visual - m.from_visual) * t
                            + (a.base_scroll as f64 - old_scroll as f64);
                    }
                }
                old_top - old_scroll as f64
            };
            let mut rows_motion = HashMap::with_capacity(new_keys.len());
            for (ni, key) in new_keys.iter().enumerate() {
                let new_top = self.row_line_offsets.get(ni).copied().unwrap_or(0) as f64;
                let to_visual = new_top - new_scroll as f64;
                if let Some(&oi) = old_map.get(key.as_str()) {
                    let old_top = old_offsets.get(oi).copied().unwrap_or(0) as f64;
                    let from_visual = old_visual(key, old_top);
                    let kind = if (from_visual - to_visual).abs() < 0.01 {
                        SidebarRowMotionKind::Stable
                    } else {
                        SidebarRowMotionKind::Moved
                    };
                    rows_motion.insert(
                        key.clone(),
                        SidebarRowMotion {
                            from_visual,
                            to_visual,
                            kind,
                        },
                    );
                } else {
                    rows_motion.insert(
                        key.clone(),
                        SidebarRowMotion {
                            from_visual: to_visual,
                            to_visual,
                            kind: SidebarRowMotionKind::Entering,
                        },
                    );
                }
            }
            let mut exits = Vec::new();
            for (oi, key) in old_keys.iter().enumerate() {
                if new_map.contains_key(key.as_str()) {
                    continue;
                }
                let old_top = old_offsets.get(oi).copied().unwrap_or(0) as f64;
                let from_visual = old_visual(key, old_top);
                exits.push(SidebarExitMotion {
                    key: key.clone(),
                    row: old_rows[oi].clone(),
                    from_visual,
                    height: old_rows[oi].height(),
                });
            }
            next_anim = Some(SidebarAnimation {
                started_at: now,
                duration: SIDEBAR_ANIM_DURATION,
                base_scroll: new_scroll,
                rows: rows_motion,
                exits,
            });
        }

        if suppress_animation || !self.sidebar_animations_primed || old_rows.is_empty() {
            self.sidebar_animation = None;
        } else if let Some(anim) = next_anim {
            self.sidebar_animation = Some(anim);
            self.dirty = true;
        } else if structural_change {
            self.sidebar_animation = None;
        } else {
            self.sidebar_animation = old_anim;
        }
    }

    pub fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let mut idx = self.selected_row as isize;
        let len = self.rows.len() as isize;
        loop {
            idx += delta.signum();
            if idx < 0 || idx >= len {
                break;
            }
            if self.rows[idx as usize].is_selectable() {
                self.selected_row = idx as usize;
                self.scroll_to_selected = true;
                break;
            }
        }
        self.follow_selection();
    }

    pub fn follow_selection(&mut self) {
        match self.rows.get(self.selected_row).cloned() {
            Some(SidebarRow::SessionCard { session_key, .. }) => {
                self.open_session_or_group(&session_key, false);
            }
            Some(SidebarRow::GroupCard { member_keys, .. }) => {
                self.open_group_panes_focus(&member_keys, None, false);
            }
            _ => {}
        }
    }
}
