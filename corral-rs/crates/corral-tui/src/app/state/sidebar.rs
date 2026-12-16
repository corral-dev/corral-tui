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

impl AppState {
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
        let prev_key = keep_key
            .map(|s| s.to_string())
            .or_else(|| self.selected_session_key());

        if self.is_smart_mode_active() {
            self.rebuild_smart_rows(prev_key);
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

        let mut rows: Vec<SidebarRow> = Vec::with_capacity(visible.len() + 16);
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
        self.section_anchors = raw_sections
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
        self.rows = rows;
        self.row_line_offsets = offsets;

        if let Some(pk) = prev_key {
            if let Some(pos) = self.rows.iter().position(|r| match r {
                SidebarRow::SessionCard { session_key, .. } => session_key == &pk,
                SidebarRow::GroupCard { member_keys, .. } => member_keys.contains(&pk),
                _ => false,
            }) {
                self.selected_row = pos;
                return;
            }
        }
        self.selected_row = self
            .rows
            .iter()
            .position(|r| r.is_selectable())
            .unwrap_or(0);
    }

    fn rebuild_smart_rows(&mut self, prev_key: Option<String>) {
        const OPTIMISTIC_STAGING_RECENCY_SECS: f64 = 300.0;
        const SMART_GROUP_PREVIEW_LIMIT: usize = 3;
        const SMART_DEFAULT_EXPANDED_GROUP_COUNT: usize = 4;

        let has_scope = !self.runtime_filters.is_empty() || !self.project_filters.is_empty();
        let now = now_epoch();

        // Build live candidate lookup respecting runtime/project filters and tombstones.
        let mut live_by_key: HashMap<String, SessionItem> = HashMap::new();
        let mut filtered_live_order: Vec<String> = Vec::new();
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
            live_by_key.insert(key.clone(), s.clone());
            filtered_live_order.push(key.clone());
        }

        let mut fallback_store: HashMap<String, SessionItem> = HashMap::new();

        struct SmartSection {
            id: String,
            title: String,
            is_staging: bool,
            is_pinned_active: bool,
            is_smart_group: bool,
            keys: Vec<String>,
        }

        let mut sections: Vec<SmartSection> = Vec::new();
        let mut total_visible = 0usize;

        if let Some(snapshot) = self.smart_snapshot.clone() {
            let mut seen: HashSet<String> = HashSet::new();

            let mut resolve_members = |members: &[crate::infra::smartlist::SmartListMember],
                                       allow_fallback: bool,
                                       fb_map: &mut HashMap<String, SessionItem>|
             -> Vec<String> {
                let mut out = Vec::new();
                for m in members {
                    if self.tombstones.contains(&m.key)
                        || (!m.ref_id.is_empty() && self.tombstones.contains(&m.ref_id))
                    {
                        continue;
                    }
                    if !seen.insert(m.key.clone()) {
                        continue;
                    }
                    if live_by_key.contains_key(&m.key) {
                        out.push(m.key.clone());
                    } else if allow_fallback {
                        let fb = m.to_fallback_session_item();
                        if !self.runtime_is_visible(&fb.runtime)
                            || (!self.runtime_filters.is_empty()
                                && !self.runtime_filters.contains(&fb.runtime))
                        {
                            continue;
                        }
                        if !self.session_matches_project_filter(&fb) {
                            continue;
                        }
                        fb_map.insert(fb.key.clone(), fb);
                        out.push(m.key.clone());
                    }
                }
                out
            };

            let mut staging_keys =
                resolve_members(&snapshot.staging_new, false, &mut fallback_store);
            let pinned_keys = resolve_members(&snapshot.pinned_active, true, &mut fallback_store);

            let mut ordered_groups: Vec<(f64, usize, SmartSection)> = Vec::new();
            for (idx, group) in snapshot.groups.iter().enumerate() {
                let keys = resolve_members(&group.sessions, true, &mut fallback_store);
                if !keys.is_empty() {
                    let last_active = keys
                        .iter()
                        .filter_map(|k| {
                            live_by_key
                                .get(k)
                                .or_else(|| fallback_store.get(k))
                                .map(|s| s.mtime)
                        })
                        .fold(group.last_active_at, f64::max);
                    ordered_groups.push((
                        last_active,
                        idx,
                        SmartSection {
                            id: format!("smart.group.{}", group.id),
                            title: if group.name.is_empty() {
                                group.id.clone()
                            } else {
                                group.name.clone()
                            },
                            is_staging: false,
                            is_pinned_active: false,
                            is_smart_group: true,
                            keys,
                        },
                    ));
                }
            }

            let fallback_keys =
                resolve_members(&snapshot.fallback_recent, true, &mut fallback_store);
            if !fallback_keys.is_empty() {
                let last_active = fallback_keys
                    .iter()
                    .filter_map(|k| {
                        live_by_key
                            .get(k)
                            .or_else(|| fallback_store.get(k))
                            .map(|s| s.mtime)
                    })
                    .fold(0.0_f64, f64::max);
                let fallback_entry = (
                    last_active,
                    snapshot.groups.len(),
                    SmartSection {
                        id: "smart.fallback".to_string(),
                        title: self.lang.smart_fallback_title().to_string(),
                        is_staging: false,
                        is_pinned_active: false,
                        is_smart_group: false,
                        keys: fallback_keys,
                    },
                );
                // Interleave Recent Other by its latest member activity ahead of older groups
                // (matching Mac DesktopSidebarProjection and iOS SessionListStore) so fresh
                // uncategorized sessions stay near the top instead of getting pinned to the bottom.
                if let Some(insert_idx) = ordered_groups
                    .iter()
                    .position(|(group_last_active, _, _)| *group_last_active < last_active)
                {
                    ordered_groups.insert(insert_idx, fallback_entry);
                } else {
                    ordered_groups.push(fallback_entry);
                }
            }

            // Register unseen groups & members respecting the host-persisted snapshot order on
            // initial load and locking already-visible groups/members against live mtime ticks.
            let seed_groups = self.smart_group_order.is_empty();
            let seed_members = self.smart_member_order.is_empty();
            let register_first_seen =
                |order: &mut Vec<(String, f64)>,
                 id: &str,
                 time: f64,
                 preserve_input_order: bool| {
                    if order.iter().any(|(existing, _)| existing == id) {
                        return;
                    }
                    if preserve_input_order {
                        order.push((id.to_string(), time));
                        return;
                    }
                    let pos = order
                        .iter()
                        .position(|(_, existing_t)| *existing_t < time)
                        .unwrap_or(order.len());
                    order.insert(pos, (id.to_string(), time));
                };

            for (last_active, _, sec) in &mut ordered_groups {
                for key in &sec.keys {
                    let t = live_by_key
                        .get(key)
                        .or_else(|| fallback_store.get(key))
                        .map(|s| s.mtime)
                        .unwrap_or(0.0);
                    register_first_seen(&mut self.smart_member_order, key, t, seed_members);
                }
                sec.keys.sort_by_key(|k| {
                    self.smart_member_order
                        .iter()
                        .position(|(id, _)| id == k)
                        .unwrap_or(usize::MAX)
                });
                register_first_seen(
                    &mut self.smart_group_order,
                    &sec.id,
                    *last_active,
                    seed_groups,
                );
            }

            ordered_groups.sort_by(|a, b| {
                let ra = self
                    .smart_group_order
                    .iter()
                    .position(|(id, _)| id == &a.2.id)
                    .unwrap_or(usize::MAX);
                let rb = self
                    .smart_group_order
                    .iter()
                    .position(|(id, _)| id == &b.2.id)
                    .unwrap_or(usize::MAX);
                ra.cmp(&rb).then_with(|| a.1.cmp(&b.1))
            });

            // 0ms optimistic staging for brand-new live sessions active within 5 minutes.
            for key in &filtered_live_order {
                if let Some(s) = live_by_key.get(key) {
                    if s.live
                        && (now - s.mtime) <= OPTIMISTIC_STAGING_RECENCY_SECS
                        && seen.insert(key.clone())
                    {
                        staging_keys.insert(0, key.clone());
                    }
                }
            }

            if !staging_keys.is_empty() {
                sections.push(SmartSection {
                    id: "smart.staging".to_string(),
                    title: self.lang.smart_staging_title().to_string(),
                    is_staging: true,
                    is_pinned_active: false,
                    is_smart_group: false,
                    keys: staging_keys,
                });
            }
            if !pinned_keys.is_empty() {
                sections.push(SmartSection {
                    id: "smart.pinned_active".to_string(),
                    title: self.lang.smart_pinned_active_title().to_string(),
                    is_staging: false,
                    is_pinned_active: true,
                    is_smart_group: false,
                    keys: pinned_keys,
                });
            }
            for (_, _, sec) in ordered_groups {
                sections.push(sec);
            }
        }
        self.smart_fallback_sessions = fallback_store;

        // Cold-start or empty-snapshot fallback: show live sessions under Recent Other.
        if sections.is_empty() && !filtered_live_order.is_empty() {
            sections.push(SmartSection {
                id: "smart.fallback".to_string(),
                title: self.lang.smart_fallback_title().to_string(),
                is_staging: false,
                is_pinned_active: false,
                is_smart_group: false,
                keys: filtered_live_order,
            });
        }

        // Count non-pinned/non-staging group sections to apply the 4-group default expansion rule.
        let group_section_count = sections
            .iter()
            .filter(|s| !s.is_staging && !s.is_pinned_active)
            .count();

        let mut rows: Vec<SidebarRow> = Vec::with_capacity(64);
        let mut raw_sections: Vec<(String, usize, usize, usize, AttentionDot, bool)> =
            Vec::with_capacity(sections.len());
        let mut group_ord = 0usize;

        for (sec_idx, sec) in sections.into_iter().enumerate() {
            let count = sec.keys.len();
            total_visible += count;

            let rollup_dot =
                sec.keys
                    .iter()
                    .fold(AttentionDot::None, |acc, k| match self.lookup_session(k) {
                        Some(s) => acc.merge_rollup(s.dot),
                        None => acc,
                    });

            let default_collapsed = if has_scope || sec.is_staging || sec.is_pinned_active {
                false
            } else {
                let ord = group_ord;
                group_ord += 1;
                if group_section_count <= 1 {
                    false
                } else {
                    ord >= SMART_DEFAULT_EXPANDED_GROUP_COUNT
                }
            };
            let collapsed = if has_scope {
                false
            } else {
                self.smart_section_collapsed
                    .get(&sec.id)
                    .copied()
                    .unwrap_or(default_collapsed)
            };

            if sec_idx > 0 {
                rows.push(SidebarRow::Divider);
            }
            let status_dot =
                rollup_dot.header_dot(crate::infra::data::SmartHeaderSurface::Inline { collapsed });
            let first_row = rows.len();
            rows.push(SidebarRow::SmartSectionHeader {
                section_id: sec.id.clone(),
                title: sec.title.clone(),
                count,
                collapsed,
                is_staging: sec.is_staging,
                status_dot,
            });

            if !collapsed {
                let show_all = has_scope
                    || !sec.is_smart_group
                    || self.smart_expanded_full_groups.contains(&sec.id)
                    || count <= SMART_GROUP_PREVIEW_LIMIT;
                let display_count = if show_all {
                    count
                } else {
                    SMART_GROUP_PREVIEW_LIMIT
                };
                if display_count > 0 {
                    rows.push(SidebarRow::Spacer);
                }
                for (idx, key) in sec.keys.iter().take(display_count).enumerate() {
                    let stripe = (display_count - 1 - idx) % 2 == 1;
                    rows.push(SidebarRow::SessionCard {
                        session_key: key.clone(),
                        in_group: None,
                        is_last_member: false,
                        stripe,
                        title_match_indices: Vec::new(),
                    });
                }
                if sec.is_smart_group && !has_scope && count > SMART_GROUP_PREVIEW_LIMIT {
                    let hidden_dot = if show_all {
                        AttentionDot::None
                    } else {
                        sec.keys
                            .iter()
                            .skip(display_count)
                            .fold(AttentionDot::None, |acc, k| match self.lookup_session(k) {
                                Some(s) => acc.merge_rollup(s.dot),
                                None => acc,
                            })
                    };
                    rows.push(SidebarRow::SmartShowMore {
                        section_id: sec.id.clone(),
                        hidden_count: count - SMART_GROUP_PREVIEW_LIMIT,
                        expanded: show_all,
                        status_dot: hidden_dot,
                    });
                }
            }

            raw_sections.push((
                sec.title,
                count,
                first_row,
                rows.len(),
                rollup_dot,
                collapsed,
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
        self.section_anchors = raw_sections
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
        self.rows = rows;
        self.row_line_offsets = offsets;

        if let Some(pk) = prev_key {
            if let Some(pos) = self.rows.iter().position(|r| match r {
                SidebarRow::SessionCard { session_key, .. } => session_key == &pk,
                _ => false,
            }) {
                self.selected_row = pos;
                return;
            }
        }
        self.selected_row = self
            .rows
            .iter()
            .position(|r| matches!(r, SidebarRow::SessionCard { .. }))
            .or_else(|| self.rows.iter().position(|r| r.is_selectable()))
            .unwrap_or(0);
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
