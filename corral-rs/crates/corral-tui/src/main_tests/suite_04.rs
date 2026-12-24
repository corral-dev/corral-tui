use super::*;

#[test]
fn smartlist_collapsed_header_renders_dominant_status_dot_and_hides_when_expanded() {
    use crate::app::state::SidebarRow;
    use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};

    let mut app = make_demo_app();
    app.is_demo = false;
    app.smart_available = true;
    app.smart_enabled = true;
    let now = data::now_epoch();
    // Ensure at least 8 distinct sessions so every smart group has non-overlapping members.
    while app.data.order.len() < 8 {
        let idx = app.data.order.len();
        let mut s = app.data.sessions.get(&app.data.order[0]).unwrap().clone();
        s.key = format!("codex:rollup-{idx}");
        s.title = format!("Rollup Session {idx}");
        s.dot = data::AttentionDot::None;
        app.data.order.push(s.key.clone());
        app.data.sessions.insert(s.key.clone(), s);
    }
    let keys: Vec<String> = app.data.order.iter().take(8).cloned().collect();
    app.data.sessions.get_mut(&keys[0]).unwrap().dot = data::AttentionDot::Working;
    app.data.sessions.get_mut(&keys[1]).unwrap().dot = data::AttentionDot::Waiting;
    app.data.sessions.get_mut(&keys[2]).unwrap().dot = data::AttentionDot::Unread;
    app.data.sessions.get_mut(&keys[3]).unwrap().dot = data::AttentionDot::Working;
    app.data.sessions.get_mut(&keys[4]).unwrap().dot = data::AttentionDot::Waiting;
    app.data.sessions.get_mut(&keys[5]).unwrap().dot = data::AttentionDot::None;
    app.data.sessions.get_mut(&keys[6]).unwrap().dot = data::AttentionDot::Working;
    app.data.sessions.get_mut(&keys[7]).unwrap().dot = data::AttentionDot::None;

    let mk = |idx: usize| SmartListMember {
        key: keys[idx].clone(),
        ref_id: keys[idx].clone(),
        title: format!("Title {idx}"),
        runtime: "codex".into(),
        mtime: now - (idx as f64) * 5.0,
        effective_active_at: now - (idx as f64) * 5.0,
        live: true,
        attention_kind: "none".into(),
        project: "Corral".into(),
    };
    let snapshot = SmartListSnapshot {
        schema_version: 1,
        revision: 9,
        generated_at: now,
        session_ttl_seconds: 129600.0,
        staging_new: vec![],
        pinned_active: vec![],
        groups: vec![
            SmartListGroup {
                id: "grp_red".into(),
                name: "Red Group".into(),
                desc: String::new(),
                last_active_at: now,
                session_count: 3,
                sessions: vec![mk(0), mk(1), mk(2)], // green + yellow + red -> red
                ..Default::default()
            },
            SmartListGroup {
                id: "grp_yellow".into(),
                name: "Yellow Group".into(),
                desc: String::new(),
                last_active_at: now - 10.0,
                session_count: 2,
                sessions: vec![mk(3), mk(4)], // green + yellow -> yellow
                ..Default::default()
            },
            SmartListGroup {
                id: "grp_green".into(),
                name: "Green Group".into(),
                desc: String::new(),
                last_active_at: now - 20.0,
                session_count: 2,
                sessions: vec![mk(5), mk(6)], // none + green -> green
                ..Default::default()
            },
            SmartListGroup {
                id: "grp_plain".into(),
                name: "Plain Group".into(),
                desc: String::new(),
                last_active_at: now - 30.0,
                session_count: 1,
                sessions: vec![mk(7)], // none -> none
                ..Default::default()
            },
        ],
        fallback_recent: vec![],
        sections: None,
        failure_state: None,
    };
    app.update(Action::SmartListSnapshot {
        snapshot,
        refreshing: false,
    });

    // All 4 groups default expanded -> every header must hide its rollup dot.
    for row in &app.rows {
        if let SidebarRow::SmartSectionHeader { status_dot, .. } = row {
            assert_eq!(
                *status_dot,
                data::AttentionDot::None,
                "expanded smart group header must not display a rollup dot"
            );
        }
    }

    // Collapse all 4 groups and verify exact precedence (red > yellow > green > none) + rendered buffer.
    for id in [
        "smart.group.grp_red",
        "smart.group.grp_yellow",
        "smart.group.grp_green",
        "smart.group.grp_plain",
    ] {
        app.smart_section_collapsed.insert(id.to_string(), true);
    }
    app.rebuild_rows(None);

    let expected = [
        (
            "smart.group.grp_red",
            data::AttentionDot::Unread,
            Some(app.palette.error),
        ),
        (
            "smart.group.grp_yellow",
            data::AttentionDot::Waiting,
            Some(app.palette.warning),
        ),
        (
            "smart.group.grp_green",
            data::AttentionDot::Working,
            Some(app.palette.success),
        ),
        ("smart.group.grp_plain", data::AttentionDot::None, None),
    ];

    let backend = ratatui::backend::TestBackend::new(120, 40);
    let mut term = ratatui::Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    for (sec_id, exp_dot, exp_color) in expected {
        let row_idx = app
            .rows
            .iter()
            .position(|r| matches!(r, SidebarRow::SmartSectionHeader { section_id, .. } if section_id == sec_id))
            .unwrap_or_else(|| panic!("missing header for {sec_id}"));
        match &app.rows[row_idx] {
            SidebarRow::SmartSectionHeader {
                status_dot,
                collapsed,
                ..
            } => {
                assert!(*collapsed);
                assert_eq!(*status_dot, exp_dot, "wrong rollup dot for {sec_id}");
            }
            _ => unreachable!(),
        }
        let &(rect, _) = app
            .hits
            .list_row_rects
            .iter()
            .find(|&&(_, idx)| idx == row_idx)
            .unwrap_or_else(|| panic!("missing rendered rect for {sec_id}"));
        let buf = term.backend().buffer();
        let mut found_dot_color = None;
        for x in rect.x..(rect.x + rect.width) {
            let cell = buf.cell((x, rect.y)).unwrap();
            if cell.symbol() == "●" {
                found_dot_color = Some(cell.fg);
                break;
            }
        }
        assert_eq!(
            found_dot_color, exp_color,
            "rendered header dot color mismatch for {sec_id}"
        );
    }
}

#[test]
fn smartlist_sticky_dock_renders_rollup_dot_for_offscreen_expanded_group() {
    use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};

    let mut app = make_demo_app();
    app.is_demo = false;
    app.smart_available = true;
    app.smart_enabled = true;
    let now = data::now_epoch();
    while app.data.order.len() < 8 {
        let idx = app.data.order.len();
        let mut s = app.data.sessions.get(&app.data.order[0]).unwrap().clone();
        s.key = format!("codex:sticky-{idx}");
        s.title = format!("Sticky Session {idx}");
        s.dot = data::AttentionDot::None;
        app.data.order.push(s.key.clone());
        app.data.sessions.insert(s.key.clone(), s);
    }
    let keys: Vec<String> = app.data.order.iter().take(8).cloned().collect();
    for k in &keys {
        app.data.sessions.get_mut(k).unwrap().dot = data::AttentionDot::None;
    }
    // Put a red unread dot in the last group, which will be docked at the bottom in a short viewport.
    app.data.sessions.get_mut(&keys[7]).unwrap().dot = data::AttentionDot::Unread;

    let mk = |idx: usize| SmartListMember {
        key: keys[idx].clone(),
        ref_id: keys[idx].clone(),
        title: format!("Title {idx}"),
        runtime: "codex".into(),
        mtime: now - (idx as f64) * 5.0,
        effective_active_at: now - (idx as f64) * 5.0,
        live: true,
        attention_kind: "none".into(),
        project: "Corral".into(),
    };
    let snapshot = SmartListSnapshot {
        schema_version: 1,
        revision: 10,
        generated_at: now,
        session_ttl_seconds: 129600.0,
        staging_new: vec![],
        pinned_active: vec![],
        groups: vec![
            SmartListGroup {
                id: "grp_top1".into(),
                name: "Top One".into(),
                desc: String::new(),
                last_active_at: now,
                session_count: 3,
                sessions: vec![mk(0), mk(1), mk(2)],
                ..Default::default()
            },
            SmartListGroup {
                id: "grp_top2".into(),
                name: "Top Two".into(),
                desc: String::new(),
                last_active_at: now - 10.0,
                session_count: 3,
                sessions: vec![mk(3), mk(4), mk(5)],
                ..Default::default()
            },
            SmartListGroup {
                id: "grp_bottom_red".into(),
                name: "Bottom Red".into(),
                desc: String::new(),
                last_active_at: now - 20.0,
                session_count: 2,
                sessions: vec![mk(6), mk(7)],
                ..Default::default()
            },
        ],
        fallback_recent: vec![],
        sections: None,
        failure_state: None,
    };
    app.update(Action::SmartListSnapshot {
        snapshot,
        refreshing: false,
    });

    // Short height (20 rows) forces grp_bottom_red (expanded!) into the bottom sticky dock.
    let backend = ratatui::backend::TestBackend::new(100, 20);
    let mut term = ratatui::Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    let bottom_anchor = app
        .hits
        .sticky_anchor_rects
        .iter()
        .find(|(_, _, first_row)| {
            matches!(
                app.rows.get(*first_row),
                Some(crate::app::state::SidebarRow::SmartSectionHeader { section_id, .. })
                    if section_id == "smart.group.grp_bottom_red"
            )
        })
        .expect("expected grp_bottom_red to be stacked in bottom sticky dock");
    let (rect, _, _) = *bottom_anchor;
    let buf = term.backend().buffer();
    let mut found_dot_color = None;
    for x in rect.x..(rect.x + rect.width) {
        let cell = buf.cell((x, rect.y)).unwrap();
        if cell.symbol() == "●" {
            found_dot_color = Some(cell.fg);
            break;
        }
    }
    assert_eq!(
        found_dot_color,
        Some(app.palette.error),
        "bottom-docked stacked smart header must render its red rollup dot even when logically expanded"
    );
    assert_eq!(
        buf.cell((rect.x + 2, rect.y)).unwrap().symbol(),
        "▾",
        "expanded bottom-docked sticky header must render a left-aligned ▾ arrow"
    );
    assert_eq!(
        buf.cell((rect.x, rect.y)).unwrap().bg,
        app.palette.footer_bg,
        "sticky anchor row must sit on recessed footer_bg chrome"
    );
    let bottom_row_text: String = (rect.x..(rect.x + rect.width))
        .map(|x| buf.cell((x, rect.y)).unwrap().symbol())
        .collect();
    assert!(
        bottom_row_text.starts_with("  ▾ Bottom Red") && bottom_row_text.contains('─'),
        "expanded bottom sticky header must be left-aligned with ▾ and subtle rule, got: {bottom_row_text:?}"
    );
    assert!(
        bottom_row_text.trim_end().ends_with("● 2"),
        "bottom sticky header must keep rollup dot + count on the right, got: {bottom_row_text:?}"
    );

    // Collapsing grp_bottom_red flips its sticky dock indicator to ▸ while preserving the dot.
    app.smart_section_collapsed
        .insert("smart.group.grp_bottom_red".into(), true);
    app.rebuild_rows(None);
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let collapsed_bottom_anchor = app
        .hits
        .sticky_anchor_rects
        .iter()
        .find(|(_, _, first_row)| {
            matches!(
                app.rows.get(*first_row),
                Some(crate::app::state::SidebarRow::SmartSectionHeader { section_id, .. })
                    if section_id == "smart.group.grp_bottom_red"
            )
        })
        .expect("expected collapsed grp_bottom_red to remain stacked in bottom sticky dock");
    let (collapsed_rect, _, _) = *collapsed_bottom_anchor;
    let collapsed_buf = term.backend().buffer();
    let collapsed_row_text: String = (collapsed_rect.x..(collapsed_rect.x + collapsed_rect.width))
        .map(|x| collapsed_buf.cell((x, collapsed_rect.y)).unwrap().symbol())
        .collect();
    assert!(
        collapsed_row_text.starts_with("  ▸ Bottom Red") && collapsed_row_text.contains('─'),
        "collapsed bottom sticky header must render left-aligned ▸ with subtle rule, got: {collapsed_row_text:?}"
    );
    assert!(
        collapsed_row_text.trim_end().ends_with("● 2"),
        "collapsed bottom sticky header must keep rollup dot + count on the right, got: {collapsed_row_text:?}"
    );

    // Restore expanded state and scroll down so grp_top1 docks at the top with ▾ + count.
    app.smart_section_collapsed
        .insert("smart.group.grp_bottom_red".into(), false);
    app.rebuild_rows(None);
    app.list_scroll_lines = app.section_anchors[2].start_line;
    app.scroll_to_selected = false;
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let top_anchor = app
        .hits
        .sticky_anchor_rects
        .iter()
        .find(|(_, _, first_row)| {
            matches!(
                app.rows.get(*first_row),
                Some(crate::app::state::SidebarRow::SmartSectionHeader { section_id, .. })
                    if section_id == "smart.group.grp_top1"
            )
        })
        .expect("expected grp_top1 to be stacked in top sticky dock");
    let (top_rect, _, _) = *top_anchor;
    let top_buf = term.backend().buffer();
    let top_row_text: String = (top_rect.x..(top_rect.x + top_rect.width))
        .map(|x| top_buf.cell((x, top_rect.y)).unwrap().symbol())
        .collect();
    assert!(
        top_row_text.starts_with("  ▾ Top One") && top_row_text.contains('─'),
        "expanded top sticky header must be left-aligned with ▾ arrow and subtle rule, got: {top_row_text:?}"
    );
    assert!(
        top_row_text.trim_end().ends_with(" 3"),
        "top sticky header must show group count on the right, got: {top_row_text:?}"
    );
}

#[test]
fn smartlist_stable_order_prevents_live_group_jumping_and_disables_pin() {
    use crate::app::state::SidebarRow;
    use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};

    let mut app = make_demo_app();
    app.is_demo = false;
    app.read_only = false;
    app.smart_available = true;
    app.smart_enabled = true;
    let now = data::now_epoch();
    let keys: Vec<String> = app.data.order.iter().take(3).cloned().collect();
    assert!(keys.len() >= 3);
    app.data.sessions.get_mut(&keys[0]).unwrap().mtime = now - 10.0;
    app.data.sessions.get_mut(&keys[1]).unwrap().mtime = now - 100.0;

    let mk = |k: &str, t: f64| SmartListMember {
        key: k.to_string(),
        ref_id: k.to_string(),
        title: format!("Title {k}"),
        runtime: "codex".into(),
        mtime: t,
        effective_active_at: t,
        live: true,
        attention_kind: "none".into(),
        project: "Corral".into(),
    };
    let snap1 = SmartListSnapshot {
        schema_version: 1,
        revision: 1,
        generated_at: now,
        session_ttl_seconds: 129600.0,
        staging_new: vec![],
        pinned_active: vec![],
        groups: vec![
            SmartListGroup {
                id: "g1".into(),
                name: "First".into(),
                desc: String::new(),
                last_active_at: now - 10.0,
                session_count: 1,
                sessions: vec![mk(&keys[0], now - 10.0)],
                ..Default::default()
            },
            SmartListGroup {
                id: "g2".into(),
                name: "Second".into(),
                desc: String::new(),
                last_active_at: now - 100.0,
                session_count: 1,
                sessions: vec![mk(&keys[1], now - 100.0)],
                ..Default::default()
            },
        ],
        fallback_recent: vec![],
        sections: None,
        failure_state: None,
    };
    app.update(Action::SmartListSnapshot {
        snapshot: snap1,
        refreshing: false,
    });

    let header_ids = |app: &AppState| -> Vec<String> {
        app.rows
            .iter()
            .filter_map(|r| match r {
                SidebarRow::SmartSectionHeader { section_id, .. } => Some(section_id.clone()),
                _ => None,
            })
            .collect()
    };
    assert_eq!(header_ids(&app), vec!["smart.group.g1", "smart.group.g2"]);

    // Live mtime tick makes g2 much newer than g1 -> groups MUST NOT jump!
    app.data.sessions.get_mut(&keys[1]).unwrap().mtime = now + 50.0;
    app.rebuild_rows(None);
    assert_eq!(header_ids(&app), vec!["smart.group.g1", "smart.group.g2"]);

    // Pin shortcut (^P) must be a no-op while Smart List mode is active.
    let pin_effects = app.update(Action::Key(KeyEvent::new(
        KeyCode::Char('p'),
        KeyModifiers::CONTROL,
    )));
    assert!(
        !pin_effects
            .iter()
            .any(|e| matches!(e, Effect::TogglePinSession(_) | Effect::TogglePinGroup(_))),
        "pinning must be disabled in Smart List mode"
    );
}

#[test]
fn pointer_shape_covers_all_main_surfaces_and_never_ibeam() {
    let mut app = make_demo_app();
    let backend = TestBackend::new(140, 40);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();

    let center = |r: ratatui::layout::Rect| (r.x + r.width / 2, r.y + r.height / 2);

    // Resizer strip -> EwResize
    assert!(app.hits.resizer_rect.width > 0);
    let (rx, ry) = center(app.hits.resizer_rect);
    assert_eq!(resolve_pointer_shape(&app, rx, ry), PointerShape::EwResize);

    // While dragging resizer, even coordinates over a pane stay EwResize; releasing restores Default.
    assert!(!app.hits.pane_rects.is_empty());
    let pane_rect = app.hits.pane_rects[0];
    let pane_body = (
        pane_rect.x + pane_rect.width / 2,
        pane_rect.y + pane_rect.height / 2,
    );
    app.dragging_resizer = true;
    assert_eq!(
        resolve_pointer_shape(&app, pane_body.0, pane_body.1),
        PointerShape::EwResize
    );
    app.dragging_resizer = false;
    assert_eq!(
        resolve_pointer_shape(&app, pane_body.0, pane_body.1),
        PointerShape::Default
    );

    // Primary clickable controls -> Pointer
    for (label, rect) in [
        ("new_session", app.hits.new_session_rect),
        ("sidebar_toggle", app.hits.sidebar_toggle_rect),
        ("agent_chip", app.hits.agent_chip_rect),
        ("project_chip", app.hits.project_chip_rect),
        ("focus_chip", app.hits.focus_chip_rect),
        ("footer_brand", app.hits.footer_brand_rect),
    ] {
        assert!(rect.width > 0 && rect.height > 0, "{label} rect empty");
        let (x, y) = center(rect);
        assert_eq!(
            resolve_pointer_shape(&app, x, y),
            PointerShape::Pointer,
            "{label} must show Pointer"
        );
    }
    assert!(!app.hits.topbar_runtime_rects.is_empty());
    for (r, rt) in &app.hits.topbar_runtime_rects {
        let (x, y) = center(*r);
        assert_eq!(
            resolve_pointer_shape(&app, x, y),
            PointerShape::Pointer,
            "topbar runtime {rt} must show Pointer"
        );
    }
    assert!(!app.hits.footer_item_rects.is_empty());
    for (r, _) in &app.hits.footer_item_rects {
        let (x, y) = center(*r);
        assert_eq!(resolve_pointer_shape(&app, x, y), PointerShape::Pointer);
    }
    assert!(!app.hits.pane_close_rects.is_empty());
    for (r, _) in &app.hits.pane_close_rects {
        let (x, y) = center(*r);
        assert_eq!(resolve_pointer_shape(&app, x, y), PointerShape::Pointer);
    }

    // Selectable sidebar rows -> Pointer; non-selectable separators/spacers -> Default
    let mut saw_selectable = false;
    let mut saw_non_selectable = false;
    for (r, idx) in &app.hits.list_row_rects {
        if r.width == 0 || r.height == 0 {
            continue;
        }
        let (x, y) = center(*r);
        if app.rows[*idx].is_selectable() {
            saw_selectable = true;
            assert_eq!(resolve_pointer_shape(&app, x, y), PointerShape::Pointer);
        } else {
            saw_non_selectable = true;
            assert_eq!(resolve_pointer_shape(&app, x, y), PointerShape::Default);
        }
    }
    assert!(saw_selectable, "demo must have selectable sidebar rows");
    assert!(
        saw_non_selectable,
        "demo must have non-selectable separators"
    );

    // Filter input: text area is Default (never I-beam), clear `×` zone is Pointer only when query non-empty.
    let fr = app.hits.filter_input_rect;
    assert!(fr.width >= 6);
    let clear_x = fr.x + fr.width - 1;
    assert_eq!(
        resolve_pointer_shape(&app, fr.x + 1, fr.y),
        PointerShape::Default
    );
    assert_eq!(
        resolve_pointer_shape(&app, clear_x, fr.y),
        PointerShape::Default
    );
    app.filter_query = "abc".into();
    assert_eq!(
        resolve_pointer_shape(&app, fr.x + 1, fr.y),
        PointerShape::Default
    );
    assert_eq!(
        resolve_pointer_shape(&app, clear_x, fr.y),
        PointerShape::Pointer
    );
    app.filter_query.clear();

    // HUD prompt / latest / sticky anchor / update toast hit regions
    app.hits
        .hud_prompt_rects
        .push((ratatui::layout::Rect::new(60, 5, 10, 1), 0, 0));
    assert_eq!(resolve_pointer_shape(&app, 62, 5), PointerShape::Pointer);
    app.hits
        .hud_latest_rects
        .push((ratatui::layout::Rect::new(72, 5, 8, 1), 0));
    assert_eq!(resolve_pointer_shape(&app, 74, 5), PointerShape::Pointer);
    app.hits
        .sticky_anchor_rects
        .push((ratatui::layout::Rect::new(2, 12, 10, 1), 0, 0));
    assert_eq!(resolve_pointer_shape(&app, 4, 12), PointerShape::Pointer);

    // Update toast respects visibility (`!update_dismissed && update_offer.is_some()`)
    app.hits.update_toast_rect = ratatui::layout::Rect::new(90, 20, 24, 3);
    app.hits.update_toast_close_rect = ratatui::layout::Rect::new(112, 20, 2, 1);
    app.update_offer = None;
    assert_eq!(resolve_pointer_shape(&app, 95, 21), PointerShape::Default);
    assert_eq!(resolve_pointer_shape(&app, 112, 20), PointerShape::Default);
    app.update_offer = Some(crate::infra::updater::UpdateOffer {
        latest: "1.1.0".into(),
        channel: "source".into(),
        ready: true,
    });
    app.update_dismissed = false;
    assert_eq!(resolve_pointer_shape(&app, 95, 21), PointerShape::Pointer);
    assert_eq!(resolve_pointer_shape(&app, 112, 20), PointerShape::Pointer);
    app.update_dismissed = true;
    assert_eq!(resolve_pointer_shape(&app, 95, 21), PointerShape::Default);
    assert_eq!(resolve_pointer_shape(&app, 112, 20), PointerShape::Default);
}

#[test]
fn pointer_shape_isolates_open_modals_from_background_widgets() {
    let mut app = make_demo_app();
    let backend = TestBackend::new(140, 40);
    let mut terminal = Terminal::new(backend).unwrap();

    // Open Actions modal and render.
    app.open_actions_modal();
    terminal
        .draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();

    let center = |r: ratatui::layout::Rect| (r.x + r.width / 2, r.y + r.height / 2);

    // Modal items & modal footer shortcuts -> Pointer.
    assert!(!app.hits.modal_item_rects.is_empty());
    for (r, _) in &app.hits.modal_item_rects {
        let (x, y) = center(*r);
        assert_eq!(resolve_pointer_shape(&app, x, y), PointerShape::Pointer);
    }
    for (r, _) in &app.hits.footer_item_rects {
        let (x, y) = center(*r);
        assert_eq!(resolve_pointer_shape(&app, x, y), PointerShape::Pointer);
    }

    // Background widgets behind the modal (resizer, new_session button, topbar) MUST be Default.
    let (rx, ry) = center(app.hits.resizer_rect);
    if !app
        .hits
        .modal_item_rects
        .iter()
        .any(|(r, _)| hit(*r, rx, ry))
    {
        assert_eq!(
            resolve_pointer_shape(&app, rx, ry),
            PointerShape::Default,
            "resizer must not bleed EwResize through an open modal"
        );
    }
    let (nx, ny) = center(app.hits.new_session_rect);
    assert_eq!(
        resolve_pointer_shape(&app, nx, ny),
        PointerShape::Default,
        "sidebar controls must not bleed Pointer through an open modal"
    );

    // Open NewSession modal and verify its dedicated interactive hit rects -> Pointer.
    app.pop_modal();
    app.open_new_session_modal();
    terminal
        .draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
    assert!(
        !app.hits.ns_rt_rects.is_empty() || !app.hits.ns_proj_rects.is_empty(),
        "NewSession modal should populate interactive rects"
    );
    for (r, _) in &app.hits.ns_rt_rects {
        let (x, y) = center(*r);
        assert_eq!(resolve_pointer_shape(&app, x, y), PointerShape::Pointer);
    }
    if app.hits.ns_open_folder_rect.width > 0 {
        let (x, y) = center(app.hits.ns_open_folder_rect);
        assert_eq!(resolve_pointer_shape(&app, x, y), PointerShape::Pointer);
    }
}

#[test]
fn normal_workspace_reload_preserves_first_seen_order_and_migrates_alias_in_place() {
    let mut app = make_demo_app();
    app.smart_enabled = false;
    app.rebuild_rows(None);
    assert!(app.data.order.len() >= 3);
    let k0 = app.data.order[0].clone();
    let k1 = app.data.order[1].clone();
    let k2 = app.data.order[2].clone();

    // Simulate a background reload where k2 jumps to the newest mtime and orders first on disk.
    let mut reloaded = app.data.clone();
    let top_mtime = reloaded.sessions.get(&k0).unwrap().mtime + 60.0;
    reloaded.sessions.get_mut(&k2).unwrap().mtime = top_mtime;
    reloaded.order.retain(|k| k != &k2);
    reloaded.order.insert(0, k2.clone());

    // Also inject a genuinely brand-new session that SHOULD insert at the top.
    let mut fresh = reloaded.sessions.get(&k0).unwrap().clone();
    fresh.key = "codex:brand-new-live".to_string();
    fresh.id = "brand-new-live".to_string();
    fresh.mtime = top_mtime + 10.0;
    reloaded.sessions.insert(fresh.key.clone(), fresh.clone());
    reloaded.order.insert(0, fresh.key.clone());

    app.update(Action::WorkspaceReloaded(reloaded));
    assert_eq!(
        app.data.order[0], fresh.key,
        "brand-new session must insert at top"
    );
    assert_eq!(
        app.data.order[1], k0,
        "existing session k0 must remain ahead of k1/k2 despite k2 mtime tick"
    );
    assert_eq!(app.data.order[2], k1);
    assert_eq!(app.data.order[3], k2);

    // Provisional -> canonical key migration inherits slot in place.
    app.migrate_stable_order_key(&k1, "codex:canonical-k1");
    assert_eq!(app.stable_session_order[2].0, "codex:canonical-k1");
}

#[test]
fn smart_group_shows_all_members_and_rolls_up_status_dot_when_manually_collapsed() {
    use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};
    let mut app = make_demo_app();
    app.is_demo = false;
    app.smart_available = true;
    app.smart_enabled = true;
    let keys: Vec<String> = app.data.order.iter().take(5).cloned().collect();
    let now = data::now_epoch();
    for (idx, k) in keys.iter().enumerate() {
        let s = app.data.sessions.get_mut(k).unwrap();
        s.mtime = now - (idx as f64) * 10.0;
        s.dot = if idx == 4 {
            data::AttentionDot::Waiting
        } else {
            data::AttentionDot::None
        };
    }
    let mk = |idx: usize| SmartListMember {
        key: keys[idx].clone(),
        ref_id: keys[idx].clone(),
        title: format!("S{idx}"),
        runtime: "codex".into(),
        mtime: now - (idx as f64) * 10.0,
        effective_active_at: now - (idx as f64) * 10.0,
        live: true,
        attention_kind: if idx == 4 { "waiting" } else { "none" }.into(),
        project: "Corral".into(),
    };
    app.update(Action::SmartListSnapshot {
        snapshot: SmartListSnapshot {
            schema_version: 1,
            revision: 1,
            generated_at: now,
            session_ttl_seconds: 129600.0,
            staging_new: vec![],
            pinned_active: vec![],
            groups: vec![SmartListGroup {
                id: "grp_hidden".into(),
                name: "Hidden Dot".into(),
                desc: String::new(),
                last_active_at: now,
                session_count: 5,
                sessions: (0..5).map(mk).collect(),
                ..Default::default()
            }],
            fallback_recent: vec![],
            sections: None,
            failure_state: None,
        },
        refreshing: false,
    });

    for k in &keys {
        assert!(
            app.rows.iter().any(|r| matches!(
                r,
                crate::app::state::SidebarRow::SessionCard { session_key, .. } if session_key == k
            )),
            "expanded smart group must show all members without truncation: missing {k}"
        );
    }

    // Manual collapse rolls up the highest-priority status dot onto the section header.
    app.smart_section_collapsed
        .insert("smart.group.grp_hidden".into(), true);
    app.rebuild_rows(None);
    let collapsed_dot = app.rows.iter().find_map(|r| match r {
        crate::app::state::SidebarRow::SmartSectionHeader {
            section_id,
            collapsed,
            status_dot,
            ..
        } if section_id == "smart.group.grp_hidden" => Some((*collapsed, *status_dot)),
        _ => None,
    });
    assert_eq!(collapsed_dot, Some((true, data::AttentionDot::Waiting)));
}

#[test]
fn smart_groups_all_default_expanded_and_manual_collapse_rolls_up_dot() {
    use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};

    let mut app = make_demo_app();
    app.is_demo = false;
    app.smart_available = true;
    app.smart_enabled = true;
    let now = data::now_epoch();
    let groups: Vec<SmartListGroup> = (0..6)
        .map(|idx| SmartListGroup {
            id: format!("grp_{idx}"),
            name: format!("Group {idx}"),
            desc: String::new(),
            last_active_at: now - (idx as f64) * 60.0,
            session_count: 1,
            sessions: vec![SmartListMember {
                key: format!("codex:g{idx}"),
                ref_id: format!("codex:g{idx}"),
                title: format!("Session {idx}"),
                runtime: "codex".into(),
                mtime: now - (idx as f64) * 60.0,
                effective_active_at: now - (idx as f64) * 60.0,
                live: idx == 5,
                attention_kind: if idx == 5 { "unread" } else { "none" }.into(),
                project: "Corral".into(),
            }],
            ..Default::default()
        })
        .collect();

    app.update(Action::SmartListSnapshot {
        snapshot: SmartListSnapshot {
            schema_version: 1,
            revision: 1,
            generated_at: now,
            session_ttl_seconds: 129600.0,
            staging_new: vec![],
            pinned_active: vec![],
            groups,
            fallback_recent: vec![],
            sections: None,
            failure_state: None,
        },
        refreshing: false,
    });

    let header_of = |app: &AppState, id: &str| {
        app.rows.iter().find_map(|r| match r {
            crate::app::state::SidebarRow::SmartSectionHeader {
                section_id,
                collapsed,
                status_dot,
                ..
            } if section_id == id => Some((*collapsed, *status_dot)),
            _ => None,
        })
    };
    for idx in 0..6 {
        assert_eq!(
            header_of(&app, &format!("smart.group.grp_{idx}")),
            Some((false, data::AttentionDot::None)),
            "all 6 smart groups default expanded with no inline dot when expanded"
        );
    }

    // Manual collapse stays calmly collapsed and rolls up red unread dot on header.
    app.smart_section_collapsed
        .insert("smart.group.grp_5".into(), true);
    app.rebuild_rows(None);
    assert_eq!(
        header_of(&app, "smart.group.grp_5"),
        Some((true, data::AttentionDot::Unread)),
        "manually collapsed group with red unread dot surfaces rolled-up header dot"
    );
}

#[test]
fn smart_fallback_interleaves_by_recency_and_matches_apple_expansion_order() {
    use crate::app::state::SidebarRow;
    use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};

    let now = data::now_epoch();
    let mk = |k: &str, t: f64, live: bool, attention: &str| SmartListMember {
        key: k.to_string(),
        ref_id: k.to_string(),
        title: format!("Session {k}"),
        runtime: "codex".into(),
        mtime: t,
        effective_active_at: t,
        live,
        attention_kind: attention.into(),
        project: "Corral".into(),
    };
    let mk_groups = |times: &[f64]| -> Vec<SmartListGroup> {
        times
            .iter()
            .enumerate()
            .map(|(idx, &t)| SmartListGroup {
                id: format!("grp_{idx}"),
                name: format!("Group {idx}"),
                desc: String::new(),
                last_active_at: t,
                session_count: 1,
                sessions: vec![mk(&format!("codex:g{idx}"), t, false, "none")],
                ..Default::default()
            })
            .collect()
    };
    let headers = |app: &AppState| -> Vec<(String, bool)> {
        app.rows
            .iter()
            .filter_map(|r| match r {
                SidebarRow::SmartSectionHeader {
                    section_id,
                    collapsed,
                    ..
                } => Some((section_id.clone(), *collapsed)),
                _ => None,
            })
            .collect()
    };

    // Case 1: Fresh Recent Other (newer than group 0 in host group_order) inserts at index 0
    // and defaults expanded, even when there are 5+ active smart groups (Mac/iOS parity).
    let mut app = make_demo_app();
    app.is_demo = false;
    app.data.order.clear();
    app.data.sessions.clear();
    app.smart_available = true;
    app.smart_enabled = true;
    let groups_case1 = mk_groups(&[
        now - 600.0,
        now - 500.0,
        now - 700.0,
        now - 400.0,
        now - 10.0,
        now - 900.0,
    ]);
    app.update(Action::SmartListSnapshot {
        snapshot: SmartListSnapshot {
            schema_version: 1,
            revision: 1,
            generated_at: now,
            session_ttl_seconds: 129600.0,
            staging_new: vec![],
            pinned_active: vec![],
            groups: groups_case1,
            fallback_recent: vec![mk("codex:fb_hot", now - 20.0, true, "working")],
            sections: None,
            failure_state: None,
        },
        refreshing: false,
    });
    assert_eq!(
        headers(&app),
        vec![
            ("smart.fallback".into(), false),
            ("smart.group.grp_0".into(), false),
            ("smart.group.grp_1".into(), false),
            ("smart.group.grp_2".into(), false),
            ("smart.group.grp_3".into(), false),
            ("smart.group.grp_4".into(), false),
            ("smart.group.grp_5".into(), false),
        ],
        "Recent Other newer than the first group must interleave at index 0 and all sections default expanded"
    );

    // Case 2: Middle interleaving (newer than grp_2..grp_4, older than grp_0..grp_1) places
    // Recent Other at index 2 (still within the top 4 expanded sections), and locks position
    // across subsequent snapshots until an explicit force refresh rebases order.
    let mut app_mid = make_demo_app();
    app_mid.is_demo = false;
    app_mid.data.order.clear();
    app_mid.data.sessions.clear();
    app_mid.smart_available = true;
    app_mid.smart_enabled = true;
    let groups_case2 = mk_groups(&[
        now - 10.0,
        now - 20.0,
        now - 300.0,
        now - 400.0,
        now - 500.0,
    ]);
    app_mid.update(Action::SmartListSnapshot {
        snapshot: SmartListSnapshot {
            schema_version: 1,
            revision: 1,
            generated_at: now,
            session_ttl_seconds: 129600.0,
            staging_new: vec![],
            pinned_active: vec![],
            groups: groups_case2.clone(),
            fallback_recent: vec![mk("codex:fb_mid", now - 100.0, true, "none")],
            sections: None,
            failure_state: None,
        },
        refreshing: false,
    });
    assert_eq!(
        headers(&app_mid),
        vec![
            ("smart.group.grp_0".into(), false),
            ("smart.group.grp_1".into(), false),
            ("smart.fallback".into(), false),
            ("smart.group.grp_2".into(), false),
            ("smart.group.grp_3".into(), false),
            ("smart.group.grp_4".into(), false),
        ],
        "Recent Other between newer and older groups must interleave at index 2 and all sections default expanded"
    );

    // Subsequent snapshot with newer mtime on fallback must NOT jump while locked.
    app_mid.update(Action::SmartListSnapshot {
        snapshot: SmartListSnapshot {
            schema_version: 1,
            revision: 2,
            generated_at: now + 5.0,
            session_ttl_seconds: 129600.0,
            staging_new: vec![],
            pinned_active: vec![],
            groups: groups_case2.clone(),
            fallback_recent: vec![mk("codex:fb_mid", now + 5.0, true, "working")],
            sections: None,
            failure_state: None,
        },
        refreshing: false,
    });
    assert_eq!(
        headers(&app_mid)[2],
        ("smart.fallback".into(), false),
        "smart.fallback must stay spatially stable once seeded"
    );

    // Explicit force refresh clears order and rebases Recent Other to its new recency slot.
    let mut effects = Vec::new();
    app_mid.trigger_smart_refresh(true, &mut effects);
    app_mid.update(Action::SmartListSnapshot {
        snapshot: SmartListSnapshot {
            schema_version: 1,
            revision: 3,
            generated_at: now + 10.0,
            session_ttl_seconds: 129600.0,
            staging_new: vec![],
            pinned_active: vec![],
            groups: groups_case2,
            fallback_recent: vec![mk("codex:fb_mid", now + 10.0, true, "working")],
            sections: None,
            failure_state: None,
        },
        refreshing: false,
    });
    assert_eq!(
        headers(&app_mid)[0],
        ("smart.fallback".into(), false),
        "force refresh rebase must interleave Recent Other at index 0 when it is freshest"
    );

    // Case 3: Oldest Recent Other appends at the tail (index 5 >= 4) and defaults collapsed.
    let mut app_tail = make_demo_app();
    app_tail.is_demo = false;
    app_tail.data.order.clear();
    app_tail.data.sessions.clear();
    app_tail.smart_available = true;
    app_tail.smart_enabled = true;
    app_tail.update(Action::SmartListSnapshot {
        snapshot: SmartListSnapshot {
            schema_version: 1,
            revision: 1,
            generated_at: now,
            session_ttl_seconds: 129600.0,
            staging_new: vec![],
            pinned_active: vec![],
            groups: mk_groups(&[now - 10.0, now - 20.0, now - 30.0, now - 40.0, now - 50.0]),
            fallback_recent: vec![mk("codex:fb_old", now - 900.0, false, "none")],
            sections: None,
            failure_state: None,
        },
        refreshing: false,
    });
    assert_eq!(
        headers(&app_tail).last().cloned(),
        Some(("smart.fallback".into(), false)),
        "Recent Other older than all 5 groups must append at the tail and default expanded"
    );
}

#[test]
fn sidebar_scroll_to_bottom_converges_without_bounce_and_renders_last_row() {
    use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};

    let now = data::now_epoch();
    let mk = |k: &str, t: f64| SmartListMember {
        key: k.to_string(),
        ref_id: k.to_string(),
        title: format!("Session {k}"),
        runtime: "codex".into(),
        mtime: t,
        effective_active_at: t,
        live: false,
        attention_kind: "none".into(),
        project: "Corral".into(),
    };
    let groups = vec![
        SmartListGroup {
            id: "g0".into(),
            name: "Alpha".into(),
            sessions: (0..2)
                .map(|i| mk(&format!("codex:a{i}"), now - i as f64))
                .collect(),
            ..Default::default()
        },
        SmartListGroup {
            id: "g1".into(),
            name: "Beta".into(),
            sessions: (0..3)
                .map(|i| mk(&format!("codex:b{i}"), now - 10.0 - i as f64))
                .collect(),
            ..Default::default()
        },
        SmartListGroup {
            id: "g2".into(),
            name: "Gamma".into(),
            sessions: (0..4)
                .map(|i| mk(&format!("codex:c{i}"), now - 20.0 - i as f64))
                .collect(),
            ..Default::default()
        },
        SmartListGroup {
            id: "g3".into(),
            name: "Delta".into(),
            sessions: (0..5)
                .map(|i| mk(&format!("codex:d{i}"), now - 30.0 - i as f64))
                .collect(),
            ..Default::default()
        },
        SmartListGroup {
            id: "g4".into(),
            name: "Epsilon".into(),
            sessions: (0..6)
                .map(|i| mk(&format!("codex:e{i}"), now - 40.0 - i as f64))
                .collect(),
            ..Default::default()
        },
    ];

    for term_h in 20u16..=60u16 {
        let mut app = make_demo_app();
        app.is_demo = false;
        app.smart_available = true;
        app.smart_enabled = true;
        app.update(Action::SmartListSnapshot {
            snapshot: SmartListSnapshot {
                schema_version: 1,
                revision: 1,
                generated_at: now,
                session_ttl_seconds: 129600.0,
                groups: groups.clone(),
                ..Default::default()
            },
            refreshing: false,
        });
        let total = app.row_line_offsets.last().copied().unwrap_or(0);
        let last_idx = app.rows.len() - 1;
        let mut term = Terminal::new(TestBackend::new(110, term_h)).unwrap();

        app.list_scroll_lines = total;
        app.scroll_to_selected = false;
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let scroll_frame1 = app.list_scroll_lines;
        let last_rect1 = app
            .hits
            .list_row_rects
            .iter()
            .find(|&&(_, idx)| idx == last_idx)
            .map(|&(r, _)| r);

        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let scroll_frame2 = app.list_scroll_lines;
        let last_rect2 = app
            .hits
            .list_row_rects
            .iter()
            .find(|&&(_, idx)| idx == last_idx)
            .map(|&(r, _)| r);

        assert_eq!(
            scroll_frame1, scroll_frame2,
            "term_h={term_h}: bottom scroll bounced from {scroll_frame1} to {scroll_frame2}"
        );
        let r1 = last_rect1.unwrap_or_else(|| {
            panic!("term_h={term_h}: last row missing on frame 1 (scroll={scroll_frame1})")
        });
        let r2 = last_rect2.unwrap_or_else(|| {
            panic!("term_h={term_h}: last row missing on frame 2 (scroll={scroll_frame2})")
        });
        assert_eq!(
            r1.height, 3,
            "term_h={term_h}: last session card must render all 3 lines"
        );
        assert_eq!(
            r2.height, 3,
            "term_h={term_h}: last session card must remain fully visible on frame 2"
        );
        let list_bottom = app.hits.list_rect.y + app.hits.list_rect.height;
        assert!(
            r2.y + r2.height <= list_bottom,
            "term_h={term_h}: last row overflowed list bottom"
        );
    }
}

#[test]
fn sidebar_reorder_add_remove_animates_and_preserves_selection_and_reading_position() {
    use crate::app::state::{SidebarRow, SidebarRowMotionKind};
    use std::time::{Duration, Instant};

    let mut app = make_demo_app();
    assert!(!app.has_sidebar_animation(), "initial app must be idle");
    for i in 0..8 {
        let k = test_insert_empty_session(&mut app, "codex", &format!("anchor-fixture-{i}"));
        app.data.order.retain(|x| x != &k);
        app.data.order.push(k);
    }
    app.rebuild_rows(None);
    assert!(
        !app.has_sidebar_animation(),
        "pre-first-frame fill is initial load"
    );
    let backend = ratatui::backend::TestBackend::new(120, 40);
    let mut term = ratatui::Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert!(!app.has_sidebar_animation(), "first frame must not animate");

    // Prime a non-top reading anchor on a concrete session card.
    let anchor_idx = app
        .rows
        .iter()
        .enumerate()
        .skip(2)
        .find(|(_, r)| matches!(r, SidebarRow::SessionCard { .. }))
        .map(|(i, _)| i)
        .expect("demo needs a session card below the top");
    let anchor_key = match &app.rows[anchor_idx] {
        SidebarRow::SessionCard { session_key, .. } => session_key.clone(),
        _ => unreachable!(),
    };
    app.list_scroll_lines = app.row_line_offsets[anchor_idx] + 1;
    app.scroll_to_selected = false;
    app.selected_row = anchor_idx;
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert_eq!(app.list_scroll_lines, app.row_line_offsets[anchor_idx] + 1);

    // Insert a new session above the viewport: rows must transition, selection must stay
    // on the same key, and the reading anchor must remain at the same offset.
    let new_key = test_insert_empty_session(&mut app, "codex", "anim-new");
    app.data.order.retain(|k| k != &new_key);
    app.data.order.insert(0, new_key.clone());
    app.rebuild_rows(None);

    assert!(
        app.has_sidebar_animation(),
        "insertion must start a transition"
    );
    assert_eq!(
        app.selected_session_key().as_deref(),
        Some(anchor_key.as_str())
    );
    let new_anchor_idx = app
        .rows
        .iter()
        .position(|r| matches!(r, SidebarRow::SessionCard { session_key, .. } if session_key == &anchor_key))
        .unwrap();
    assert_eq!(
        app.list_scroll_lines,
        app.row_line_offsets[new_anchor_idx] + 1,
        "reading anchor must keep its viewport offset after an insertion above"
    );
    let anim = app.sidebar_animation.as_ref().unwrap();
    assert_eq!(anim.duration, Duration::from_millis(180));
    let new_motion = anim
        .rows
        .get(&format!("session:{new_key}"))
        .expect("new row motion");
    assert_eq!(new_motion.kind, SidebarRowMotionKind::Entering);
    let anchor_motion = anim
        .rows
        .get(&format!("session:{anchor_key}"))
        .expect("anchor motion");
    assert_eq!(
        anchor_motion.kind,
        SidebarRowMotionKind::Stable,
        "reading anchor should stay visually anchored"
    );
    assert!((anchor_motion.from_visual - anchor_motion.to_visual).abs() < 0.01);

    // Mid-transition frame renders at interpolated positions, then the tick clears it.
    let started = app.sidebar_animation.as_ref().unwrap().started_at;
    app.sidebar_animation.as_mut().unwrap().started_at = started - Duration::from_millis(90);
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert!(app.has_sidebar_animation());
    assert!(!app.hits.list_row_rects.is_empty());
    let clear_at = started + Duration::from_millis(200);
    assert!(app.advance_sidebar_animation_at(clear_at));
    assert!(
        !app.has_sidebar_animation(),
        "tick must clear completed transition"
    );
    assert!(
        !app.advance_sidebar_animation_at(clear_at),
        "idle tick has no work"
    );
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    // Reorder two visible sessions below the anchor: moved rows must transition
    // while the reading anchor stays put.
    let mut below = app
        .rows
        .iter()
        .skip(new_anchor_idx + 1)
        .filter_map(|r| match r {
            SidebarRow::SessionCard { session_key, .. } => Some(session_key.clone()),
            _ => None,
        });
    let swap_a = below.next().expect("first visible session below anchor");
    let swap_b = below.next().expect("second visible session below anchor");
    let pos_a = app.data.order.iter().position(|k| k == &swap_a).unwrap();
    let pos_b = app.data.order.iter().position(|k| k == &swap_b).unwrap();
    app.data.order.swap(pos_a, pos_b);
    app.rebuild_rows(None);
    assert!(
        app.has_sidebar_animation(),
        "reorder must start a transition"
    );
    let anim = app.sidebar_animation.as_ref().unwrap();
    assert!(
        anim.rows
            .values()
            .any(|m| m.kind == SidebarRowMotionKind::Moved),
        "reorder must produce moved rows"
    );
    let anchor_after_swap = app
        .rows
        .iter()
        .position(|r| matches!(r, SidebarRow::SessionCard { session_key, .. } if session_key == &anchor_key))
        .unwrap();
    assert_eq!(
        app.list_scroll_lines,
        app.row_line_offsets[anchor_after_swap] + 1
    );

    // Mid-swap overlapping rows: a click in the overlap must select the topmost
    // (later-drawn) row, matching what is actually painted there.
    app.sidebar_animation.as_mut().unwrap().started_at = Instant::now() - Duration::from_millis(63);
    app.selected_row = 0;
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    type RowHit = (ratatui::layout::Rect, usize);
    let mut overlap: Option<(RowHit, RowHit, u16)> = None;
    'find_overlap: for (i, &(ra, ia)) in app.hits.list_row_rects.iter().enumerate() {
        if !matches!(app.rows.get(ia), Some(SidebarRow::SessionCard { .. })) {
            continue;
        }
        for &(rb, ib) in app.hits.list_row_rects.iter().skip(i + 1) {
            if ia == ib || !matches!(app.rows.get(ib), Some(SidebarRow::SessionCard { .. })) {
                continue;
            }
            let top = ra.y.max(rb.y);
            let bottom =
                ra.y.saturating_add(ra.height)
                    .min(rb.y.saturating_add(rb.height));
            if top < bottom {
                overlap = Some(((ra, ia), (rb, ib), top));
                break 'find_overlap;
            }
        }
    }
    let ((ra, ia), (_rb, ib), click_y) =
        overlap.expect("swapping rows must overlap mid-transition");
    let title_of = |idx: usize| -> String {
        match &app.rows[idx] {
            SidebarRow::SessionCard { session_key, .. } => app
                .lookup_session(session_key)
                .map(|s| s.title.clone())
                .unwrap_or_default(),
            _ => String::new(),
        }
    };
    let buf = term.backend().buffer();
    let painted_line: String = (ra.x..ra.x.saturating_add(ra.width))
        .map(|x| buf[(x, click_y)].symbol())
        .collect();
    let title_a = title_of(ia);
    let title_b = title_of(ib);
    let probe = |title: &str| title.chars().take(6).collect::<String>();
    let probe_a = probe(&title_a);
    let probe_b = probe(&title_b);
    let topmost_idx = if painted_line.contains(&probe_a) && !painted_line.contains(&probe_b) {
        ia
    } else if painted_line.contains(&probe_b) && !painted_line.contains(&probe_a) {
        ib
    } else {
        panic!(
            "could not identify topmost overlapping row: line={painted_line:?} a={title_a:?} b={title_b:?}"
        )
    };
    assert_ne!(topmost_idx, 0);
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: ra.x + 3,
        row: click_y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(
        app.selected_row, topmost_idx,
        "overlapping click must select the topmost drawn row"
    );
    app.sidebar_animation = None;

    // Removal: delete the inserted session and verify exit motion + anchor preservation.
    app.list_scroll_lines = app.row_line_offsets[anchor_after_swap] + 1;
    app.scroll_to_selected = false;
    app.selected_row = anchor_after_swap;
    app.delete_session_optimistic(&new_key);
    assert!(
        app.has_sidebar_animation(),
        "removal must start a transition"
    );
    let anim = app.sidebar_animation.as_ref().unwrap();
    assert!(
        anim.exits
            .iter()
            .any(|e| e.key == format!("session:{new_key}")),
        "removed row must be kept as an exit transition"
    );
    let restored_idx = app
        .rows
        .iter()
        .position(|r| matches!(r, SidebarRow::SessionCard { session_key, .. } if session_key == &anchor_key))
        .unwrap();
    assert_eq!(
        app.list_scroll_lines,
        app.row_line_offsets[restored_idx] + 1
    );
    assert_eq!(
        app.selected_session_key().as_deref(),
        Some(anchor_key.as_str())
    );
}

#[test]
fn sidebar_content_updates_and_scrolling_do_not_start_or_restart_animation() {
    use std::time::{Duration, Instant};

    let mut app = make_demo_app();
    let backend = ratatui::backend::TestBackend::new(120, 40);
    let mut term = ratatui::Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    // Content-only update (same keys/order, changed title) must not animate.
    let key = app.data.order[0].clone();
    app.data.sessions.get_mut(&key).unwrap().title = "Updated title only".into();
    app.rebuild_rows(None);
    assert!(
        !app.has_sidebar_animation(),
        "content update must not animate"
    );

    // Scrolling alone must not animate or disturb a running transition.
    let new_key = test_insert_empty_session(&mut app, "codex", "anim-scroll");
    app.data.order.insert(0, new_key);
    app.rebuild_rows(None);
    assert!(app.has_sidebar_animation());
    let started = app.sidebar_animation.as_ref().unwrap().started_at;
    app.list_scroll_lines = app.list_scroll_lines.saturating_add(6);
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert_eq!(
        app.sidebar_animation.as_ref().unwrap().started_at,
        started,
        "scrolling must not restart the transition"
    );
    app.advance_sidebar_animation_at(started + Duration::from_millis(200));
    assert!(!app.has_sidebar_animation());

    // Scrolling with no transition must leave the app idle.
    app.list_scroll_lines = app.list_scroll_lines.saturating_add(3);
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert!(!app.has_sidebar_animation());
    assert!(!app.advance_sidebar_animation_at(Instant::now()));
}

#[test]
fn sidebar_initial_load_before_first_frame_does_not_animate() {
    let mut app = make_demo_app();
    assert!(!app.sidebar_animations_primed);
    let new_key = test_insert_empty_session(&mut app, "codex", "initial-new");
    app.data.order.insert(0, new_key);
    app.rebuild_rows(None);
    assert!(
        !app.has_sidebar_animation(),
        "changes before the first rendered sidebar frame are initial load"
    );
}

#[test]
fn smart_sidebar_animates_structural_changes_but_not_first_snapshot_or_content_update() {
    use crate::app::state::SidebarRowMotionKind;
    use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};

    let mut app = make_demo_app();
    app.is_demo = false;
    app.smart_available = true;
    app.smart_enabled = true;
    while app.data.order.len() < 6 {
        let idx = app.data.order.len();
        let mut s = app.data.sessions.get(&app.data.order[0]).unwrap().clone();
        s.key = format!("codex:smart-anim-{idx}");
        s.title = format!("Smart Anim {idx}");
        s.dot = data::AttentionDot::None;
        app.data.order.push(s.key.clone());
        app.data.sessions.insert(s.key.clone(), s);
    }
    let keys: Vec<String> = app.data.order.iter().take(6).cloned().collect();
    let now = data::now_epoch();
    let mk = |key: &str, mtime: f64| SmartListMember {
        key: key.to_string(),
        ref_id: key.to_string(),
        title: format!("Title {key}"),
        runtime: "codex".into(),
        mtime,
        effective_active_at: mtime,
        live: false,
        attention_kind: "none".into(),
        project: "Corral".into(),
    };
    let snapshot = |rev: i64, groups: Vec<SmartListGroup>| SmartListSnapshot {
        schema_version: 1,
        revision: rev,
        generated_at: now,
        session_ttl_seconds: 129600.0,
        staging_new: vec![],
        pinned_active: vec![],
        groups,
        fallback_recent: vec![],
        sections: None,
        failure_state: None,
    };
    let group_a = |name: &str, members: &[String], last: f64| SmartListGroup {
        id: "grp_a".into(),
        name: name.into(),
        desc: String::new(),
        last_active_at: last,
        session_count: members.len(),
        sessions: members.iter().map(|k| mk(k, last)).collect(),
        ..Default::default()
    };
    let group_b = |members: &[String], last: f64| SmartListGroup {
        id: "grp_b".into(),
        name: "Group B".into(),
        desc: String::new(),
        last_active_at: last,
        session_count: members.len(),
        sessions: members.iter().map(|k| mk(k, last)).collect(),
        ..Default::default()
    };

    app.rebuild_rows_without_animation(None);
    let backend = ratatui::backend::TestBackend::new(120, 40);
    let mut term = ratatui::Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    // First smart snapshot is initial load: no animation.
    app.update(Action::SmartListSnapshot {
        snapshot: snapshot(
            1,
            vec![
                group_a("Group A", &keys[0..2], now),
                group_b(&keys[2..4], now - 10.0),
            ],
        ),
        refreshing: false,
    });
    assert!(
        !app.has_sidebar_animation(),
        "first smart snapshot must not animate"
    );
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    // Content-only snapshot update (same rows, renamed group) must not animate.
    app.update(Action::SmartListSnapshot {
        snapshot: snapshot(
            2,
            vec![
                group_a("Group A renamed", &keys[0..2], now),
                group_b(&keys[2..4], now - 10.0),
            ],
        ),
        refreshing: false,
    });
    assert!(
        !app.has_sidebar_animation(),
        "smart content update must not animate"
    );

    // A newly visible group above existing rows is a structural change: animate it.
    let selected_before = app.selected_session_key();
    app.update(Action::SmartListSnapshot {
        snapshot: snapshot(
            3,
            vec![
                SmartListGroup {
                    id: "grp_new".into(),
                    name: "New Group".into(),
                    desc: String::new(),
                    last_active_at: now + 5.0,
                    session_count: 2,
                    sessions: vec![mk(&keys[4], now + 5.0), mk(&keys[5], now + 4.0)],
                    ..Default::default()
                },
                group_a("Group A renamed", &keys[0..2], now),
                group_b(&keys[2..4], now - 10.0),
            ],
        ),
        refreshing: false,
    });
    assert!(
        app.has_sidebar_animation(),
        "smart structural change must animate"
    );
    let anim = app.sidebar_animation.as_ref().unwrap();
    assert!(
        anim.rows
            .values()
            .any(|m| m.kind == SidebarRowMotionKind::Moved
                || m.kind == SidebarRowMotionKind::Entering)
    );
    assert_eq!(app.selected_session_key(), selected_before);
}
