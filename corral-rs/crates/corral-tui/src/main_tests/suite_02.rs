use super::*;

#[test]
fn new_session_custom_folder_mode_validates_directory() {
    let mut app = make_demo_app();
    app.update(key(KeyCode::Char('n'), KeyModifiers::CONTROL));
    app.update(key(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(matches!(
        app.top_modal(),
        Some(Modal::NewSession(ns)) if ns.custom_dir_mode
    ));
    // Type invalid path and submit
    for ch in "/nonexistent-corral-test-dir-999".chars() {
        app.update(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        app.top_modal(),
        Some(Modal::NewSession(ns)) if ns.custom_dir_mode && ns.custom_dir_error.is_some()
    ));
}

#[test]
fn w7_01_close_split_pane_preserves_focused_member_and_keeps_base_focus_in_bounds() {
    let mut app = make_demo_app();
    let keys: Vec<String> = app.visible_session_keys().into_iter().take(3).collect();
    assert_eq!(keys.len(), 3);
    app.open_group_panes_focus(&keys, Some(&keys[2]), true);
    app.base_focus = crate::app::state::BaseFocus::Pane(2);
    assert_eq!(app.active_pane_idx, 2);

    // Close unfocused pane 0 while pane 2 is focused -> focus MUST stay on keys[2] (now idx 1)
    // and base_focus MUST update to Pane(1) (never dangle at out-of-bounds Pane(2)).
    app.close_pane(0);
    assert_eq!(app.panes.len(), 2);
    assert_eq!(app.panes[app.active_pane_idx].session_key, keys[2]);
    assert_eq!(app.active_pane_idx, 1);
    assert_eq!(app.base_focus, crate::app::state::BaseFocus::Pane(1));

    // Close focused pane 1 (2 -> 1) -> moves cleanly to surviving keys[1] (idx 0).
    app.close_pane(1);
    assert_eq!(app.panes.len(), 1);
    assert_eq!(app.panes[0].session_key, keys[1]);
    assert_eq!(app.active_pane_idx, 0);
    assert_eq!(app.base_focus, crate::app::state::BaseFocus::Pane(0));
}

#[test]
fn w7_02_quick_filter_cycles_focus_active_off_and_preserves_pinned_visibility() {
    let mut app = make_demo_app();
    assert_eq!(app.quick_filter, data::QuickFilterMode::Off);
    app.quick_filter = app.quick_filter.next();
    assert_eq!(app.quick_filter, data::QuickFilterMode::Focus);
    app.rebuild_rows(None);
    assert!(
        app.visible_session_keys()
            .iter()
            .any(|k| k == "claude:demo-login"),
        "pinned session must stay visible in Focus mode"
    );
    app.quick_filter = app.quick_filter.next();
    assert_eq!(app.quick_filter, data::QuickFilterMode::Active);
    app.quick_filter = app.quick_filter.next();
    assert_eq!(app.quick_filter, data::QuickFilterMode::Off);
}

#[test]
fn ux_p0_ctrl_backslash_is_removed_and_passes_through_to_live_pane() {
    let mut app = make_demo_app();
    app.panes[0].tmux_name = Some("corral-claude-live".into());
    app.panes[0].view_mode = data::PaneViewMode::Terminal;
    app.base_focus = crate::app::state::BaseFocus::Pane(0);

    let eff = app.update(key(KeyCode::Char('\\'), KeyModifiers::CONTROL));
    assert_eq!(app.base_focus, crate::app::state::BaseFocus::Pane(0));
    assert!(eff.iter().any(|e| matches!(e, Effect::ForwardKey { .. })));
}

#[test]
fn ux_p0_shell_pane_stays_out_of_sidebar_and_kills_tmux_on_close() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let orig_order_len = app.data.order.len();
    app.update(Action::HostedCreated {
        key: "shell:abc12345".into(),
        pending_key: None,
        tmux_name: "corral-shell-abc12345".into(),
        runtime: "shell".into(),
        cwd: "/tmp".into(),
        as_split: true,
    });
    assert_eq!(
        app.data.order.len(),
        orig_order_len,
        "free shell must not enter sidebar order"
    );
    let shell_idx = app
        .panes
        .iter()
        .position(|p| p.session_key == "shell:abc12345")
        .expect("shell pane mounted");
    assert_eq!(
        app.panes[shell_idx].tmux_name.as_deref(),
        Some("corral-shell-abc12345")
    );

    // Closing the shell pane emits KillTmuxSession so no orphan tmux shell leaks
    app.close_pane(shell_idx);
    let eff = app.initial_effects();
    assert!(
        eff.iter()
            .any(|e| matches!(e, Effect::KillTmuxSession(n) if n == "corral-shell-abc12345")),
        "closing shell pane must emit KillTmuxSession"
    );
}

#[test]
fn ux_p0_search_ranks_exact_match_above_loose_fuzzy_and_scrolls_cursor() {
    let mut app = make_demo_app();
    app.update(key(KeyCode::Char('f'), KeyModifiers::CONTROL));
    for ch in "auth".chars() {
        app.update(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let top_key = match app.top_modal() {
        Some(Modal::Search { hits, .. }) => hits.first().map(|h| h.key.clone()),
        _ => None,
    };
    assert_eq!(
        top_key.as_deref(),
        Some("claude:demo-login"),
        "exact conversation hit 'auth' must rank above sparse fuzzy title hit"
    );
}

#[test]
fn ux_p1_filter_row_keeps_focus_chip_visible_with_antigravity_at_39_cols() {
    let mut app = make_demo_app();
    app.runtime_filters.insert("antigravity".into());
    app.project_filters.insert("api-server".into());
    app.quick_filter = data::QuickFilterMode::Active;
    app.rebuild_rows(None);

    let backend = TestBackend::new(120, 36);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    let sb = app.hits.sidebar_rect;
    let fc = app.hits.focus_chip_rect;
    assert!(fc.width >= 6, "Focus/Active chip must retain full width");
    assert!(
        fc.x + fc.width <= sb.x + sb.width,
        "Focus/Active chip must stay inside sidebar width ({} + {} <= {})",
        fc.x,
        fc.width,
        sb.x + sb.width
    );
    let buf = term.backend().buffer();
    let row: String = (sb.x..sb.x + sb.width)
        .map(|x| buf[(x, fc.y)].symbol())
        .collect();
    assert!(
        row.contains("Active"),
        "Active chip text must remain fully visible: {row:?}"
    );
}

#[test]
fn runtime_surfaces_hide_uninstalled_agents_and_keep_the_cursor() {
    let mut app = make_demo_app();
    app.installed_runtimes
        .retain(|rt, _| matches!(rt.as_str(), "claude" | "pi"));
    app.installed_runtimes.insert("pi".into(), false);
    app.rebuild_rows(None);
    assert_eq!(app.agent_picker_items(), ["claude"]);
    assert_eq!(
        app.new_pane_menu_items()
            .iter()
            .map(|p| p.0)
            .collect::<Vec<_>>(),
        ["shell", "claude"]
    );
    assert!(app.data.sessions.values().any(|s| s.runtime != "claude"));
    assert!(app
        .visible_session_keys()
        .iter()
        .all(|k| k.starts_with("claude:") || k.starts_with("shell:")));
    app.open_actions_modal();
    assert!(
        matches!(app.top_modal(), Some(Modal::Actions { choices, .. }) if choices.iter().filter_map(|c| match c {
        crate::app::modal::ActionChoice::NewFromHistory { runtime, .. } => Some(runtime.as_str()),
        _ => None,
    }).eq(["claude"]))
    );
    app.update(key(KeyCode::Esc, KeyModifiers::NONE));
    app.update(key(KeyCode::Char('n'), KeyModifiers::CONTROL));

    let backend = TestBackend::new(120, 36);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert!(
        app.hits.modal_cursor.is_some(),
        "NewSession Filter input must expose hardware cursor"
    );

    app.update(key(KeyCode::Right, KeyModifiers::NONE));
    app.update(key(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(app.hits.ns_rt_rects.len(), 1);
    assert!(matches!(app.top_modal(), Some(Modal::NewSession(ns))
        if ns.runtimes == ["claude"] && ns.runtime_cursor == 0
        && ns.quick_starts.iter().all(|c| c.runtime_id == "claude")));

    app.update(key(KeyCode::Esc, KeyModifiers::NONE));
    app.installed_runtimes.clear();
    app.open_new_session_modal();
    app.update(key(KeyCode::Right, KeyModifiers::NONE));
    let effects = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.is_empty());
    assert!(matches!(app.top_modal(), Some(Modal::NewSession(ns)) if ns.runtimes.is_empty()));
}

#[test]
fn ux_p2_wrap_text_breaks_on_word_boundaries() {
    let lines = ui::wrap_text(
        "Updated token cache implementation for task #00. All tests pass.",
        58,
    );
    assert!(
        !lines
            .iter()
            .any(|l| l.ends_with("test") || l.starts_with("s pass")),
        "wrap_text must not split 'tests' mid-word: {lines:?}"
    );
}

#[test]
fn new_session_modal_highlights_both_project_and_agent_and_scrolls() {
    for dark in [true, false] {
        let mut app = make_demo_app();
        app.palette = if dark {
            Palette::dark()
        } else {
            Palette::light()
        };
        let pal = app.palette;
        app.update(key(KeyCode::Char('n'), KeyModifiers::CONTROL));

        let backend = TestBackend::new(120, 32);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();

        // Column 0 focused: project 0 has active selection_bg + "▎",
        // while agent 0 ALSO keeps passive split_active + "✓".
        let (p0_rect, p0_idx) = app.hits.ns_proj_rects[0];
        assert_eq!(p0_idx, 0);
        let (a0_rect, a0_idx) = app.hits.ns_rt_rects[0];
        assert_eq!(a0_idx, 0);
        {
            let buf = term.backend().buffer();
            assert_eq!(buf[(p0_rect.x, p0_rect.y)].symbol(), "▎");
            assert_eq!(buf[(p0_rect.x + 2, p0_rect.y)].bg, pal.selection_bg);
            assert_ne!(buf[(p0_rect.x + 2, p0_rect.y)].bg, pal.panel);
            assert_eq!(buf[(a0_rect.x + 1, a0_rect.y)].symbol(), "✓");
            assert_eq!(buf[(a0_rect.x + 3, a0_rect.y)].bg, pal.split_active);
            assert_ne!(buf[(a0_rect.x + 3, a0_rect.y)].bg, pal.panel);
        }

        // Clicking project 1 moves focus to Assistant column, yet project 1 MUST stay
        // visibly highlighted (split_active + "✓") while agent 0 lights up (selection_bg + "▎").
        let (p1_rect, p1_idx) = app.hits.ns_proj_rects[1];
        assert_eq!(p1_idx, 1);
        app.update(Action::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: p1_rect.x + 2,
            row: p1_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        app.update(key(KeyCode::Down, KeyModifiers::NONE)); // move agent cursor to 1 (Codex)

        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let (p1_rect_after, _) = app.hits.ns_proj_rects[1];
        let (a1_rect, a1_idx) = app.hits.ns_rt_rects[1];
        assert_eq!(a1_idx, 1);
        {
            let buf = term.backend().buffer();
            assert_eq!(buf[(p1_rect_after.x, p1_rect_after.y)].symbol(), "✓");
            assert_eq!(
                buf[(p1_rect_after.x + 2, p1_rect_after.y)].bg,
                pal.split_active
            );
            assert_eq!(buf[(a1_rect.x + 1, a1_rect.y)].symbol(), "▎");
            assert_eq!(buf[(a1_rect.x + 3, a1_rect.y)].bg, pal.selection_bg);
        }
    }

    // Scroll check: moving cursor down across 12 projects keeps highlighted row visible.
    let mut app = make_demo_app();
    app.update(key(KeyCode::Char('n'), KeyModifiers::CONTROL));
    if let Some(Modal::NewSession(ns)) = app.modals.last_mut() {
        ns.projects = (0..12)
            .map(|i| (format!("proj-{i:02}"), format!("/tmp/proj-{i:02}")))
            .collect();
        ns.project_cursor = 10;
        ns.column = 0;
    }
    let backend = TestBackend::new(100, 22);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let hit_10 = app
        .hits
        .ns_proj_rects
        .iter()
        .find(|&&(_, idx)| idx == 10)
        .copied()
        .expect("scrolled project 10 must be visible in ns_proj_rects");
    assert_eq!(
        term.backend().buffer()[(hit_10.0.x, hit_10.0.y)].symbol(),
        "▎"
    );
    assert_eq!(
        term.backend().buffer()[(hit_10.0.x + 2, hit_10.0.y)].bg,
        app.palette.selection_bg
    );
}

#[test]
fn new_session_opens_single_pane_while_new_pane_menu_opens_split() {
    let mut app = make_demo_app();
    app.is_demo = false;
    assert_eq!(app.panes.len(), 1);
    let initial_key = app.panes[0].session_key.clone();

    // 1. Ctrl+N -> select project -> select agent -> Enter must emit SpawnHosted { as_split: false }
    app.update(key(KeyCode::Char('n'), KeyModifiers::CONTROL));
    app.update(key(KeyCode::Right, KeyModifiers::NONE));
    let eff = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        eff.iter().any(|e| matches!(
            e,
            Effect::SpawnHosted {
                as_split: false,
                ..
            }
        )),
        "NewSession modal must spawn with as_split=false: {eff:?}"
    );

    // HostedCreated { as_split: false } opens a SINGLE pane (not split beside previous session)
    let eff_created = app.update(Action::HostedCreated {
        key: "claude:fresh-single-1".into(),
        pending_key: None,
        tmux_name: "corral-claude-fresh001".into(),
        runtime: "claude".into(),
        cwd: "/tmp/proj".into(),
        as_split: false,
    });
    assert_eq!(
        app.panes.len(),
        1,
        "new session from Ctrl+N must open in a single pane, not split"
    );
    assert_eq!(app.panes[0].session_key, "claude:fresh-single-1");
    assert_ne!(app.panes[0].session_key, initial_key);
    assert_eq!(app.base_focus, crate::app::state::BaseFocus::Pane(0));
    assert!(
        !eff_created
            .iter()
            .any(|e| matches!(e, Effect::SyncSplitGroup { .. })),
        "single-pane new session must never create a split group"
    );

    // 2. "+ New pane" menu -> Enter must emit SpawnHosted { as_split: true } and open split
    app.push_modal(Modal::NewPaneMenu { cursor: 1 });
    let eff_split = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    let pk_split = eff_split.iter().find_map(|e| match e {
        Effect::SpawnHosted {
            pending_key,
            as_split: true,
            ..
        } => Some(pending_key.clone()),
        _ => None,
    });
    assert!(
        pk_split.is_some(),
        "NewPaneMenu must spawn with as_split=true: {eff_split:?}"
    );
    app.update(Action::HostedCreated {
        key: "codex:split-pane-2".into(),
        pending_key: pk_split.flatten(),
        tmux_name: "corral-codex-split002".into(),
        runtime: "codex".into(),
        cwd: "/tmp/proj".into(),
        as_split: true,
    });
    assert_eq!(
        app.panes.len(),
        2,
        "explicit + New pane must add a split pane"
    );
    assert_eq!(app.panes[1].session_key, "codex:split-pane-2");
    assert_eq!(app.base_focus, crate::app::state::BaseFocus::Pane(1));
}

#[test]
fn new_session_quick_start_chips_align_by_column() {
    let mut app = make_demo_app();
    app.update(key(KeyCode::Char('n'), KeyModifiers::CONTROL));
    if let Some(Modal::NewSession(ns)) = app.modals.last_mut() {
        ns.quick_starts = vec![
            ("antigravity", "Codes"),
            ("antigravity", "Corral"),
            ("pi", "Corral"),
            ("pi", "PocketDesktop"),
            ("pi", "SeshKit"),
            ("antigravity", "NeatMark"),
            ("pi", "NeatMark"),
            ("pi", "Codes"),
        ]
        .into_iter()
        .map(|(rt, lbl)| crate::infra::data::RecentCombo {
            runtime_id: rt.into(),
            cwd: format!("/tmp/{lbl}"),
            project_label: lbl.into(),
        })
        .collect();
    }
    let backend = TestBackend::new(140, 32);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    assert_eq!(
        app.hits.ns_qs_rects.len(),
        8,
        "all 8 quick-start chips should fit in 2x4 aligned grid"
    );
    for col in 0..4 {
        let (top, top_i) = app.hits.ns_qs_rects[col];
        let (bot, bot_i) = app.hits.ns_qs_rects[col + 4];
        assert_eq!(top_i, col);
        assert_eq!(bot_i, col + 4);
        assert_eq!(
            top.x, bot.x,
            "column {col} leading X must align across rows"
        );
        assert_eq!(
            top.width, bot.width,
            "column {col} width must align across rows"
        );
        assert_eq!(top.y + 1, bot.y);
    }
}

#[test]
fn sidebar_bidirectional_sticky_headers_stack_and_jump_cleanly() {
    let mut app = make_demo_app();
    let now = crate::infra::data::now_epoch();
    app.data.sessions.clear();
    app.data.order.clear();
    app.data.pinned_sessions.clear();
    app.data.groups.clear();

    // Build 4 sections: Pinned (3), Today (6), Yesterday (4), Older (5)
    let add = |app: &mut AppState, key: &str, mtime: f64, pinned: bool| {
        let (rt, id) = key.split_once(':').unwrap();
        app.data.sessions.insert(
            key.into(),
            crate::infra::data::SessionItem {
                key: key.into(),
                runtime: rt.into(),
                id: id.into(),
                path: String::new(),
                cwd: "/tmp/corral".into(),
                project_label: "corral".into(),
                title: format!("Session {id}"),
                mtime,
                live: false,
                hosted_tmux_name: None,
                loop_count: Some(3),
                first_user_msg: String::new(),
                last_user_msg: String::new(),
                last_agent_msg: String::new(),
                status_tag: "done".into(),
                dot: crate::infra::data::AttentionDot::None,
                needs_attention: false,
                completion_id: String::new(),
                terminal_error_retryable: None,
                event_time: None,
                question_token: None,
                delegated_run: None,
            },
        );
        app.data.order.push(key.into());
        if pinned {
            app.data.pinned_sessions.insert(key.into(), mtime);
        }
    };
    let local_noon = |days_ago: i64| -> f64 {
        use chrono::{Duration, Local, NaiveTime, TimeZone};
        let date = Local::now().date_naive() - Duration::days(days_ago);
        let naive = date.and_time(NaiveTime::from_hms_opt(12, 0, 0).unwrap());
        Local
            .from_local_datetime(&naive)
            .earliest()
            .map(|dt| dt.timestamp() as f64)
            .unwrap_or(now - 86400.0 * days_ago as f64)
    };
    let today_ts = local_noon(0);
    let yest_ts = local_noon(1);
    let older_ts = local_noon(10);
    for i in 0..3 {
        add(
            &mut app,
            &format!("claude:pin-{i}"),
            today_ts - 10.0 - i as f64,
            true,
        );
    }
    for i in 0..6 {
        add(
            &mut app,
            &format!("codex:today-{i}"),
            today_ts - 120.0 - i as f64,
            false,
        );
    }
    for i in 0..4 {
        add(&mut app, &format!("pi:yest-{i}"), yest_ts - i as f64, false);
    }
    for i in 0..5 {
        add(
            &mut app,
            &format!("cursor:old-{i}"),
            older_ts - i as f64,
            false,
        );
    }
    app.older_expanded = true;
    app.rebuild_rows(None);
    assert_eq!(app.section_anchors.len(), 4);

    let backend = TestBackend::new(120, 26); // list_area.height = 20
    let mut term = Terminal::new(backend).unwrap();

    // 1. At scroll=0: top stack empty, bottom stack shows Yesterday & Older
    app.list_scroll_lines = 0;
    app.scroll_to_selected = false;
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert!(
        !app.hits.sticky_anchor_rects.is_empty(),
        "bottom sticky anchors should appear when lower sections are off-screen"
    );
    let list_top = app.hits.list_rect.y;
    assert!(
        app.hits
            .sticky_anchor_rects
            .iter()
            .all(|(r, _, _)| r.y > list_top),
        "at scroll=0 there should be no top-stacked headers"
    );

    // 2. Scroll deep into Older: top stack shows Pinned, Today, Yesterday; bottom stack empty
    let older_start = app.section_anchors[3].start_line;
    let today_start = app.section_anchors[1].start_line;
    app.list_scroll_lines = older_start + 3;
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let top_rects: Vec<_> = app
        .hits
        .sticky_anchor_rects
        .iter()
        .filter(|(r, _, _)| r.y < list_top + 4)
        .copied()
        .collect();
    assert_eq!(
        top_rects.len(),
        3,
        "scrolling deep into Older must stack Pinned, Today, Yesterday at top"
    );

    // 3. Click the stacked "Today" header (2nd top row) -> jumps straight back to Today!
    let (today_rect, target_line, _) = top_rects[1];
    assert_eq!(target_line, today_start);
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: today_rect.x + 2,
        row: today_rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(app.list_scroll_lines, today_start);

    // Re-render: Today popped out of top stack (only Pinned remains on top), bottom stack shows off-screen lower sections
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let top_after: Vec<_> = app
        .hits
        .sticky_anchor_rects
        .iter()
        .filter(|(r, _, _)| r.y < list_top + 4)
        .copied()
        .collect();
    assert_eq!(
        top_after.len(),
        1,
        "after jumping to Today, only Pinned should remain docked at top"
    );
}

#[test]
fn workspace_reloaded_refreshes_cached_open_pane_and_updates_your_prompts_hud() {
    let mut ws = data::WorkspaceData::default();
    let key = "antigravity:f938d3fc-test".to_string();
    let initial_session = data::SessionItem {
        key: key.clone(),
        runtime: "antigravity".into(),
        id: "f938d3fc-test".into(),
        path: "/tmp/nonexistent-antigravity-transcript.jsonl".into(),
        cwd: "/Users/dev/Corral".into(),
        project_label: "Corral".into(),
        title: "Corral Rust 回归测试计划".into(),
        mtime: 1_700_000_000.0,
        live: true,
        hosted_tmux_name: Some("corral-antigravity-test".into()),
        loop_count: Some(100),
        first_user_msg: "prompt 1".into(),
        last_user_msg: "小伙子挺聪明啊".into(),
        last_agent_msg: "reply 6".into(),
        status_tag: "running".into(),
        dot: data::AttentionDot::Working,
        needs_attention: true,
        completion_id: String::new(),
        terminal_error_retryable: None,
        event_time: None,
        question_token: None,
        delegated_run: None,
    };
    ws.sessions.insert(key.clone(), initial_session.clone());
    ws.order.push(key.clone());

    let initial_msgs: Vec<data::ConversationMessage> = (1..=6)
        .map(|i| data::ConversationMessage {
            role: "user".into(),
            text: format!("prompt {i}"),
            timestamp: Some(format!("13:0{i}")),
            ..Default::default()
        })
        .collect();
    let mut convs = HashMap::new();
    convs.insert(key.clone(), initial_msgs);

    let mut app = AppState::new(
        ws.clone(),
        Palette::light(),
        convs,
        None,
        0.0,
        HashMap::from([("antigravity".into(), true)]),
        false,
        false,
    );
    app.panes[0].hud_expanded = true;

    // Before update: Your prompts (6) renders 6 items, and no reload is queued when unchanged.
    assert!(
        app.initial_effects()
            .iter()
            .all(|e| !matches!(e, Effect::LoadConversation(_))),
        "unchanged preloaded conversation should not trigger redundant LoadConversation"
    );
    let backend = TestBackend::new(120, 30);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let before_text: String = term
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(before_text.contains("Your prompts (6)"));

    // WorkspaceReloaded arrives with newer mtime / loop_count / last_user_msg (prompts 7 & 8).
    let mut updated_ws = ws.clone();
    let updated_session = data::SessionItem {
        mtime: 1_700_001_000.0,
        loop_count: Some(335),
        last_user_msg: "然后tui和mac的会话列表".into(),
        ..initial_session
    };
    updated_ws
        .sessions
        .insert(key.clone(), updated_session.clone());
    let reload_effects = app.update(Action::WorkspaceReloaded(updated_ws));
    assert!(
        reload_effects
            .iter()
            .any(|e| matches!(e, Effect::LoadConversation(s) if s.key == key)),
        "WorkspaceReloaded must trigger LoadConversation when an open pane's session changed"
    );
    // Stale-while-revalidate: existing 6 prompts remain visible while reload is in flight.
    assert_eq!(app.conversations.get(&key).map(Vec::len), Some(6));

    // Background reload finishes with 8 prompts -> HUD updates immediately to Your prompts (8).
    let mut refreshed_msgs = app.conversations.get(&key).cloned().unwrap();
    refreshed_msgs.push(data::ConversationMessage {
        role: "user".into(),
        text: "这个地方制表每一列对齐".into(),
        timestamp: Some("13:34".into()),
        ..Default::default()
    });
    refreshed_msgs.push(data::ConversationMessage {
        role: "user".into(),
        text: "然后tui和mac的会话列表".into(),
        timestamp: Some("13:38".into()),
        ..Default::default()
    });
    let post_effects = app.update(Action::ConversationLoaded {
        key: key.clone(),
        messages: refreshed_msgs,
        stamp: SessionConvStamp::from_session(&updated_session),
        file_fp: 42,
    });
    assert!(
        !post_effects
            .iter()
            .any(|e| matches!(e, Effect::LoadConversation(_))),
        "ConversationLoaded with current stamp must not re-queue LoadConversation: {post_effects:?}"
    );
    assert_eq!(app.conv_generations.get(&key).copied(), Some(1));

    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let buf = term.backend().buffer();
    let mut after_text = String::new();
    for y in 0..buf.area.height {
        let mut x = 0u16;
        while x < buf.area.width {
            let sym = buf[(x, y)].symbol();
            after_text.push_str(sym);
            let step = unicode_width::UnicodeWidthStr::width(sym).max(1) as u16;
            x = x.saturating_add(step);
        }
        after_text.push('\n');
    }
    assert!(
        after_text.contains("Your prompts (8)"),
        "HUD must update to Your prompts (8) after live reload"
    );
    assert!(
        after_text.contains("这个地方制表每一列对齐"),
        "missing prompt 7 in rendered HUD; buffer={after_text}"
    );
    assert!(
        after_text.contains("然后tui和mac的会话列表"),
        "missing prompt 8 in rendered HUD; buffer={after_text}"
    );
}

#[test]
fn conversation_loaded_queues_followup_when_workspace_updated_mid_flight() {
    let mut ws = data::WorkspaceData::default();
    let key = "codex:midflight".to_string();
    let s1 = data::SessionItem {
        key: key.clone(),
        runtime: "codex".into(),
        id: "midflight".into(),
        path: "/tmp/midflight.jsonl".into(),
        cwd: "/tmp/proj".into(),
        project_label: "proj".into(),
        title: "Midflight".into(),
        mtime: 100.0,
        live: true,
        hosted_tmux_name: None,
        loop_count: Some(1),
        first_user_msg: "one".into(),
        last_user_msg: "one".into(),
        last_agent_msg: "r1".into(),
        status_tag: "running".into(),
        dot: data::AttentionDot::Working,
        needs_attention: true,
        completion_id: String::new(),
        terminal_error_retryable: None,
        event_time: None,
        question_token: None,
        delegated_run: None,
    };
    ws.sessions.insert(key.clone(), s1.clone());
    ws.order.push(key.clone());

    let mut app = AppState::new(
        ws.clone(),
        Palette::dark(),
        HashMap::new(),
        None,
        0.0,
        HashMap::from([("codex".into(), true)]),
        false,
        false,
    );
    let init_effects = app.initial_effects();
    assert!(init_effects
        .iter()
        .any(|e| matches!(e, Effect::LoadConversation(s) if s.key == key)));

    // While s1 load is in flight, WorkspaceReloaded delivers s2.
    let mut ws2 = ws.clone();
    let s2 = data::SessionItem {
        mtime: 200.0,
        loop_count: Some(2),
        last_user_msg: "two".into(),
        ..s1.clone()
    };
    ws2.sessions.insert(key.clone(), s2.clone());
    let mid_effects = app.update(Action::WorkspaceReloaded(ws2));
    assert!(
        mid_effects
            .iter()
            .all(|e| !matches!(e, Effect::LoadConversation(_))),
        "must not duplicate LoadConversation while one is already pending"
    );

    // When s1 finishes loading, AppState sees current stamp is s2 != s1 and queues a follow-up reload.
    let followup = app.update(Action::ConversationLoaded {
        key: key.clone(),
        messages: vec![data::ConversationMessage {
            role: "user".into(),
            text: "one".into(),
            timestamp: Some("10:00".into()),
            ..Default::default()
        }],
        stamp: SessionConvStamp::from_session(&s1),
        file_fp: 11,
    });
    assert!(
        followup.iter().any(
            |e| matches!(e, Effect::LoadConversation(s) if s.key == key && s.loop_count == Some(2))
        ),
        "stale in-flight ConversationLoaded must immediately queue a reload for the newer stamp"
    );

    // Transient empty read must not wipe existing cached messages.
    let _ = app.update(Action::ConversationLoaded {
        key: key.clone(),
        messages: Vec::new(),
        stamp: SessionConvStamp::from_session(&s2),
        file_fp: 12,
    });
    assert_eq!(
        app.conversations.get(&key).map(Vec::len),
        Some(1),
        "empty reload must preserve previously cached prompts"
    );
}

#[test]
fn expanding_hud_emits_check_conversation_freshness_effect() {
    let mut ws = data::WorkspaceData::default();
    let key = "claude:hud-expand".to_string();
    ws.sessions.insert(
        key.clone(),
        data::SessionItem {
            key: key.clone(),
            runtime: "claude".into(),
            id: "hud-expand".into(),
            path: "/tmp/claude-hud.jsonl".into(),
            cwd: "/tmp/proj".into(),
            project_label: "proj".into(),
            title: "HUD expand".into(),
            mtime: 100.0,
            live: false,
            hosted_tmux_name: None,
            loop_count: Some(1),
            first_user_msg: "hi".into(),
            last_user_msg: "hi".into(),
            last_agent_msg: "hello".into(),
            status_tag: String::new(),
            dot: data::AttentionDot::None,
            needs_attention: false,
            completion_id: String::new(),
            terminal_error_retryable: None,
            event_time: None,
            question_token: None,
            delegated_run: None,
        },
    );
    ws.order.push(key.clone());
    let mut convs = HashMap::new();
    convs.insert(
        key.clone(),
        vec![data::ConversationMessage {
            role: "user".into(),
            text: "hi".into(),
            timestamp: Some("10:00".into()),
            ..Default::default()
        }],
    );
    let mut app = AppState::new(
        ws,
        Palette::dark(),
        convs,
        None,
        0.0,
        HashMap::from([("claude".into(), true)]),
        false,
        false,
    );
    app.panes[0].hud_expanded = false;
    // Ctrl+G is permanently removed (owner ruling 2026-12-08)
    let eff_g = app.update(Action::Key(KeyEvent::new(
        KeyCode::Char('g'),
        KeyModifiers::CONTROL,
    )));
    assert!(!app.panes[0].hud_expanded, "Ctrl+G must not expand HUD");
    assert!(
        !eff_g
            .iter()
            .any(|e| matches!(e, Effect::CheckConversationFreshness)),
        "Ctrl+G must not trigger HUD freshness check"
    );

    // Clicking the HUD header expands HUD and checks backing-file freshness immediately
    let backend = TestBackend::new(120, 30);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let hdr = app
        .hits
        .hud_rects
        .first()
        .expect("HUD header rect should be rendered")
        .0;
    let eff = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: hdr.x + 1,
        row: hdr.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.panes[0].hud_expanded);
    assert!(
        eff.iter()
            .any(|e| matches!(e, Effect::CheckConversationFreshness)),
        "Clicking HUD header to expand should check backing-file freshness immediately"
    );
}

#[test]
fn conversation_file_fingerprint_tracks_dedicated_and_companion_files_but_skips_opencode() {
    let base = std::env::temp_dir().join(format!("corral-tui-conv-fp-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let logs = base
        .join("brain")
        .join("cid-123")
        .join(".system_generated")
        .join("logs");
    let conv_dir = base.join("conversations");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::create_dir_all(&conv_dir).unwrap();
    let transcript = logs.join("transcript_full.jsonl");
    let companion = conv_dir.join("cid-123.db");
    std::fs::write(&transcript, "{\"role\":\"user\",\"text\":\"a\"}\n").unwrap();

    let make_item = |rt: &str, path: &std::path::Path| data::SessionItem {
        key: format!("{rt}:cid-123"),
        runtime: rt.into(),
        id: "cid-123".into(),
        path: path.to_string_lossy().into_owned(),
        cwd: "/tmp".into(),
        project_label: "tmp".into(),
        title: "t".into(),
        mtime: 1.0,
        live: true,
        hosted_tmux_name: None,
        loop_count: None,
        first_user_msg: String::new(),
        last_user_msg: String::new(),
        last_agent_msg: String::new(),
        status_tag: String::new(),
        dot: data::AttentionDot::None,
        needs_attention: false,
        completion_id: String::new(),
        terminal_error_retryable: None,
        event_time: None,
        question_token: None,
        delegated_run: None,
    };

    let ag = make_item("antigravity", &transcript);
    let fp1 = data::conversation_file_fingerprint(&ag);
    assert_ne!(fp1, 0);

    // Appending a new prompt to transcript_full.jsonl changes the fingerprint.
    std::fs::write(
        &transcript,
        "{\"role\":\"user\",\"text\":\"a\"}\n{\"role\":\"user\",\"text\":\"b\"}\n",
    )
    .unwrap();
    let fp2 = data::conversation_file_fingerprint(&ag);
    assert_ne!(fp2, fp1);

    // Writing Antigravity's companion DB also changes the fingerprint.
    std::fs::write(&companion, b"sqlite-companion-bytes").unwrap();
    let fp3 = data::conversation_file_fingerprint(&ag);
    assert_ne!(fp3, fp2);

    // Shared-DB OpenCode must return 0 so other sessions writing opencode.db do not thrash it.
    let oc = make_item("opencode", &transcript);
    assert_eq!(data::conversation_file_fingerprint(&oc), 0);

    let _ = std::fs::remove_dir_all(&base);
}
