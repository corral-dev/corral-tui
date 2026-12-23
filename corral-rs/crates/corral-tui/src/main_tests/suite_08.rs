use super::*;

#[test]
fn chat_scrollbar_105x21_fixture_avoids_hud_and_latest_hits() {
    let mut app = make_demo_app();
    app.open_single_pane("claude:demo-login", false);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.base_focus = crate::app::state::BaseFocus::Pane(0);
    let mut term = Terminal::new(TestBackend::new(105, 21)).unwrap();
    test_draw(&mut term, &mut app);
    let pane = app.hits.pane_rects[0];
    assert_eq!(app.hits.chat_scrollbar_hits.len(), 1);
    let hit = app.hits.chat_scrollbar_hits[0];
    assert_eq!(hit.lane.x, 104);
    assert_eq!(hit.lane.x, pane.x + pane.width - 1);
    assert_eq!(hit.lane.y, pane.y);
    assert_eq!(hit.lane.height, pane.height);
    assert!(hit.max_scroll > 0);
    let buf = term.backend().buffer();
    let top_sym = buf[(hit.lane.x, hit.lane.y)].symbol();
    assert!(
        top_sym == "│" || top_sym == "┃",
        "scrollbar lane top must stay visible beside prompt chip: {top_sym:?}"
    );
    let hud_rect = app.hits.hud_rects[0].0;
    assert!(!test_rects_overlap(hud_rect, hit.lane));
    assert!(hud_rect.right() <= hit.lane.x);
    let hud_text = test_rect_text(buf, hud_rect);
    assert!(
        hud_text.contains("4 prompts"),
        "expected compact prompt chip in fixture: {hud_text:?}"
    );
    for (r, _, _) in &app.hits.hud_prompt_rects {
        assert!(!test_rects_overlap(*r, hit.lane));
    }
    for (r, _) in &app.hits.hud_latest_rects {
        assert!(!test_rects_overlap(*r, hit.lane));
    }

    // Scroll up to surface the jump-latest pill and re-check lane reservation.
    app.panes[0].detail_stick_bottom = false;
    app.panes[0].detail_offset = 0;
    test_draw(&mut term, &mut app);
    let hit = app.hits.chat_scrollbar_hits[0];
    let buf = term.backend().buffer();
    assert!(
        !app.hits.chat_latest_rects.is_empty(),
        "scrolled fixture must show the jump-latest button"
    );
    for (r, _) in &app.hits.chat_latest_rects {
        assert!(!test_rects_overlap(*r, hit.lane));
        assert!(r.right() <= hit.lane.x);
        let sym = buf[(hit.lane.x, r.y)].symbol();
        assert!(
            sym == "│" || sym == "┃",
            "latest row must keep the scrollbar lane visible: {sym:?}"
        );
    }
    for (r, _) in &app.hits.hud_rects {
        assert!(!test_rects_overlap(*r, hit.lane));
    }
    let plain = app.panes[0].rendered_plain_lines.join("\n");
    assert!(
        !plain.contains('┃'),
        "scrollbar thumb leaked into copied lines"
    );
    assert_eq!(app.panes[0].preview_cache_width, pane.width as usize);

    app.panes[0].view_mode = data::PaneViewMode::Terminal;
    test_draw(&mut term, &mut app);
    assert!(app.hits.chat_scrollbar_hits.is_empty());
}

#[test]
fn chat_scrollbar_wide_hugs_text_edge_and_hover_expands_pair_without_reflow() {
    let mut app = test_long_chat_app();
    let mut term = Terminal::new(TestBackend::new(220, 30)).unwrap();
    test_draw(&mut term, &mut app);
    let pane = app.hits.pane_rects[0];
    assert!(pane.width >= 180, "expected wide pane, got {}", pane.width);
    let (pad, col_w) = test_chat_column(pane.width as usize);
    let col_x = pane.x + pad as u16;
    let lane_x = col_x + col_w as u16;
    assert_eq!(lane_x, test_chat_lane_x(pane));
    assert!(
        lane_x < pane.right() - 1,
        "wide lane must not hug pane edge"
    );

    let hit = app.hits.chat_scrollbar_hits[0];
    assert_eq!(hit.lane.x, lane_x);
    assert_eq!(hit.lane.width, 1);
    assert_eq!(hit.lane.height, pane.height);
    assert_eq!(hit.hot_lane.x, lane_x);
    assert_eq!(hit.hot_lane.width, 2);
    assert!(hit.hot_lane.right() <= pane.right());
    let outer_x = lane_x + 1;
    let buf = term.backend().buffer();
    for y in hit.lane.y..hit.lane.y + hit.lane.height {
        let sym = buf[(hit.lane.x, y)].symbol();
        let in_thumb = y >= hit.thumb_top && y < hit.thumb_top + hit.thumb_len;
        assert_eq!(sym == "┃", in_thumb, "idle thumb mismatch at row {y}");
        assert!(sym == "│" || sym == "┃");
        assert_eq!(
            buf[(outer_x, y)].symbol(),
            " ",
            "idle outer hot column must stay blank at row {y}"
        );
    }
    assert_eq!(app.panes[0].preview_cache_width, pane.width as usize);
    let baseline_plain = app.panes[0].rendered_plain_lines.clone();
    let baseline_columns = test_columns_text(buf, pane.x, lane_x, hit.lane.y, hit.lane.height);
    assert!(!app.hits.hud_rects.is_empty());
    for (r, _) in &app.hits.hud_rects {
        assert_eq!(
            r.right(),
            pane.right() - 1,
            "wide chat HUD must anchor to right pane edge"
        );
        assert!(
            r.x >= hit.hot_lane.right(),
            "wide collapsed HUD stays clear to the right of hot_lane"
        );
        assert!(!test_rects_overlap(*r, hit.hot_lane));
    }

    // Entering via the second outward hot column widens the thumb into `▐▌`.
    let thumb_y = hit.thumb_top + hit.thumb_len / 2;
    app.dirty = false;
    app.update(test_mouse_action(MouseEventKind::Moved, outer_x, thumb_y));
    assert!(app.dirty, "hover enter must request one redraw");
    assert_eq!(app.hovering_chat_scrollbar, Some(0));
    test_draw(&mut term, &mut app);
    let hit_hover = app.hits.chat_scrollbar_hits[0];
    let buf = term.backend().buffer();
    for y in hit_hover.lane.y..hit_hover.lane.y + hit_hover.lane.height {
        let in_thumb = y >= hit_hover.thumb_top && y < hit_hover.thumb_top + hit_hover.thumb_len;
        let left = buf[(lane_x, y)].symbol();
        let right = buf[(outer_x, y)].symbol();
        if in_thumb {
            assert_eq!(left, "▐", "hover thumb inner half at row {y}");
            assert_eq!(right, "▌", "hover thumb outer half at row {y}");
        } else {
            assert_eq!(left, "│", "hover track inner column at row {y}");
            assert_eq!(
                right, " ",
                "hover track outer cell must stay blank at row {y}"
            );
        }
    }
    assert_eq!(app.panes[0].preview_cache_width, pane.width as usize);
    assert_eq!(app.panes[0].rendered_plain_lines, baseline_plain);
    assert_eq!(
        test_columns_text(buf, pane.x, lane_x, hit_hover.lane.y, hit_hover.lane.height),
        baseline_columns,
        "hover expansion must not shift transcript content"
    );

    // Moving within the same hot lane does not trigger another event-loop redraw.
    app.dirty = false;
    app.update(test_mouse_action(MouseEventKind::Moved, lane_x, thumb_y));
    assert!(!app.dirty, "same-lane move must not request redraw");
    assert_eq!(app.hovering_chat_scrollbar, Some(0));
    assert_eq!(
        resolve_pointer_shape(&app, outer_x, thumb_y),
        PointerShape::Pointer
    );
    assert_eq!(
        resolve_pointer_shape(&app, lane_x, thumb_y),
        PointerShape::Pointer
    );
    assert_eq!(
        resolve_pointer_shape(&app, lane_x.saturating_sub(1), thumb_y),
        PointerShape::Default
    );

    // Latest/HUD stay clear of both the lane and its widened outer hot column.
    app.panes[0].detail_stick_bottom = false;
    app.panes[0].detail_offset = 0;
    test_draw(&mut term, &mut app);
    let hit_top = app.hits.chat_scrollbar_hits[0];
    assert_eq!(hit_top.hot_lane.width, 2);
    assert!(!app.hits.chat_latest_rects.is_empty());
    for (r, _) in &app.hits.chat_latest_rects {
        assert!(r.right() <= hit_top.lane.x);
        assert!(!test_rects_overlap(*r, hit_top.hot_lane));
    }
    for (r, _) in &app.hits.hud_rects {
        assert_eq!(
            r.right(),
            pane.right() - 1,
            "wide chat HUD must stay anchored to right pane edge"
        );
        assert!(
            r.x >= hit_top.hot_lane.right(),
            "wide collapsed HUD stays clear to the right of hot_lane"
        );
        assert!(!test_rects_overlap(*r, hit_top.hot_lane));
    }
    for (r, _, _) in &app.hits.hud_prompt_rects {
        assert!(!test_rects_overlap(*r, hit_top.hot_lane));
    }
    for (r, _) in &app.hits.hud_latest_rects {
        assert!(!test_rects_overlap(*r, hit_top.hot_lane));
    }

    // Leaving collapses immediately; moving back and resizing clears stale hover.
    app.dirty = false;
    app.update(test_mouse_action(
        MouseEventKind::Moved,
        lane_x.saturating_sub(2),
        thumb_y,
    ));
    assert!(app.dirty, "hover leave must request redraw");
    assert_eq!(app.hovering_chat_scrollbar, None);
    test_draw(&mut term, &mut app);
    let hit_left = app.hits.chat_scrollbar_hits[0];
    let buf = term.backend().buffer();
    for y in hit_left.lane.y..hit_left.lane.y + hit_left.lane.height {
        let sym = buf[(lane_x, y)].symbol();
        assert!(
            sym == "│" || sym == "┃",
            "collapsed glyph at row {y}: {sym:?}"
        );
        assert_eq!(buf[(outer_x, y)].symbol(), " ");
    }
    app.update(test_mouse_action(MouseEventKind::Moved, outer_x, thumb_y));
    assert_eq!(app.hovering_chat_scrollbar, Some(0));
    app.update(Action::Resize);
    assert_eq!(app.hovering_chat_scrollbar, None);
    assert!(app.dragging_chat_scrollbar.is_none());
    test_draw(&mut term, &mut app);
    let hit_resized = app.hits.chat_scrollbar_hits[0];
    let buf = term.backend().buffer();
    for y in hit_resized.lane.y..hit_resized.lane.y + hit_resized.lane.height {
        assert_eq!(
            buf[(outer_x, y)].symbol(),
            " ",
            "resize must clear stale hover expansion at row {y}"
        );
    }
}

#[test]
fn chat_hud_anchors_to_right_pane_edge_and_wins_clicks_over_scrollbar() {
    let out_dir = std::env::var("CORRAL_HUD_PREVIEW_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from);
    if let Some(ref d) = out_dir {
        std::fs::create_dir_all(d).unwrap();
    }

    // 1. Short chat (no scrollbar) on wide 200x30 terminal still anchors HUD at pane.right() - 1.
    let mut short_app = make_demo_app();
    short_app.open_single_pane("claude:demo-login", false);
    short_app.panes[0].view_mode = data::PaneViewMode::Chat;
    short_app.conversations.insert(
        "claude:demo-login".into(),
        vec![
            data::ConversationMessage::text_only("user", "Short prompt", None),
            data::ConversationMessage::text_only("assistant", "Short reply", None),
        ],
    );
    let mut short_term = Terminal::new(TestBackend::new(200, 30)).unwrap();
    test_draw(&mut short_term, &mut short_app);
    assert!(short_app.hits.chat_scrollbar_hits.is_empty());
    let short_pane = short_app.hits.pane_rects[0];
    let short_hud = short_app.hits.hud_rects[0].0;
    assert_eq!(short_hud.right(), short_pane.right() - 1);

    // 2. Long chat on wide 200x30 terminal (collapsed & expanded) + optional Light/Dark PNG dump.
    for (theme_name, pal) in [("dark", Palette::dark()), ("light", Palette::light())] {
        for (state_name, expanded) in [("collapsed", false), ("expanded", true)] {
            let mut app = test_long_chat_app();
            app.palette = pal;
            app.panes[0].hud_expanded = expanded;
            let mut term = Terminal::new(TestBackend::new(200, 30)).unwrap();
            test_draw(&mut term, &mut app);
            let pane = app.hits.pane_rects[0];
            let hud_rect = app.hits.hud_rects[0].0;
            let hit = app.hits.chat_scrollbar_hits[0];
            assert_eq!(hud_rect.right(), pane.right() - 1);
            if !expanded {
                assert!(hud_rect.x >= hit.hot_lane.right());
            }
            if let Some(ref d) = out_dir {
                let svg = render_buffer_to_svg(term.backend().buffer(), 200, 30, &app.palette);
                std::fs::write(d.join(format!("hud_{theme_name}_{state_name}.svg")), svg).unwrap();
            }
        }
    }

    // 3. Medium-wide 160x30 terminal: expanded 52-col HUD crosses the centered scrollbar hot_lane.
    //    Hover and left-click on the overlap must belong to the HUD, never the scrollbar.
    let mut app = test_long_chat_app();
    app.panes[0].hud_expanded = true;
    app.panes[0].detail_stick_bottom = true;
    let mut term = Terminal::new(TestBackend::new(160, 30)).unwrap();
    test_draw(&mut term, &mut app);
    let pane = app.hits.pane_rects[0];
    let hud_rect = app.hits.hud_rects[0].0;
    let hit = app.hits.chat_scrollbar_hits[0];
    assert_eq!(hud_rect.right(), pane.right() - 1);
    assert!(
        test_rects_overlap(hud_rect, hit.hot_lane),
        "expected 160x30 expanded HUD {hud_rect:?} to overlap scrollbar {hit:?}"
    );
    let overlap_x = hit.lane.x;
    let prompt_hit = app
        .hits
        .hud_prompt_rects
        .iter()
        .copied()
        .find(|(r, _, _)| overlap_x >= r.x && overlap_x < r.right())
        .expect("a prompt row should overlap the scrollbar lane");
    let overlap_y = prompt_hit.0.y;

    app.update(test_mouse_action(
        MouseEventKind::Moved,
        overlap_x,
        overlap_y,
    ));
    assert_eq!(
        app.hovering_chat_scrollbar, None,
        "hovering expanded HUD over scrollbar must not expand scrollbar"
    );

    app.update(test_mouse_action(
        MouseEventKind::Down(MouseButton::Left),
        overlap_x,
        overlap_y,
    ));
    assert!(
        app.dragging_chat_scrollbar.is_none(),
        "clicking expanded HUD prompt over scrollbar must not start scrollbar drag"
    );
    assert!(
        !app.panes[0].detail_stick_bottom,
        "clicking expanded HUD prompt over scrollbar must jump to prompt"
    );
    if let Some(expected_anchor) = app.panes[0]
        .preview_prompt_anchors
        .get(prompt_hit.2)
        .copied()
    {
        assert_eq!(app.panes[0].detail_offset, expected_anchor);
    }
}

#[test]
fn chat_scrollbar_compact_margin_expands_single_column_thumb_to_full_block() {
    let mut app = test_long_chat_app();
    let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    test_draw(&mut term, &mut app);
    let pane = app.hits.pane_rects[0];
    assert!(
        pane.width < 100,
        "expected compact pane, got {}",
        pane.width
    );
    let hit = app.hits.chat_scrollbar_hits[0];
    assert_eq!(hit.lane.x, test_chat_lane_x(pane));
    assert_eq!(hit.lane.x, pane.right() - 1);
    assert_eq!(hit.hot_lane.width, 1);
    assert_eq!(hit.hot_lane, hit.lane);
    let baseline_plain = app.panes[0].rendered_plain_lines.clone();
    let thumb_y = hit.thumb_top + hit.thumb_len / 2;

    app.dirty = false;
    app.update(test_mouse_action(
        MouseEventKind::Moved,
        hit.lane.x,
        thumb_y,
    ));
    assert!(app.dirty);
    assert_eq!(app.hovering_chat_scrollbar, Some(0));
    test_draw(&mut term, &mut app);
    let hit_hover = app.hits.chat_scrollbar_hits[0];
    let buf = term.backend().buffer();
    for y in hit_hover.lane.y..hit_hover.lane.y + hit_hover.lane.height {
        let sym = buf[(hit_hover.lane.x, y)].symbol();
        let in_thumb = y >= hit_hover.thumb_top && y < hit_hover.thumb_top + hit_hover.thumb_len;
        if in_thumb {
            assert_eq!(sym, "█", "compact hover thumb must expand to full block");
        } else {
            assert_eq!(sym, "│", "compact hover track stays subtle");
        }
    }
    assert_eq!(app.panes[0].preview_cache_width, pane.width as usize);
    assert_eq!(app.panes[0].rendered_plain_lines, baseline_plain);

    app.dirty = false;
    app.update(test_mouse_action(
        MouseEventKind::Moved,
        pane.x + 2,
        thumb_y,
    ));
    assert!(app.dirty);
    assert_eq!(app.hovering_chat_scrollbar, None);
    test_draw(&mut term, &mut app);
    let hit_idle = app.hits.chat_scrollbar_hits[0];
    let buf = term.backend().buffer();
    for y in hit_idle.lane.y..hit_idle.lane.y + hit_idle.lane.height {
        let sym = buf[(hit_idle.lane.x, y)].symbol();
        let in_thumb = y >= hit_idle.thumb_top && y < hit_idle.thumb_top + hit_idle.thumb_len;
        assert_eq!(
            sym == "┃",
            in_thumb,
            "compact idle thumb mismatch at row {y}"
        );
    }
}

#[test]
fn chat_scrollbar_drag_via_outer_hot_cell_stays_expanded_outside_until_release() {
    let mut app = test_long_chat_app();
    app.panes[0].detail_stick_bottom = false;
    app.panes[0].detail_offset = 0;
    let mut term = Terminal::new(TestBackend::new(220, 30)).unwrap();
    test_draw(&mut term, &mut app);
    let pane = app.hits.pane_rects[0];
    let hit = app.hits.chat_scrollbar_hits[0];
    assert_eq!(hit.hot_lane.width, 2);
    let lane_x = hit.lane.x;
    let outer_x = lane_x + 1;
    let grab_offset = (hit.thumb_len / 2).min(hit.thumb_len.saturating_sub(1));
    let grab_y = hit.thumb_top + grab_offset;

    let down_effects = app.update(test_mouse_action(
        MouseEventKind::Down(MouseButton::Left),
        outer_x,
        grab_y,
    ));
    assert!(down_effects
        .iter()
        .all(|e| !matches!(e, Effect::CopyClipboard(_))));
    assert_eq!(app.hovering_chat_scrollbar, Some(0));
    let drag = app
        .dragging_chat_scrollbar
        .expect("outer hot column thumb press must start drag");
    assert_eq!(drag.pane_idx, 0);
    assert_eq!(drag.grab_offset, grab_offset);
    assert!(app.selection.is_none());
    assert!(app.mouse_down_in_pane.is_none());
    test_draw(&mut term, &mut app);
    let hit_drag = app.hits.chat_scrollbar_hits[0];
    let buf = term.backend().buffer();
    for y in hit_drag.lane.y..hit_drag.lane.y + hit_drag.lane.height {
        let in_thumb = y >= hit_drag.thumb_top && y < hit_drag.thumb_top + hit_drag.thumb_len;
        if in_thumb {
            assert_eq!(buf[(lane_x, y)].symbol(), "▐");
            assert_eq!(buf[(outer_x, y)].symbol(), "▌");
        } else {
            assert_eq!(buf[(lane_x, y)].symbol(), "│");
            assert_eq!(buf[(outer_x, y)].symbol(), " ");
        }
    }

    // Drag outside the lane: stays expanded until release, clamps to bottom.
    let outside_x = pane.x + 2;
    let bottom_y = hit.lane.y + hit.lane.height + 6;
    app.dirty = false;
    app.update(test_mouse_action(
        MouseEventKind::Drag(MouseButton::Left),
        outside_x,
        bottom_y,
    ));
    assert_eq!(app.panes[0].detail_offset, hit.max_scroll);
    assert!(app.panes[0].detail_stick_bottom);
    test_draw(&mut term, &mut app);
    let hit_bottom = app.hits.chat_scrollbar_hits[0];
    let buf = term.backend().buffer();
    for y in hit_bottom.thumb_top..hit_bottom.thumb_top + hit_bottom.thumb_len {
        assert_eq!(buf[(lane_x, y)].symbol(), "▐");
        assert_eq!(buf[(outer_x, y)].symbol(), "▌");
    }

    // Release outside: drag ends, hover collapses, outer column clears.
    let up_effects = app.update(test_mouse_action(
        MouseEventKind::Up(MouseButton::Left),
        outside_x,
        bottom_y,
    ));
    assert!(up_effects
        .iter()
        .all(|e| !matches!(e, Effect::CopyClipboard(_))));
    assert!(app.dragging_chat_scrollbar.is_none());
    assert_eq!(app.hovering_chat_scrollbar, None);
    assert!(app.selection.is_none());
    test_draw(&mut term, &mut app);
    let hit_released = app.hits.chat_scrollbar_hits[0];
    let buf = term.backend().buffer();
    for y in hit_released.lane.y..hit_released.lane.y + hit_released.lane.height {
        let sym = buf[(lane_x, y)].symbol();
        assert!(
            sym == "│" || sym == "┃",
            "release outside must collapse: {sym:?}"
        );
        assert_eq!(buf[(outer_x, y)].symbol(), " ");
    }

    // Track click on the outer hot column pages by one viewport without selecting.
    app.panes[0].detail_stick_bottom = false;
    app.panes[0].detail_offset = 0;
    test_draw(&mut term, &mut app);
    let hit_top = app.hits.chat_scrollbar_hits[0];
    assert!(hit_top.thumb_len < hit_top.lane.height);
    let below_y = hit_top.thumb_top + hit_top.thumb_len;
    let page_effects = app.update(test_mouse_action(
        MouseEventKind::Down(MouseButton::Left),
        outer_x,
        below_y,
    ));
    assert!(app.dragging_chat_scrollbar.is_none());
    assert!(app.selection.is_none());
    assert!(page_effects
        .iter()
        .all(|e| !matches!(e, Effect::CopyClipboard(_))));
    let expected_down = hit_top.view_h.min(hit_top.max_scroll);
    assert_eq!(app.panes[0].detail_offset, expected_down);
    app.update(test_mouse_action(
        MouseEventKind::Up(MouseButton::Left),
        outer_x,
        below_y,
    ));
    assert_eq!(app.hovering_chat_scrollbar, Some(0));
    app.update(test_mouse_action(MouseEventKind::Moved, outside_x, below_y));
    assert_eq!(app.hovering_chat_scrollbar, None);
}

#[test]
fn chat_scrollbar_hover_is_per_pane_and_resize_clears_it() {
    let mut app = test_long_chat_app();
    app.add_split_pane("antigravity:demo-rate");
    assert_eq!(app.panes.len(), 2);
    let second_key = app.panes[1].session_key.clone();
    app.panes[1].view_mode = data::PaneViewMode::Chat;
    app.panes[1].tmux_name = Some("corral-chat-scrollbar-2".into());
    let mut msgs = Vec::new();
    for i in 0..24 {
        msgs.push(data::ConversationMessage::text_only(
            if i % 2 == 0 { "user" } else { "assistant" },
            format!("Second pane scrollbar line {i:02}"),
            None,
        ));
    }
    app.conversations.insert(second_key, msgs);
    let mut term = Terminal::new(TestBackend::new(260, 30)).unwrap();
    test_draw(&mut term, &mut app);
    assert_eq!(app.hits.chat_scrollbar_hits.len(), 2);
    let hit0 = *app
        .hits
        .chat_scrollbar_hits
        .iter()
        .find(|h| h.pane_idx == 0)
        .unwrap();
    let hit1 = *app
        .hits
        .chat_scrollbar_hits
        .iter()
        .find(|h| h.pane_idx == 1)
        .unwrap();
    assert_eq!(hit0.hot_lane.width, 2);
    assert_eq!(hit1.hot_lane.width, 2);
    let thumb0_y = hit0.thumb_top + hit0.thumb_len / 2;
    let thumb1_y = hit1.thumb_top + hit1.thumb_len / 2;

    app.dirty = false;
    app.update(test_mouse_action(
        MouseEventKind::Moved,
        hit0.hot_lane.x + 1,
        thumb0_y,
    ));
    assert!(app.dirty);
    assert_eq!(app.hovering_chat_scrollbar, Some(0));
    test_draw(&mut term, &mut app);
    let buf = term.backend().buffer();
    let covered_by_hud = |x: u16, y: u16| app.hits.hud_rects.iter().any(|(r, _)| hit(*r, x, y));
    let mut checked0 = 0u16;
    for y in hit0.lane.y..hit0.lane.y + hit0.lane.height {
        if covered_by_hud(hit0.lane.x, y) || covered_by_hud(hit0.lane.x + 1, y) {
            continue;
        }
        checked0 += 1;
        let in_thumb = y >= hit0.thumb_top && y < hit0.thumb_top + hit0.thumb_len;
        if in_thumb {
            assert_eq!(buf[(hit0.lane.x, y)].symbol(), "▐");
            assert_eq!(buf[(hit0.lane.x + 1, y)].symbol(), "▌");
        } else {
            assert_eq!(buf[(hit0.lane.x, y)].symbol(), "│");
            assert_eq!(buf[(hit0.lane.x + 1, y)].symbol(), " ");
        }
    }
    assert!(checked0 >= hit0.lane.height.saturating_sub(1));
    let mut checked1 = 0u16;
    for y in hit1.lane.y..hit1.lane.y + hit1.lane.height {
        if covered_by_hud(hit1.lane.x, y) || covered_by_hud(hit1.lane.x + 1, y) {
            continue;
        }
        checked1 += 1;
        let sym = buf[(hit1.lane.x, y)].symbol();
        let in_thumb = y >= hit1.thumb_top && y < hit1.thumb_top + hit1.thumb_len;
        assert_eq!(sym == "┃", in_thumb, "other pane must stay idle at row {y}");
        assert_eq!(buf[(hit1.lane.x + 1, y)].symbol(), " ");
    }
    assert!(checked1 >= hit1.lane.height.saturating_sub(1));

    app.dirty = false;
    app.update(test_mouse_action(
        MouseEventKind::Moved,
        hit1.hot_lane.x + 1,
        thumb1_y,
    ));
    assert!(app.dirty);
    assert_eq!(app.hovering_chat_scrollbar, Some(1));
    test_draw(&mut term, &mut app);
    let buf = term.backend().buffer();
    let covered_by_hud = |x: u16, y: u16| app.hits.hud_rects.iter().any(|(r, _)| hit(*r, x, y));
    let mut checked0_after = 0u16;
    for y in hit0.lane.y..hit0.lane.y + hit0.lane.height {
        if covered_by_hud(hit0.lane.x, y) || covered_by_hud(hit0.lane.x + 1, y) {
            continue;
        }
        checked0_after += 1;
        let sym = buf[(hit0.lane.x, y)].symbol();
        let in_thumb = y >= hit0.thumb_top && y < hit0.thumb_top + hit0.thumb_len;
        assert_eq!(sym == "┃", in_thumb, "first pane must collapse at row {y}");
        assert_eq!(buf[(hit0.lane.x + 1, y)].symbol(), " ");
    }
    assert!(checked0_after >= hit0.lane.height.saturating_sub(1));
    for y in hit1.thumb_top..hit1.thumb_top + hit1.thumb_len {
        assert_eq!(buf[(hit1.lane.x, y)].symbol(), "▐");
        assert_eq!(buf[(hit1.lane.x + 1, y)].symbol(), "▌");
    }

    app.update(test_mouse_action(
        MouseEventKind::Moved,
        hit0.lane.x,
        thumb0_y,
    ));
    assert_eq!(app.hovering_chat_scrollbar, Some(0));
    app.update(Action::Resize);
    assert_eq!(app.hovering_chat_scrollbar, None);
    assert!(app.dragging_chat_scrollbar.is_none());
    test_draw(&mut term, &mut app);
    let buf = term.backend().buffer();
    let covered_by_hud = |x: u16, y: u16| app.hits.hud_rects.iter().any(|(r, _)| hit(*r, x, y));
    for sb_hit in &app.hits.chat_scrollbar_hits {
        let outer_x = sb_hit.lane.x + 1;
        let mut checked = 0u16;
        for y in sb_hit.lane.y..sb_hit.lane.y + sb_hit.lane.height {
            if covered_by_hud(outer_x, y) {
                continue;
            }
            checked += 1;
            assert_eq!(
                buf[(outer_x, y)].symbol(),
                " ",
                "resize must collapse pane {} at row {y}",
                sb_hit.pane_idx
            );
        }
        assert!(checked >= sb_hit.lane.height.saturating_sub(1));
    }
}

#[test]
fn chat_scrollbar_compact_split_reuses_right_divider_without_double_line() {
    let mut app = test_long_chat_app();
    app.add_split_pane("antigravity:demo-rate");
    assert_eq!(app.panes.len(), 2);
    let second_key = app.panes[1].session_key.clone();
    app.panes[1].view_mode = data::PaneViewMode::Chat;
    app.panes[1].tmux_name = Some("corral-chat-scrollbar-2".into());
    let mut msgs = Vec::new();
    for i in 0..24 {
        msgs.push(data::ConversationMessage::text_only(
            if i % 2 == 0 { "user" } else { "assistant" },
            format!("Second pane scrollbar line {i:02}"),
            None,
        ));
    }
    app.conversations.insert(second_key, msgs);

    // 160 cols total with sidebar leaves ~60 cols per pane (< 100 compact split).
    let mut term = Terminal::new(TestBackend::new(160, 30)).unwrap();
    test_draw(&mut term, &mut app);
    let pal = app.palette;
    let pane0 = app.hits.pane_rects[0];
    let pane1 = app.hits.pane_rects[1];
    assert!(pane0.width < 100, "pane0 must be compact: {}", pane0.width);
    assert!(pane1.width < 100, "pane1 must be compact: {}", pane1.width);
    let div_x = pane0.right();
    assert_eq!(pane1.x, div_x + 1);

    let hit0 = *app
        .hits
        .chat_scrollbar_hits
        .iter()
        .find(|h| h.pane_idx == 0)
        .expect("pane0 scrollbar hit");
    let hit1 = *app
        .hits
        .chat_scrollbar_hits
        .iter()
        .find(|h| h.pane_idx == 1)
        .expect("pane1 scrollbar hit");

    // Pane 0 reuses the shared right divider; hot_lane spans [div_x - 1, div_x].
    assert_eq!(hit0.lane.x, div_x);
    assert_eq!(hit0.lane.y, pane0.y);
    assert_eq!(hit0.lane.width, 1);
    assert_eq!(hit0.lane.height, pane0.height);
    assert_eq!(
        hit0.hot_lane,
        ratatui::layout::Rect::new(div_x - 1, hit0.lane.y, 2, hit0.lane.height)
    );
    // Rightmost pane keeps its scrollbar at its own right edge.
    assert_eq!(hit1.lane.x, pane1.right() - 1);

    // Buffer checks: freed margin `div_x - 1` has no vertical rail glyphs; shared
    // divider renders seamless `pal.divider` track and `pal.dim` idle thumb.
    let buf = term.backend().buffer();
    for y in pane0.y..pane0.bottom() {
        let margin_sym = buf[(div_x - 1, y)].symbol();
        assert!(
            margin_sym != "│" && margin_sym != "┃" && margin_sym != "█",
            "freed margin must have no scrollbar glyph at row {y}: {margin_sym:?}"
        );
        let cell = &buf[(div_x, y)];
        let in_thumb = y >= hit0.thumb_top && y < hit0.thumb_top + hit0.thumb_len;
        if in_thumb {
            assert_eq!(cell.symbol(), "┃", "idle thumb at row {y}");
            assert_eq!(cell.fg, pal.dim, "idle thumb fg at row {y}");
        } else {
            assert_eq!(cell.symbol(), "│", "shared track at row {y}");
            assert_eq!(cell.fg, pal.divider, "shared track fg at row {y}");
        }
    }
    // Composer/footer rows below `view_h` stay plain `pal.divider`.
    let body_bottom = term.size().unwrap().height - 1;
    for y in (hit0.lane.y + hit0.lane.height)..body_bottom {
        let cell = &buf[(div_x, y)];
        assert_eq!(cell.symbol(), "│", "lower divider at row {y}");
        assert_eq!(cell.fg, pal.divider, "lower divider fg at row {y}");
    }

    // Pointer shape: Pointer on shared divider transcript rows, Default below.
    assert_eq!(
        resolve_pointer_shape(&app, div_x, hit0.thumb_top),
        PointerShape::Pointer
    );
    assert_eq!(
        resolve_pointer_shape(&app, div_x - 1, hit0.thumb_top),
        PointerShape::Pointer
    );
    assert_eq!(
        resolve_pointer_shape(&app, div_x, hit0.lane.y + hit0.lane.height),
        PointerShape::Default
    );

    // Hovering either column in hot_lane expands thumb in-place to `█` on `div_x`,
    // never spilling into pane 1 (`pane1.x`).
    let pane1_col_before: Vec<String> = (hit0.lane.y..hit0.lane.y + hit0.lane.height)
        .map(|y| buf[(pane1.x, y)].symbol().to_string())
        .collect();
    for hover_x in [div_x - 1, div_x] {
        app.update(test_mouse_action(
            MouseEventKind::Moved,
            hover_x,
            hit0.thumb_top,
        ));
        assert_eq!(app.hovering_chat_scrollbar, Some(0));
        test_draw(&mut term, &mut app);
        let buf = term.backend().buffer();
        for y in hit0.lane.y..hit0.lane.y + hit0.lane.height {
            let in_thumb = y >= hit0.thumb_top && y < hit0.thumb_top + hit0.thumb_len;
            if in_thumb {
                assert_eq!(buf[(div_x, y)].symbol(), "█");
                assert_eq!(buf[(div_x, y)].fg, pal.muted);
            } else {
                assert_eq!(buf[(div_x, y)].symbol(), "│");
                assert_eq!(buf[(div_x, y)].fg, pal.divider);
            }
            assert_eq!(buf[(div_x - 1, y)].symbol(), " ");
            assert_eq!(
                buf[(pane1.x, y)].symbol(),
                pane1_col_before[(y - hit0.lane.y) as usize],
                "hover must never spill into pane1 at row {y}"
            );
        }
    }

    // Dragging thumb on `div_x` scrolls pane 0 to top and bottom without selection.
    app.update(test_mouse_action(
        MouseEventKind::Down(MouseButton::Left),
        div_x,
        hit0.thumb_top,
    ));
    assert!(app.dragging_chat_scrollbar.is_some());
    assert!(app.selection.is_none());
    app.update(test_mouse_action(
        MouseEventKind::Drag(MouseButton::Left),
        div_x,
        hit0.lane.y,
    ));
    assert_eq!(app.panes[0].detail_offset, 0);
    assert!(!app.panes[0].detail_stick_bottom);
    app.update(test_mouse_action(
        MouseEventKind::Drag(MouseButton::Left),
        div_x,
        hit0.lane.y + hit0.lane.height + 4,
    ));
    assert_eq!(app.panes[0].detail_offset, hit0.max_scroll);
    assert!(app.panes[0].detail_stick_bottom);
    app.update(test_mouse_action(
        MouseEventKind::Up(MouseButton::Left),
        div_x,
        hit0.lane.y + hit0.lane.height + 4,
    ));
    assert!(app.dragging_chat_scrollbar.is_none());

    // Wheel events directly on `div_x` scroll pane 0.
    app.update(test_mouse_action(
        MouseEventKind::ScrollUp,
        div_x,
        hit0.lane.y + 2,
    ));
    assert_eq!(
        app.panes[0].detail_offset,
        hit0.max_scroll.saturating_sub(3)
    );
    assert!(!app.panes[0].detail_stick_bottom);
    app.update(test_mouse_action(
        MouseEventKind::ScrollDown,
        div_x,
        hit0.lane.y + 2,
    ));
    assert_eq!(app.panes[0].detail_offset, hit0.max_scroll);
    assert!(app.panes[0].detail_stick_bottom);

    // Non-overflowing pane 0 restores plain `pal.divider` along the full divider.
    let saved_msgs = app
        .conversations
        .insert(
            "claude:demo-login".into(),
            vec![data::ConversationMessage::text_only(
                "assistant",
                "short",
                None,
            )],
        )
        .unwrap();
    test_draw(&mut term, &mut app);
    assert!(app.hits.chat_scrollbar_hits.iter().all(|h| h.pane_idx != 0));
    let buf = term.backend().buffer();
    for y in pane0.y..body_bottom {
        assert_eq!(buf[(div_x, y)].symbol(), "│");
        assert_eq!(buf[(div_x, y)].fg, pal.divider);
    }

    // Restoring overflow and switching pane 0 to Terminal view also leaves plain divider.
    app.conversations
        .insert("claude:demo-login".into(), saved_msgs);
    app.panes[0].view_mode = data::PaneViewMode::Terminal;
    test_draw(&mut term, &mut app);
    assert!(app.hits.chat_scrollbar_hits.iter().all(|h| h.pane_idx != 0));
    let buf = term.backend().buffer();
    for y in pane0.y..body_bottom {
        assert_eq!(buf[(div_x, y)].symbol(), "│");
        assert_eq!(buf[(div_x, y)].fg, pal.divider);
    }
}

#[test]
fn chat_scrollbar_three_way_split_has_zero_divider_contention() {
    let mut app = test_long_chat_app();
    app.add_split_pane("antigravity:demo-rate");
    app.add_split_pane("codex:demo-review");
    assert_eq!(app.panes.len(), 3);
    for (i, pane) in app.panes.iter_mut().enumerate() {
        pane.view_mode = data::PaneViewMode::Chat;
        pane.tmux_name = Some(format!("corral-chat-scrollbar-3-{i}"));
    }
    let keys: Vec<String> = app.panes.iter().map(|p| p.session_key.clone()).collect();
    for (pi, sk) in keys.iter().enumerate() {
        let msgs: Vec<data::ConversationMessage> = (0..24)
            .map(|i| {
                data::ConversationMessage::text_only(
                    if i % 2 == 0 { "user" } else { "assistant" },
                    format!("Pane {pi} line {i:02}"),
                    None,
                )
            })
            .collect();
        app.conversations.insert(sk.clone(), msgs);
    }

    let mut term = Terminal::new(TestBackend::new(180, 28)).unwrap();
    test_draw(&mut term, &mut app);
    let pane0 = app.hits.pane_rects[0];
    let pane1 = app.hits.pane_rects[1];
    let pane2 = app.hits.pane_rects[2];
    assert!(pane0.width < 100 && pane1.width < 100 && pane2.width < 100);
    assert_eq!(app.hits.chat_scrollbar_hits.len(), 3);

    let hit0 = *app
        .hits
        .chat_scrollbar_hits
        .iter()
        .find(|h| h.pane_idx == 0)
        .unwrap();
    let hit1 = *app
        .hits
        .chat_scrollbar_hits
        .iter()
        .find(|h| h.pane_idx == 1)
        .unwrap();
    let hit2 = *app
        .hits
        .chat_scrollbar_hits
        .iter()
        .find(|h| h.pane_idx == 2)
        .unwrap();

    assert_eq!(hit0.lane.x, pane0.right());
    assert_eq!(hit1.lane.x, pane1.right());
    assert_eq!(hit2.lane.x, pane2.right() - 1);
    assert_ne!(hit0.lane.x, hit1.lane.x);
    assert_ne!(hit1.lane.x, hit2.lane.x);

    let buf = term.backend().buffer();
    for pane in [pane0, pane1] {
        for y in pane.y..pane.bottom() {
            let sym = buf[(pane.right() - 1, y)].symbol();
            assert!(
                sym != "│" && sym != "┃" && sym != "█",
                "freed margin before divider must stay clean at ({}, {y}): {sym:?}",
                pane.right() - 1
            );
        }
    }
}

#[test]
fn notification_banner_baseline_transitions_and_settle_parity() {
    use corral_core::notifications::{STATUS_ABORTED, STATUS_DONE};

    let mut ws = data::WorkspaceData::default();
    let base_session =
        |key: &str, rt: &str, status: &str, cid: &str, retry: Option<bool>, qt: Option<&str>| {
            let id = key
                .split_once(':')
                .map(|(_, i)| i)
                .unwrap_or(key)
                .to_string();
            data::SessionItem {
                key: key.into(),
                runtime: rt.into(),
                id,
                path: format!("/tmp/{key}.jsonl"),
                cwd: "/tmp/proj".into(),
                project_label: "proj".into(),
                title: format!("Title {key}"),
                mtime: data::now_epoch(),
                live: true,
                hosted_tmux_name: None,
                loop_count: Some(1),
                first_user_msg: "hi".into(),
                last_user_msg: "hi".into(),
                last_agent_msg: "Finished **all** [checks](https://example.com)".into(),
                status_tag: status.into(),
                completion_id: cid.into(),
                terminal_error_retryable: retry,
                event_time: Some(data::now_epoch()),
                question_token: qt.map(ToString::to_string),
                dot: data::AttentionDot::None,
                needs_attention: false,
                delegated_run: None,
            }
        };

    // Cold-start empty workspace stays uninitialized.
    let mut app = AppState::new(
        ws.clone(),
        Palette::dark(),
        HashMap::new(),
        None,
        0.0,
        HashMap::from([
            ("claude".into(), true),
            ("codex".into(), true),
            ("pi".into(), true),
            ("cursor".into(), true),
        ]),
        true,
        false,
    );
    assert!(!app.notifications.is_initialized());

    // First non-empty WorkspaceReloaded seeds baseline without emitting toasts.
    ws.order = vec![
        "claude:s1".into(),
        "codex:s2".into(),
        "pi:s3".into(),
        "cursor:s4".into(),
    ];
    ws.sessions.insert(
        "claude:s1".into(),
        base_session("claude:s1", "claude", STATUS_DONE, "c1", None, None),
    );
    ws.sessions.insert(
        "codex:s2".into(),
        base_session("codex:s2", "codex", "⏳执行中", "", None, None),
    );
    ws.sessions.insert(
        "pi:s3".into(),
        base_session("pi:s3", "pi", "⏳执行中", "", None, None),
    );
    ws.sessions.insert(
        "cursor:s4".into(),
        base_session("cursor:s4", "cursor", "⏳执行中", "", None, None),
    );
    app.update(Action::WorkspaceReloaded(ws.clone()));
    assert!(app.notifications.is_initialized());
    assert!(app.notifications.toasts.is_empty());

    // Consecutive DONE, waiting token, and retryable abort (transient suppressed!).
    // Cursor weak-evidence DONE with empty completion_id must stay suppressed.
    let mut ws2 = ws.clone();
    ws2.sessions.insert(
        "claude:s1".into(),
        base_session("claude:s1", "claude", STATUS_DONE, "c2", None, None),
    );
    ws2.sessions.insert(
        "codex:s2".into(),
        base_session("codex:s2", "codex", STATUS_ABORTED, "a1", Some(true), None),
    );
    ws2.sessions.insert(
        "pi:s3".into(),
        base_session("pi:s3", "pi", "⏳执行中", "", None, Some("q-new")),
    );
    ws2.sessions.insert(
        "cursor:s4".into(),
        base_session("cursor:s4", "cursor", STATUS_DONE, "", None, None),
    );
    app.update(Action::WorkspaceReloaded(ws2.clone()));
    assert_eq!(app.notifications.toasts.len(), 2);
    let kinds: HashSet<_> = app.notifications.toasts.iter().map(|t| t.kind).collect();
    assert!(kinds.contains(&crate::app::notifications::NotificationKind::Completed));
    assert!(kinds.contains(&crate::app::notifications::NotificationKind::Waiting));
    let done_toast = app
        .notifications
        .toasts
        .iter()
        .find(|t| t.kind == crate::app::notifications::NotificationKind::Completed)
        .unwrap();
    assert_eq!(done_toast.body, "Finished all checks");

    // Verify retryable abort escalates after 75s via poll_settled_aborts.
    let now_unix = data::now_epoch() + 76.0;
    let now_mono = std::time::Instant::now();
    assert!(app
        .notifications
        .poll_settled_aborts(&ws2.sessions, now_unix, now_mono));
    assert!(app
        .notifications
        .toasts
        .iter()
        .any(|t| t.session_key == "codex:s2"
            && t.kind == crate::app::notifications::NotificationKind::Aborted));
}

#[test]
fn notification_banner_animation_hover_pause_and_stacking() {
    use crate::app::notifications::{
        NotificationCenter, NotificationKind, TOAST_COLLAPSE_DURATION, TOAST_DWELL_DURATION,
        TOAST_ENTER_DURATION,
    };
    use corral_core::notifications::LocalNotificationEvent;
    use std::time::Duration;

    let ev = |key: &str, kind: &str, title: &str, body: &str| LocalNotificationEvent {
        key: key.into(),
        title: title.into(),
        runtime: "claude".into(),
        cwd: "/tmp".into(),
        body: body.into(),
        kind: kind.into(),
        completion_id: format!("cid-{title}"),
        ts: 100.0,
    };

    let t0 = std::time::Instant::now();
    let mut center = NotificationCenter::new();
    assert!(center.push_event(ev("claude:1", "completed", "First", "body 1"), t0));
    let id1 = center.toasts[0].id;
    assert!(center.has_animation());
    let f_start = center.toasts[0].width_fraction(t0);
    let f_mid = center.toasts[0].width_fraction(t0 + TOAST_ENTER_DURATION / 2);
    assert!(f_start < f_mid && f_mid < 1.0);

    // Finish entering -> visible dwell with exact deadline.
    let t_vis = t0 + TOAST_ENTER_DURATION;
    center.advance(t_vis);
    assert!(!center.has_animation());
    assert_eq!(center.toasts[0].width_fraction(t_vis), 1.0);
    assert_eq!(
        center.next_deadline(0.0, t_vis),
        Some(t_vis + TOAST_DWELL_DURATION)
    );

    // Hover pauses dwell timer; advancing past dwell does not collapse.
    let t_hover = t_vis + Duration::from_secs(3);
    assert!(center.update_hover(Some(id1), t_hover));
    assert_eq!(center.next_deadline(0.0, t_hover), None);
    center.advance(t_vis + TOAST_DWELL_DURATION + Duration::from_secs(5));
    assert_eq!(center.toasts.len(), 1);
    assert!(!center.toasts[0].is_collapsing());

    // Leave hover -> resumes with remaining (TOAST_DWELL_DURATION - 3s), then auto-shrinks and removes.
    let t_leave = t_vis + TOAST_DWELL_DURATION + Duration::from_secs(6);
    assert!(center.update_hover(None, t_leave));
    let dl = center.next_deadline(0.0, t_leave).unwrap();
    let rem = dl.duration_since(t_leave);
    let expected = TOAST_DWELL_DURATION - Duration::from_secs(3);
    assert!(
        rem >= expected - Duration::from_millis(100)
            && rem <= expected + Duration::from_millis(100)
    );
    center.advance(dl);
    assert!(center.toasts[0].is_collapsing());
    assert!(center.has_animation());
    let f_shrink = center.toasts[0].width_fraction(dl + TOAST_COLLAPSE_DURATION / 2);
    assert!(f_shrink > 0.0 && f_shrink < 1.0);
    center.advance(dl + TOAST_COLLAPSE_DURATION);
    assert!(center.toasts.is_empty());

    // Stacking cap (3 active) + duplicate (session_key, kind) updates in place.
    let t1 = t0 + Duration::from_secs(20);
    center.push_event(ev("claude:1", "completed", "T1", "old"), t1);
    center.push_event(ev("claude:2", "waiting", "T2", "b2"), t1);
    center.push_event(ev("claude:3", "aborted", "T3", "b3"), t1);
    center.push_event(ev("claude:1", "completed", "T1-new", "new"), t1);
    let active_count = center.toasts.iter().filter(|t| !t.is_collapsing()).count();
    assert_eq!(active_count, 3);
    assert_eq!(center.toasts[0].title, "T1-new");
    assert_eq!(center.toasts[0].body, "new");
    assert_eq!(center.toasts[0].kind, NotificationKind::Completed);

    // 4th distinct toast collapses oldest ("claude:2").
    center.push_event(ev("claude:4", "completed", "T4", "b4"), t1);
    let oldest = center
        .toasts
        .iter()
        .find(|t| t.session_key == "claude:2")
        .unwrap();
    assert!(oldest.is_collapsing());
}

#[test]
fn notification_banner_click_jumps_close_dismisses_and_cjk_edge_clean() {
    use corral_core::notifications::LocalNotificationEvent;
    use std::time::Duration;

    let mut app = make_demo_app();
    app.lang = crate::core::i18n::UiLang::Zh;
    app.open_single_pane("claude:demo-login", false);
    // Filter out the target session so jump must clear conflicting filters.
    app.runtime_filters.insert("claude".into());
    app.filter_query = "no-such-match".into();
    app.older_expanded = false;
    app.rebuild_rows(None);

    // Insert CJK text behind the top-right toast to verify split-cell cleanup.
    app.conversations.insert(
        "claude:demo-login".into(),
        vec![data::ConversationMessage::text_only(
            "assistant",
            "这是一段用来验证右上角浮动通知框覆盖中文双宽字符时不会残留半格的测试正文内容。"
                .repeat(8),
            None,
        )],
    );
    app.panes[0].view_mode = data::PaneViewMode::Chat;

    let t0 = std::time::Instant::now() - Duration::from_millis(500);
    app.notifications.push_event(
        LocalNotificationEvent {
            key: "pi:demo-bench".into(),
            title: "性能分析会话".into(),
            runtime: "pi".into(),
            cwd: "/Users/dev/corral".into(),
            body: "内存占用已从 312 MiB 降至 72 MiB".into(),
            kind: "completed".into(),
            completion_id: "c-bench".into(),
            ts: data::now_epoch(),
        },
        t0,
    );
    app.notifications.advance(std::time::Instant::now());

    let mut term = Terminal::new(TestBackend::new(120, 28)).unwrap();
    test_draw(&mut term, &mut app);
    let buf = term.backend().buffer();
    assert_eq!(app.hits.notification_toast_rects.len(), 1);
    assert_eq!(app.hits.notification_toast_close_rects.len(), 1);
    let (toast_rect, toast_id) = app.hits.notification_toast_rects[0];
    let (close_rect, close_id) = app.hits.notification_toast_close_rects[0];
    assert_eq!(toast_id, close_id);
    assert_eq!(toast_rect.y, 2);
    assert_eq!(toast_rect.height, 3);

    let txt = test_rect_text(buf, toast_rect);
    let compact = txt.replace(' ', "");
    assert!(
        compact.contains("工作已完成"),
        "toast header missing: {txt}"
    );
    assert!(
        compact.contains("性能分析会话"),
        "toast title missing: {txt}"
    );
    assert!(compact.contains("内存占用"), "toast body missing: {txt}");
    assert!(
        !txt.contains('╭') && !txt.contains('╰'),
        "borderless toast must not draw box borders: {txt}"
    );
    assert_eq!(
        resolve_pointer_shape(&app, toast_rect.x + 3, toast_rect.y + 1),
        PointerShape::Pointer
    );

    // No dangling empty continuation cell immediately outside left/right toast edge.
    for row_y in toast_rect.y..toast_rect.y + toast_rect.height {
        if toast_rect.x + toast_rect.width < 120 {
            assert!(
                !buf[(toast_rect.x + toast_rect.width, row_y)]
                    .symbol()
                    .is_empty(),
                "dangling continuation cell right of toast at row {row_y}"
            );
        }
    }

    // Modal open blocks toast click.
    app.push_modal(Modal::Settings { cursor: 0 });
    app.update(test_mouse_action(
        MouseEventKind::Down(MouseButton::Left),
        toast_rect.x + 4,
        toast_rect.y + 1,
    ));
    assert!(app.modals.is_empty(), "outside click closed modal first");
    assert_eq!(
        app.notifications.toasts.len(),
        1,
        "modal must consume click before toast"
    );

    // Clicking × collapses without navigating.
    app.update(test_mouse_action(
        MouseEventKind::Down(MouseButton::Left),
        close_rect.x + 1,
        close_rect.y,
    ));
    assert!(app.notifications.toasts[0].is_collapsing());
    assert_eq!(app.panes[0].session_key, "claude:demo-login");

    // Push a fresh toast and click its body -> clears filters, jumps, and focuses pane.
    app.notifications.toasts.clear();
    app.notifications.push_event(
        LocalNotificationEvent {
            key: "pi:demo-bench".into(),
            title: "性能分析会话".into(),
            runtime: "pi".into(),
            cwd: "/Users/dev/corral".into(),
            body: "完成验证".into(),
            kind: "waiting".into(),
            completion_id: "q-bench".into(),
            ts: data::now_epoch(),
        },
        t0,
    );
    app.notifications.advance(std::time::Instant::now());
    test_draw(&mut term, &mut app);
    let (body_rect, _) = app.hits.notification_toast_rects[0];
    app.update(test_mouse_action(
        MouseEventKind::Down(MouseButton::Left),
        body_rect.x + 4,
        body_rect.y + 1,
    ));
    assert!(app.notifications.toasts.is_empty());
    assert!(app.filter_query.is_empty());
    assert!(app.runtime_filters.is_empty());
    assert!(app.older_expanded);
    assert_eq!(app.panes[0].session_key, "pi:demo-bench");
    assert_eq!(app.selected_session_key().as_deref(), Some("pi:demo-bench"));
    assert_eq!(app.base_focus, crate::app::state::BaseFocus::Pane(0));
}

#[test]
fn notification_banner_visual_svgs_dump() {
    use corral_core::notifications::LocalNotificationEvent;
    use std::time::Duration;

    let out_dir = match std::env::var("CORRAL_TOAST_PREVIEW_DIR") {
        Ok(d) if !d.is_empty() => std::path::PathBuf::from(d),
        _ => return,
    };
    std::fs::create_dir_all(&out_dir).unwrap();

    for (name, palette, lang) in [
        ("dark_zh", Palette::dark(), crate::core::i18n::UiLang::Zh),
        ("light_en", Palette::light(), crate::core::i18n::UiLang::En),
    ] {
        let mut app = make_demo_app();
        app.palette = palette;
        app.lang = lang;
        app.open_single_pane("claude:demo-login", false);
        app.panes[0].view_mode = data::PaneViewMode::Chat;
        let t_vis = std::time::Instant::now() - Duration::from_millis(500);
        app.notifications.push_event(
            LocalNotificationEvent {
                key: "pi:demo-bench".into(),
                title: "Profile scan worker memory".into(),
                runtime: "pi".into(),
                cwd: "/Users/dev/corral".into(),
                body: "Steady phys_footprint dropped from 312 MiB to 72 MiB.".into(),
                kind: "aborted".into(),
                completion_id: "a1".into(),
                ts: data::now_epoch(),
            },
            t_vis,
        );
        app.notifications.push_event(
            LocalNotificationEvent {
                key: "codex:demo-review".into(),
                title: "Review login changes".into(),
                runtime: "codex".into(),
                cwd: "/Users/dev/webapp".into(),
                body: "Should I cap retry jitter at 250ms before merging?".into(),
                kind: "waiting".into(),
                completion_id: "w1".into(),
                ts: data::now_epoch(),
            },
            t_vis,
        );
        app.notifications.push_event(
            LocalNotificationEvent {
                key: "claude:demo-login".into(),
                title: "Fix the login race".into(),
                runtime: "claude".into(),
                cwd: "/Users/dev/webapp".into(),
                body: "All 24 auth tests pass after per-session lock fix.".into(),
                kind: "completed".into(),
                completion_id: "c1".into(),
                ts: data::now_epoch(),
            },
            t_vis,
        );
        app.notifications.advance(std::time::Instant::now());
        // Hover the middle card to verify hover border contrast.
        let mid_id = app.notifications.toasts[1].id;
        app.notifications
            .update_hover(Some(mid_id), std::time::Instant::now());

        let mut term = Terminal::new(TestBackend::new(124, 30)).unwrap();
        test_draw(&mut term, &mut app);
        assert_eq!(app.hits.notification_toast_rects.len(), 3);
        let r0 = app.hits.notification_toast_rects[0].0;
        let r1 = app.hits.notification_toast_rects[1].0;
        let r2 = app.hits.notification_toast_rects[2].0;
        assert_eq!(r0.height, 3);
        assert_eq!(
            r1.y,
            r0.y + r0.height,
            "toasts must stack flush with zero blank rows"
        );
        assert_eq!(
            r2.y,
            r1.y + r1.height,
            "toasts must stack flush with zero blank rows"
        );
        let svg = render_buffer_to_svg(term.backend().buffer(), 124, 30, &app.palette);
        std::fs::write(out_dir.join(format!("toast_{name}.svg")), svg).unwrap();
    }

    // Also render a single-card dark preview to verify solo framing.
    let mut solo_app = make_demo_app();
    solo_app.palette = Palette::dark();
    solo_app.lang = crate::core::i18n::UiLang::Zh;
    solo_app.open_single_pane("claude:demo-login", false);
    solo_app.panes[0].view_mode = data::PaneViewMode::Chat;
    let t_vis = std::time::Instant::now() - Duration::from_millis(500);
    solo_app.notifications.push_event(
        LocalNotificationEvent {
            key: "claude:demo-login".into(),
            title: "Fix the login race".into(),
            runtime: "claude".into(),
            cwd: "/Users/dev/webapp".into(),
            body: "All 24 auth tests pass after per-session lock fix.".into(),
            kind: "completed".into(),
            completion_id: "c1".into(),
            ts: data::now_epoch(),
        },
        t_vis,
    );
    solo_app.notifications.advance(std::time::Instant::now());
    let mut term = Terminal::new(TestBackend::new(124, 30)).unwrap();
    test_draw(&mut term, &mut solo_app);
    let svg = render_buffer_to_svg(term.backend().buffer(), 124, 30, &solo_app.palette);
    std::fs::write(out_dir.join("toast_dark_single_zh.svg"), svg).unwrap();
}

#[test]
fn notification_banner_design_a_palettes_compact_footer_and_hover() {
    use crate::app::notifications::NotificationKind;
    use crate::core::theme::runtime_color;
    use corral_core::notifications::LocalNotificationEvent;
    use ratatui::layout::Rect;
    use ratatui::style::{Color, Modifier};
    use std::time::{Duration, Instant};
    use unicode_width::UnicodeWidthStr;

    for pal in [Palette::dark(), Palette::light()] {
        let mut app = make_demo_app();
        app.palette = pal;
        app.lang = crate::core::i18n::UiLang::Zh;
        let t_vis = Instant::now() - Duration::from_millis(500);
        for (key, kind, runtime, title, body) in [
            (
                "claude:1",
                "completed",
                "claude",
                "修复登录竞态",
                "认证测试全部通过",
            ),
            (
                "codex:1",
                "waiting",
                "codex",
                "Review login changes",
                "Should I cap retry jitter at 250ms?",
            ),
            (
                "pi:1",
                "aborted",
                "pi",
                "Profile scan worker memory",
                "Steady footprint dropped to 72 MiB.",
            ),
        ] {
            app.notifications.push_event(
                LocalNotificationEvent {
                    key: key.into(),
                    title: title.into(),
                    runtime: runtime.into(),
                    cwd: "/tmp".into(),
                    body: body.into(),
                    kind: kind.into(),
                    completion_id: format!("cid-{key}"),
                    ts: 100.0,
                },
                t_vis,
            );
        }
        app.notifications.advance(Instant::now());
        assert_eq!(app.notifications.toasts.len(), 3);

        let (expected_primary_bg, expected_alt_bg, expected_hover_bg) = if pal.is_dark {
            (
                Color::Rgb(38, 43, 51),
                Color::Rgb(42, 48, 56),
                Color::Rgb(49, 58, 67),
            )
        } else {
            (
                Color::Rgb(239, 242, 245),
                Color::Rgb(230, 234, 239),
                Color::Rgb(249, 252, 251),
            )
        };
        if pal.is_dark {
            assert_eq!(expected_primary_bg, pal.panel);
        } else {
            assert_eq!(expected_primary_bg, pal.surface);
            assert_eq!(expected_alt_bg, pal.panel);
        }
        assert_ne!(expected_primary_bg, pal.background);
        assert_ne!(expected_alt_bg, pal.background);

        let area = Rect::new(0, 0, 44, 14);
        let mut term = Terminal::new(TestBackend::new(80, 16)).unwrap();
        term.draw(|f| crate::ui::pane::render_notification_toasts(f, area, &mut app))
            .unwrap();
        assert_eq!(app.hits.notification_toast_rects.len(), 3);

        let buf = term.backend().buffer();
        for (idx, &(rect, id)) in app.hits.notification_toast_rects.iter().enumerate() {
            let toast = app
                .notifications
                .toasts
                .iter()
                .find(|t| t.id == id)
                .unwrap();
            let expected_bg = if idx.is_multiple_of(2) {
                expected_primary_bg
            } else {
                expected_alt_bg
            };
            let accent = match toast.kind {
                NotificationKind::Completed => pal.success,
                NotificationKind::Waiting => pal.warning,
                NotificationKind::Aborted => pal.error,
            };
            assert_eq!(rect.height, 3);
            assert_eq!(rect.width, 40);
            if idx > 0 {
                let (prev, _) = app.hits.notification_toast_rects[idx - 1];
                assert_eq!(rect.y, prev.y + prev.height, "cards must stack flush");
            }
            for row_y in rect.y..rect.y + rect.height {
                assert_eq!(buf[(rect.x, row_y)].symbol(), "▎");
                assert_eq!(buf[(rect.x, row_y)].fg, accent);
                assert_eq!(buf[(rect.x, row_y)].bg, expected_bg);
                for x in rect.x + 1..rect.x + rect.width {
                    // Wide CJK glyphs span two columns; the continuation cell is covered
                    // by the leading cell and may remain backend-default after diffing.
                    if x > rect.x && buf[(x - 1, row_y)].symbol().width() == 2 {
                        continue;
                    }
                    assert_eq!(
                        buf[(x, row_y)].bg,
                        expected_bg,
                        "card bg mismatch idx={idx} row={row_y} x={x} symbol={:?}",
                        buf[(x, row_y)].symbol()
                    );
                }
            }

            let inner_x = rect.x + 2;
            let max_x = rect.x + rect.width;
            let close_x = max_x - 2;
            assert_eq!(
                buf[(inner_x, rect.y)].symbol(),
                toast.title.chars().next().unwrap().to_string()
            );
            assert_eq!(buf[(inner_x, rect.y)].fg, pal.foreground);
            assert!(buf[(inner_x, rect.y)].modifier.contains(Modifier::BOLD));
            assert_eq!(buf[(close_x, rect.y)].symbol(), "×");
            assert_eq!(buf[(close_x, rect.y)].fg, pal.muted);
            assert!(!buf[(close_x, rect.y)].modifier.contains(Modifier::BOLD));
            assert_eq!(buf[(close_x - 1, rect.y)].symbol(), " ");

            assert_eq!(buf[(inner_x, rect.y + 1)].fg, pal.soft);
            assert!(!buf[(inner_x, rect.y + 1)].modifier.contains(Modifier::BOLD));

            let inner_w = (max_x - 1 - inner_x) as usize;
            let status = app.lang.notification_kind_title(toast.kind);
            let rt = crate::core::theme::runtime_display_name(&toast.runtime);
            let expected_cluster = format!("{status} · {rt}");
            assert!(expected_cluster.width() <= inner_w);
            let foot_row: String = (inner_x..max_x - 1)
                .map(|x| buf[(x, rect.y + 2)].symbol())
                .collect();
            let compact = |s: &str| s.replace(' ', "");
            assert_eq!(compact(&foot_row), compact(&expected_cluster));
            assert_eq!(buf[(inner_x, rect.y + 2)].fg, accent);
            assert!(!buf[(inner_x, rect.y + 2)].modifier.contains(Modifier::BOLD));
            let sep_x = inner_x + status.width() as u16;
            assert_eq!(buf[(sep_x, rect.y + 2)].symbol(), " ");
            assert_eq!(buf[(sep_x, rect.y + 2)].fg, pal.muted);
            assert_eq!(buf[(sep_x + 1, rect.y + 2)].symbol(), "·");
            assert_eq!(buf[(sep_x + 1, rect.y + 2)].fg, pal.muted);
            let rt_x = sep_x + 3;
            assert_eq!(
                buf[(rt_x, rect.y + 2)].symbol(),
                rt.chars().next().unwrap().to_string()
            );
            assert_eq!(buf[(rt_x, rect.y + 2)].fg, pal.muted);
            assert_ne!(
                buf[(rt_x, rect.y + 2)].fg,
                runtime_color(&toast.runtime, pal.is_dark)
            );
            assert!(
                rt_x < max_x - 1 - rt.width() as u16,
                "runtime must sit in the left cluster, not flush right"
            );
        }

        let mid_id = app.notifications.toasts[1].id;
        assert!(app.notifications.update_hover(Some(mid_id), Instant::now()));
        let mut hover_term = Terminal::new(TestBackend::new(80, 16)).unwrap();
        hover_term
            .draw(|f| crate::ui::pane::render_notification_toasts(f, area, &mut app))
            .unwrap();
        let hover_buf = hover_term.backend().buffer();
        for (idx, &(rect, id)) in app.hits.notification_toast_rects.iter().enumerate() {
            let toast = app
                .notifications
                .toasts
                .iter()
                .find(|t| t.id == id)
                .unwrap();
            let expected_bg = if id == mid_id {
                expected_hover_bg
            } else if idx.is_multiple_of(2) {
                expected_primary_bg
            } else {
                expected_alt_bg
            };
            let accent = match toast.kind {
                NotificationKind::Completed => pal.success,
                NotificationKind::Waiting => pal.warning,
                NotificationKind::Aborted => pal.error,
            };
            let expected_rail = if id == mid_id { "▌" } else { "▎" };
            for row_y in rect.y..rect.y + rect.height {
                assert_eq!(hover_buf[(rect.x, row_y)].symbol(), expected_rail);
                assert_eq!(hover_buf[(rect.x, row_y)].fg, accent);
                assert_eq!(hover_buf[(rect.x, row_y)].bg, expected_bg);
            }
            let close_x = rect.x + rect.width - 2;
            assert_eq!(hover_buf[(close_x, rect.y)].symbol(), "×");
            assert_eq!(hover_buf[(close_x, rect.y)].fg, pal.muted);
            assert!(!hover_buf[(close_x, rect.y)]
                .modifier
                .contains(Modifier::BOLD));
        }
    }
}

#[test]
fn notification_banner_narrow_status_priority_and_animated_close_never_overlap() {
    use crate::app::notifications::NotificationToastPhase;
    use crate::core::theme::runtime_display_name;
    use corral_core::notifications::LocalNotificationEvent;
    use ratatui::layout::Rect;
    use ratatui::style::Modifier;
    use std::time::{Duration, Instant};
    use unicode_width::UnicodeWidthStr;

    for pal in [Palette::dark(), Palette::light()] {
        for (lang, kind, runtime, title, expected_footer) in [
            (
                crate::core::i18n::UiLang::En,
                "waiting",
                "claude",
                "Need a decision before merge",
                "Waiting for your reply",
            ),
            (
                crate::core::i18n::UiLang::Zh,
                "completed",
                "antigravity",
                "检查分屏布局",
                "工作已完成",
            ),
            (
                crate::core::i18n::UiLang::Zh,
                "completed",
                "claude",
                "检查分屏布局",
                "工作已完成 · Claude",
            ),
            (
                crate::core::i18n::UiLang::En,
                "completed",
                "claude",
                "Check pane layout",
                "Work finished · Claude",
            ),
        ] {
            let mut app = make_demo_app();
            app.palette = pal;
            app.lang = lang;
            let t_vis = Instant::now() - Duration::from_millis(500);
            app.notifications.push_event(
                LocalNotificationEvent {
                    key: format!("{runtime}:{title}"),
                    title: title.into(),
                    runtime: runtime.into(),
                    cwd: "/tmp".into(),
                    body: "compact footer".into(),
                    kind: kind.into(),
                    completion_id: format!("cid-{title}"),
                    ts: 100.0,
                },
                t_vis,
            );
            app.notifications.advance(Instant::now());

            let mut term = Terminal::new(TestBackend::new(48, 12)).unwrap();
            let area = Rect::new(0, 0, 30, 10);
            term.draw(|f| crate::ui::pane::render_notification_toasts(f, area, &mut app))
                .unwrap();
            assert_eq!(app.hits.notification_toast_rects.len(), 1);
            let (rect, _) = app.hits.notification_toast_rects[0];
            assert_eq!(rect.width, 26);
            assert_eq!(rect.height, 3);
            let buf = term.backend().buffer();
            let inner_x = rect.x + 2;
            let inner_max_x = rect.x + rect.width - 1;
            let foot_row: String = (inner_x..inner_max_x)
                .map(|x| buf[(x, rect.y + 2)].symbol())
                .collect();
            let compact = |s: &str| s.replace(' ', "");
            assert_eq!(compact(&foot_row), compact(expected_footer));
            if expected_footer.contains(" · ") {
                assert!(compact(&foot_row).contains(runtime_display_name(runtime)));
            } else {
                assert!(!foot_row.contains('·'));
                assert!(!compact(&foot_row).contains(runtime_display_name(runtime)));
                assert!(!foot_row.contains('…'));
            }
        }

        let mut app = make_demo_app();
        app.palette = pal;
        app.lang = crate::core::i18n::UiLang::En;
        let t0 = Instant::now();
        app.notifications.push_event(
            LocalNotificationEvent {
                key: "claude:anim".into(),
                title: "This is a very long animated session title that must clip before close"
                    .into(),
                runtime: "claude".into(),
                cwd: "/tmp".into(),
                body: "Preview body stays clipped inside the shrinking card".into(),
                kind: "completed".into(),
                completion_id: "cid-anim".into(),
                ts: 100.0,
            },
            t0,
        );
        let mut saw_clipped_status = false;
        let mut saw_status_only = false;
        let mut saw_full_cluster = false;
        for elapsed_ms in (0..=160).step_by(4) {
            let now = Instant::now();
            app.notifications.toasts[0].phase = NotificationToastPhase::Entering {
                started_at: now - Duration::from_millis(elapsed_ms),
                hover_intent: false,
            };
            let mut term = Terminal::new(TestBackend::new(80, 8)).unwrap();
            let area = Rect::new(0, 0, 44, 8);
            term.draw(|f| crate::ui::pane::render_notification_toasts(f, area, &mut app))
                .unwrap();
            assert_eq!(app.hits.notification_toast_rects.len(), 1);
            let (rect, _) = app.hits.notification_toast_rects[0];
            assert_eq!(rect.height, 3);
            assert_eq!(rect.y, 2);
            let vis_w = rect.width;
            assert!((1..=40).contains(&vis_w));
            let buf = term.backend().buffer();
            for row_y in rect.y..rect.y + rect.height {
                assert_eq!(buf[(rect.x, row_y)].symbol(), "▎");
                assert_eq!(buf[(rect.x, row_y)].fg, pal.success);
            }
            if vis_w < 10 {
                assert!(app.hits.notification_toast_close_rects.is_empty());
                for row_y in rect.y..rect.y + rect.height {
                    for x in rect.x + 1..rect.x + rect.width {
                        assert_eq!(buf[(x, row_y)].symbol(), " ");
                    }
                }
                continue;
            }
            assert_eq!(app.hits.notification_toast_close_rects.len(), 1);
            let (close_rect, _) = app.hits.notification_toast_close_rects[0];
            let inner_x = rect.x + 2;
            let inner_max_x = rect.x + rect.width - 1;
            let close_x = close_rect.x + 1;
            assert_eq!(close_x, rect.x + rect.width - 2);
            assert_eq!(close_rect.y, rect.y);
            assert_eq!(close_rect.width, 3);
            assert_eq!(buf[(close_rect.x, rect.y)].symbol(), " ");
            assert_eq!(buf[(close_x, rect.y)].symbol(), "×");
            assert_eq!(buf[(close_x, rect.y)].fg, pal.muted);
            assert!(!buf[(close_x, rect.y)].modifier.contains(Modifier::BOLD));
            let title_region: String = (inner_x..close_rect.x)
                .map(|x| buf[(x, rect.y)].symbol())
                .collect();
            assert!(
                !title_region.contains('×'),
                "title overlaps close at vis_w={vis_w}: {title_region:?}"
            );
            assert!(
                title_region.contains('…'),
                "long title must ellipsize at vis_w={vis_w}: {title_region:?}"
            );

            let inner_w = (inner_max_x - inner_x) as usize;
            let status = "Work finished";
            let rt = "Claude";
            let sep = " · ";
            let expected = if status.width() + sep.width() + rt.width() <= inner_w {
                saw_full_cluster = true;
                format!("{status}{sep}{rt}")
            } else if status.width() <= inner_w {
                saw_status_only = true;
                status.to_string()
            } else {
                saw_clipped_status = true;
                crate::ui::truncate_ellipsis(status, inner_w)
            };
            let foot_row: String = (inner_x..inner_max_x)
                .map(|x| buf[(x, rect.y + 2)].symbol())
                .collect();
            assert_eq!(
                foot_row.replace(' ', ""),
                expected.replace(' ', ""),
                "vis_w={vis_w} inner_w={inner_w}"
            );
            if !expected.contains(" · ") {
                assert!(
                    !foot_row.contains('·'),
                    "dangling separator at vis_w={vis_w}"
                );
                assert!(
                    !foot_row.contains(rt),
                    "unexpected runtime at vis_w={vis_w}"
                );
            }
        }
        assert!(
            saw_clipped_status && saw_status_only && saw_full_cluster,
            "expected narrow, status-only and full-cluster animation frames"
        );
    }
}

#[test]
fn render_buffer_to_svg_draws_seamless_block_and_box_primitives() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    let glyphs = ["▎", "▌", "│", "┃", "─", "▄", "▀"];
    let mut buf = Buffer::empty(Rect::new(0, 0, glyphs.len() as u16, 1));
    for (i, g) in glyphs.iter().enumerate() {
        buf[(i as u16, 0)].set_symbol(g);
    }
    let svg = render_buffer_to_svg(&buf, glyphs.len() as u16, 1, &Palette::dark());
    assert!(
        !svg.contains("<text"),
        "block/box glyphs must render as seamless geometry, not <text>: {svg}"
    );
    assert!(
        svg.contains("height=\"18.00\""),
        "vertical bars must span full 18px row height: {svg}"
    );
    assert!(
        svg.contains("width=\"8.40\""),
        "horizontal rules/caps must span full 8.4px cell width: {svg}"
    );
    assert!(
        svg.contains("shape-rendering=\"crispEdges\""),
        "rect primitives must use crispEdges to eliminate subpixel seams: {svg}"
    );
}

#[test]
fn design_a_palette_contrast_and_monotonic_surface_ladder() {
    fn rel_lum(c: ratatui::style::Color) -> f64 {
        let ratatui::style::Color::Rgb(r, g, b) = c else {
            panic!("expected Rgb color, got {c:?}");
        };
        let ch = |v: u8| {
            let s = (v as f64) / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * ch(r) + 0.7152 * ch(g) + 0.0722 * ch(b)
    }
    fn contrast(a: ratatui::style::Color, b: ratatui::style::Color) -> f64 {
        let la = rel_lum(a);
        let lb = rel_lum(b);
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    for (name, pal) in [("dark", Palette::dark()), ("light", Palette::light())] {
        assert_eq!(
            pal.stripe_bg, pal.background,
            "{name}: unified Design A canvas must eliminate zebra stripe alternation"
        );
        assert!(
            contrast(pal.foreground, pal.background) >= 10.0,
            "{name}: foreground/background contrast too low"
        );
        assert!(
            contrast(pal.muted, pal.background) >= 4.5,
            "{name}: muted/background contrast must satisfy WCAG AA (>=4.5:1)"
        );
        assert!(
            contrast(pal.primary, pal.background) >= 4.5,
            "{name}: primary/background contrast must satisfy WCAG AA (>=4.5:1)"
        );
        assert!(
            contrast(pal.foreground, pal.split_active_cursor) >= 4.5,
            "{name}: foreground/split_active_cursor contrast must satisfy WCAG AA (>=4.5:1)"
        );
        assert_eq!(pal.block_cursor, pal.selection_bg);
        assert_eq!(pal.split_cursor, pal.selection_bg);
        assert_ne!(pal.split_bg, pal.block_cursor);
        assert_ne!(pal.block_cursor, pal.split_active);
        assert_ne!(pal.split_active, pal.split_active_cursor);
        assert_ne!(pal.selection_bg, pal.panel);
        assert_ne!(pal.split_active, pal.panel);
        assert_ne!(pal.selection_bg, pal.surface);
        assert_ne!(pal.split_active, pal.surface);

        // Monotonic luminance progression along the 4-level split ladder.
        let l0 = rel_lum(pal.split_bg);
        let l1 = rel_lum(pal.block_cursor);
        let l2 = rel_lum(pal.split_active);
        let l3 = rel_lum(pal.split_active_cursor);
        if pal.is_dark {
            assert!(
                l0 < l1 && l1 < l2 && l2 < l3,
                "{name}: dark split ladder must brighten monotonically: {l0} {l1} {l2} {l3}"
            );
        } else {
            assert!(
                l0 > l1 && l1 > l2 && l2 > l3,
                "{name}: light split ladder must deepen monotonically: {l0} {l1} {l2} {l3}"
            );
        }
    }
}

#[test]
fn design_a_sidebar_cards_align_titles_and_keep_clean_breathing_gap() {
    use crate::app::state::SidebarRow;

    let mut app = make_demo_app();
    // Ensure we have both a dotted session and an undotted session visible at top.
    let mut dotted_key = None;
    let mut plain_key = None;
    for row in &app.rows {
        if let SidebarRow::SessionCard {
            session_key,
            in_group: None,
            ..
        } = row
        {
            if let Some(s) = app.data.sessions.get(session_key) {
                if s.dot != data::AttentionDot::None && dotted_key.is_none() {
                    dotted_key = Some(session_key.clone());
                } else if s.dot == data::AttentionDot::None && plain_key.is_none() {
                    plain_key = Some(session_key.clone());
                }
            }
        }
    }
    let dotted_key = dotted_key.expect("demo must contain a dotted session");
    let plain_key = plain_key.expect("demo must contain a plain session");

    let mut term = Terminal::new(TestBackend::new(128, 34)).unwrap();
    test_draw(&mut term, &mut app);
    let buf = term.backend().buffer();

    let mut dotted_title_x = None;
    let mut plain_title_x = None;
    for &(rect, row_idx) in &app.hits.list_row_rects {
        if let Some(SidebarRow::SessionCard {
            session_key: key,
            in_group: None,
            ..
        }) = app.rows.get(row_idx)
        {
            // Every 3-row card must keep row + 2 as an unhighlighted breathing gap on `pal.background`.
            if rect.height == 3 {
                let gap_y = rect.y + 2;
                for x in rect.x..rect.x + rect.width {
                    assert_eq!(
                        buf[(x, gap_y)].bg,
                        app.palette.background,
                        "card row 2 breathing gap must stay on calm canvas background"
                    );
                }
            }
            if row_idx == app.selected_row && rect.height >= 2 {
                assert_eq!(
                    buf[(rect.x, rect.y)].symbol(),
                    "▎",
                    "selected card row 0 must draw mint left accent rail"
                );
                assert_eq!(
                    buf[(rect.x, rect.y + 1)].symbol(),
                    "▎",
                    "selected card row 1 must draw mint left accent rail"
                );
                assert_eq!(buf[(rect.x + 2, rect.y)].bg, app.palette.block_cursor);
                assert_eq!(buf[(rect.x + 2, rect.y + 1)].bg, app.palette.block_cursor);
            }
            if key == &dotted_key || key == &plain_key {
                // Find first title character after rail(2) + fixed dot col(2) = rect.x + 4
                let first_char = app.data.sessions[key]
                    .title
                    .chars()
                    .next()
                    .unwrap()
                    .to_string();
                let mut found = None;
                for x in rect.x + 2..rect.x + rect.width {
                    if buf[(x, rect.y)].symbol() == first_char {
                        found = Some(x);
                        break;
                    }
                }
                if key == &dotted_key {
                    dotted_title_x = found;
                } else {
                    plain_title_x = found;
                }
            }
        }
    }
    assert_eq!(
        dotted_title_x, plain_title_x,
        "fixed 2-col status dot column must vertically align dotted and undotted session titles"
    );
    assert!(dotted_title_x.is_some());
}

#[test]
fn design_a_pane_bottom_bar_and_rounded_modals_in_dark_and_light() {
    for pal in [Palette::dark(), Palette::light()] {
        let mut app = make_demo_app();
        app.palette = pal;
        // Open 2 split panes so active vs inactive bottom bar contrast is tested.
        let keys: Vec<String> = app.data.order.iter().take(2).cloned().collect();
        app.open_single_pane(&keys[0], false);
        app.add_split_pane(&keys[1]);
        app.active_pane_idx = 0;
        app.base_focus = crate::app::state::BaseFocus::Pane(0);

        let mut term = Terminal::new(TestBackend::new(136, 32)).unwrap();
        test_draw(&mut term, &mut app);
        let buf = term.backend().buffer();
        assert_eq!(app.hits.pane_rects.len(), 2);
        let bar_y = app.hits.pane_close_rects[0].0.y;
        let p0_x = app.hits.pane_rects[0].x;
        let p1_x = app.hits.pane_rects[1].x;

        assert_eq!(
            buf[(p0_x, bar_y)].symbol(),
            "▎",
            "active pane bottom bar must show leading mint rail"
        );
        assert_eq!(buf[(p0_x, bar_y)].fg, pal.primary);
        assert_eq!(buf[(p0_x, bar_y)].bg, pal.pane_active);
        assert_eq!(
            buf[(p1_x, bar_y)].symbol(),
            " ",
            "inactive pane bottom bar must not show active mint rail"
        );
        assert_eq!(buf[(p1_x, bar_y)].bg, pal.footer_bg);

        // Verify Settings modal renders rounded corners (`╭`, `╮`, `╰`, `╯`) on `pal.surface`.
        app.push_modal(Modal::Settings { cursor: 0 });
        test_draw(&mut term, &mut app);
        let mbuf = term.backend().buffer();
        let mr = app.hits.modal_rect;
        assert_eq!(mbuf[(mr.x, mr.y)].symbol(), "╭");
        assert_eq!(mbuf[(mr.x + mr.width - 1, mr.y)].symbol(), "╮");
        assert_eq!(mbuf[(mr.x, mr.y + mr.height - 1)].symbol(), "╰");
        assert_eq!(
            mbuf[(mr.x + mr.width - 1, mr.y + mr.height - 1)].symbol(),
            "╯"
        );
        assert_eq!(mbuf[(mr.x, mr.y)].fg, pal.rule);
        assert_eq!(mbuf[(mr.x, mr.y)].bg, pal.surface);
    }
}

#[test]
fn design_a_visual_svgs_dump() {
    let out_dir = match std::env::var("CORRAL_DESIGN_A_PREVIEW_DIR") {
        Ok(d) if !d.is_empty() => std::path::PathBuf::from(d),
        _ => return,
    };
    std::fs::create_dir_all(&out_dir).unwrap();

    for (theme_name, pal) in [("dark", Palette::dark()), ("light", Palette::light())] {
        // 1. Default workspace: Chat view + Calm Sidebar
        let mut app = make_demo_app();
        app.palette = pal;
        app.open_single_pane("claude:demo-login", false);
        app.panes[0].view_mode = data::PaneViewMode::Chat;
        let mut term = Terminal::new(TestBackend::new(140, 36)).unwrap();
        test_draw(&mut term, &mut app);
        let svg = render_buffer_to_svg(term.backend().buffer(), 140, 36, &app.palette);
        std::fs::write(out_dir.join(format!("design_a_{theme_name}_main.svg")), svg).unwrap();

        // 2. Split view + Smart mode sidebar with grouped sections
        let mut smart_app = make_demo_app();
        smart_app.palette = pal;
        smart_app.smart_available = true;
        smart_app.smart_enabled = true;
        let all_keys: Vec<String> = smart_app.data.order.clone();
        if all_keys.len() >= 5 {
            use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};
            let now = data::now_epoch();
            let mk = |k: &str| {
                let s = &smart_app.data.sessions[k];
                SmartListMember {
                    key: k.to_string(),
                    ref_id: k.to_string(),
                    title: s.title.clone(),
                    runtime: s.runtime.clone(),
                    mtime: s.mtime,
                    effective_active_at: s.mtime,
                    live: s.live,
                    attention_kind: "none".into(),
                    project: s.project_label.clone(),
                }
            };
            let snap = SmartListSnapshot {
                schema_version: 1,
                revision: 1,
                generated_at: now,
                session_ttl_seconds: 129_600.0,
                staging_new: vec![],
                pinned_active: vec![],
                groups: vec![
                    SmartListGroup {
                        id: "grp_auth".into(),
                        name: "Auth & API".into(),
                        desc: String::new(),
                        last_active_at: now - 10.0,
                        session_count: 3,
                        sessions: vec![mk(&all_keys[0]), mk(&all_keys[1]), mk(&all_keys[2])],
                        ..Default::default()
                    },
                    SmartListGroup {
                        id: "grp_tui".into(),
                        name: "TUI Polish".into(),
                        desc: String::new(),
                        last_active_at: now - 120.0,
                        session_count: 2,
                        sessions: vec![mk(&all_keys[3]), mk(&all_keys[4])],
                        ..Default::default()
                    },
                ],
                fallback_recent: all_keys[5..].iter().map(|k| mk(k)).collect(),
                sections: None,
                failure_state: None,
            };
            smart_app.update(Action::SmartListSnapshot {
                snapshot: snap,
                refreshing: false,
            });
        }
        smart_app.rebuild_rows(None);
        let keys: Vec<String> = smart_app.data.order.iter().take(2).cloned().collect();
        smart_app.open_single_pane(&keys[0], false);
        smart_app.add_split_pane(&keys[1]);
        for p in &mut smart_app.panes {
            p.view_mode = data::PaneViewMode::Chat;
        }
        smart_app.active_pane_idx = 0;
        smart_app.base_focus = crate::app::state::BaseFocus::Pane(0);
        test_draw(&mut term, &mut smart_app);
        let svg = render_buffer_to_svg(term.backend().buffer(), 140, 36, &smart_app.palette);
        std::fs::write(
            out_dir.join(format!("design_a_{theme_name}_smart_split.svg")),
            svg,
        )
        .unwrap();

        // 3. Quotas modal overlay
        let mut q_app = make_demo_app();
        q_app.palette = pal;
        q_app.quotas_snapshot = Some(crate::infra::quotas::demo_quotas_snapshot());
        q_app.open_single_pane("claude:demo-login", false);
        q_app.panes[0].view_mode = data::PaneViewMode::Chat;
        q_app.push_modal(Modal::Quotas { scroll: 0 });
        test_draw(&mut term, &mut q_app);
        let svg = render_buffer_to_svg(term.backend().buffer(), 140, 36, &q_app.palette);
        std::fs::write(
            out_dir.join(format!("design_a_{theme_name}_quotas.svg")),
            svg,
        )
        .unwrap();

        // 4. Settings modal overlay
        let mut s_app = make_demo_app();
        s_app.palette = pal;
        s_app.open_single_pane("claude:demo-login", false);
        s_app.panes[0].view_mode = data::PaneViewMode::Chat;
        s_app.push_modal(Modal::Settings { cursor: 1 });
        test_draw(&mut term, &mut s_app);
        let svg = render_buffer_to_svg(term.backend().buffer(), 140, 36, &s_app.palette);
        std::fs::write(
            out_dir.join(format!("design_a_{theme_name}_settings.svg")),
            svg,
        )
        .unwrap();
    }
}

#[test]
fn coco_pinned_first_row_and_pure_right_pane_surface() {
    use crate::app::state::{BaseFocus, SidebarRow};

    let mut app = make_demo_app();
    assert!(
        matches!(app.rows.first(), Some(SidebarRow::CocoPinned)),
        "Coco must be pinned as row 0 in normal sidebar mode"
    );
    let prior_pane_key = app.panes.first().map(|p| p.session_key.clone());

    // Enter Coco from row 0.
    let mut effects = Vec::new();
    app.open_coco(&mut effects);
    assert!(app.coco.active);
    assert_eq!(app.base_focus, BaseFocus::Coco);
    assert_eq!(app.selected_row, 0);
    // Prior coding panes must stay preserved underneath.
    assert_eq!(
        app.panes.first().map(|p| p.session_key.clone()),
        prior_pane_key
    );

    // Render pure Coco surface and verify zero coding chrome leaks into the right pane.
    let mut term = Terminal::new(TestBackend::new(120, 32)).unwrap();
    test_draw(&mut term, &mut app);
    let buf = term.backend().buffer();
    let mut full_text = String::new();
    for y in 0..32u16 {
        for x in 0..120u16 {
            full_text.push_str(buf[(x, y)].symbol());
        }
        full_text.push('\n');
    }
    assert!(full_text.contains("Coco"));
    assert!(full_text.contains("Memory") || full_text.contains("记忆"));
    assert!(!full_text.contains("+ New pane"));
    assert!(!full_text.contains("◇ Model"));
    assert!(!full_text.contains("Your prompts"));

    // Selecting any coding session exits Coco and restores prior panes.
    if let Some(ref k) = prior_pane_key {
        app.open_single_pane(k, false);
        assert!(!app.coco.active);
        assert_eq!(
            app.panes.first().map(|p| p.session_key.clone()),
            prior_pane_key
        );
    }
}

#[test]
fn coco_workspace_filter_and_modals_work() {
    use crate::app::state::SidebarRow;
    let mut app = make_demo_app();
    app.filter_query = "unrelated-xyz".into();
    assert!(!app.shows_coco_pinned());
    app.filter_query = "coc".into();
    assert!(app.shows_coco_pinned());
    app.filter_query.clear();
    app.rebuild_rows(None);
    assert!(matches!(app.rows.first(), Some(SidebarRow::CocoPinned)));

    // Memory & Jobs modals render cleanly without panic.
    let mut term = Terminal::new(TestBackend::new(100, 28)).unwrap();
    app.push_modal(Modal::CocoMemory {
        records: Vec::new(),
        query: String::new(),
        cursor: 0,
        status: String::new(),
    });
    test_draw(&mut term, &mut app);
    app.pop_modal();

    app.push_modal(Modal::CocoJobs {
        jobs: Vec::new(),
        cursor: 0,
        status: String::new(),
    });
    test_draw(&mut term, &mut app);
    app.pop_modal();
}

#[test]
fn coco_proactive_toast_opens_coco_on_click() {
    let mut app = make_demo_app();
    assert!(!app.coco.active);
    app.notifications
        .push_coco_proactive("后台任务已完成".into(), true);
    let mut term = Terminal::new(TestBackend::new(120, 32)).unwrap();
    test_draw(&mut term, &mut app);
    assert!(!app.hits.notification_toast_rects.is_empty());
    let (r, _id) = app.hits.notification_toast_rects[0];
    let _effects = app.update(Action::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: r.x + 1,
        row: r.y,
        modifiers: crossterm::event::KeyModifiers::NONE,
    }));
    assert!(app.coco.active);
}

#[test]
fn smartlist_excludes_stale_coco_session_keys_even_without_cwd() {
    use crate::app::state::SidebarRow;
    use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};

    let mut app = make_demo_app();
    app.smart_available = true;
    app.smart_enabled = true;
    app.data.excluded_coco_keys.insert("pi:4ce33b0a".into());
    app.update(Action::SmartListSnapshot {
        snapshot: SmartListSnapshot {
            generated_at: data::now_epoch(),
            groups: vec![SmartListGroup {
                id: "g-mixed".into(),
                name: "Mixed".into(),
                sessions: vec![
                    SmartListMember {
                        key: "pi:4ce33b0a".into(),
                        title: "查询我的名字".into(),
                        runtime: "pi".into(),
                        project: "coco".into(),
                        mtime: data::now_epoch(),
                        live: true,
                        ..Default::default()
                    },
                    SmartListMember {
                        key: "claude:demo-login".into(),
                        title: "Fix the login race".into(),
                        runtime: "claude".into(),
                        project: "webapp".into(),
                        mtime: data::now_epoch(),
                        live: true,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        },
        refreshing: false,
    });
    assert!(matches!(app.rows.first(), Some(SidebarRow::CocoPinned)));
    assert!(
        !app.rows.iter().any(|r| matches!(
            r,
            SidebarRow::SessionCard { session_key, .. } if session_key == "pi:4ce33b0a"
        )),
        "stale Coco session must never appear in Smart List coding rows"
    );
    assert!(app.rows.iter().any(|r| matches!(
        r,
        SidebarRow::SessionCard { session_key, .. } if session_key == "claude:demo-login"
    )));
}

#[test]
fn chat_markdown_image_renders_skips_selection_and_opens_on_click() {
    use corral_tui::ui::pane::chat_image::{load_and_render, ChatImageCache, ImageSymbolTier};
    use std::sync::Arc;

    let tmp_dir = std::env::temp_dir().join(format!(
        "corral-tui-mdimg-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let img_path = tmp_dir.join("sample.png");
    let mut img = image::RgbaImage::new(64, 32);
    for (x, y, px) in img.enumerate_pixels_mut() {
        px.0 = if y < 16 {
            if x < 32 {
                [240, 80, 50, 255]
            } else {
                [50, 200, 120, 255]
            }
        } else {
            [40, 110, 230, 255]
        };
    }
    img.save(&img_path).unwrap();

    let mut app = make_demo_app();
    app.chat_images = ChatImageCache::with_mode(ImageSymbolTier::Octant, true);
    let key = app.panes.first().expect("demo pane").session_key.clone();
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.conversations.insert(
        key.clone(),
        vec![
            data::ConversationMessage::text_only("user", "Show the image", None),
            data::ConversationMessage::text_only(
                "assistant",
                format!(
                    "Before image\n\n![Demo Preview]({})\n\nAfter image",
                    img_path.display()
                ),
                None,
            ),
        ],
    );
    let next_gen = app.conv_generations.get(&key).copied().unwrap_or(0) + 1;
    app.conv_generations.insert(key.clone(), next_gen);

    // Frame 1: enqueues async image render and draws muted placeholder.
    let mut term = Terminal::new(TestBackend::new(110, 36)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let reqs = app.chat_images.take_pending();
    assert_eq!(
        reqs.len(),
        1,
        "expected exactly 1 queued image render request"
    );
    for req in reqs {
        let rendered = load_and_render(&req).map(Arc::new);
        assert!(rendered.is_some(), "temp PNG should decode and render");
        app.update(Action::ChatImageRendered {
            key: req.key,
            result: rendered,
        });
    }

    // Frame 2: draws full-color Octant mosaic lines, caption, and clickable hit rect.
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert!(!app.panes[0].chat_image_blocks.is_empty());
    let blk = &app.panes[0].chat_image_blocks[0];
    assert_eq!(blk.target.open_path.as_deref(), Some(img_path.as_path()));
    assert!(!app.hits.chat_image_rects.is_empty());
    let (img_rect, hit_target) = app.hits.chat_image_rects[0].clone();
    assert_eq!(hit_target.open_path.as_deref(), Some(img_path.as_path()));

    // Verify colored mosaic pixels actually hit the rendered terminal buffer.
    let buf = term.backend().buffer();
    let mut saw_red = false;
    let mut saw_blue = false;
    for y in img_rect.y..img_rect.y.saturating_add(img_rect.height) {
        for x in img_rect.x..img_rect.x.saturating_add(img_rect.width) {
            let cell = &buf[(x, y)];
            if cell.fg == ratatui::style::Color::Rgb(240, 80, 50)
                || cell.bg == ratatui::style::Color::Rgb(240, 80, 50)
            {
                saw_red = true;
            }
            if cell.fg == ratatui::style::Color::Rgb(40, 110, 230)
                || cell.bg == ratatui::style::Color::Rgb(40, 110, 230)
            {
                saw_blue = true;
            }
        }
    }
    assert!(
        saw_red && saw_blue,
        "expected truecolor red and blue image cells"
    );

    // Drag-selection across image rows must NOT apply selection_bg to mosaic cells.
    app.selection = Some(app::state::TextSelection {
        pane_idx: 0,
        start: (0, 0),
        end: (100, 30),
    });
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let buf_sel = term.backend().buffer();
    let mut sel_on_img = false;
    for x in img_rect.x..img_rect.x.saturating_add(img_rect.width) {
        let cell = &buf_sel[(x, img_rect.y)];
        if cell.bg == app.palette.selection_bg {
            sel_on_img = true;
        }
    }
    assert!(
        !sel_on_img,
        "image rows must be excluded from prose drag selection"
    );
    app.selection = None;

    // Clicking the inline image opens the full-screen Modal::ImageViewer lightbox.
    let click_effects = app.update(Action::Mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: img_rect.x + 1,
        row: img_rect.y,
        modifiers: crossterm::event::KeyModifiers::NONE,
    }));
    assert!(
        click_effects.is_empty(),
        "inline image click opens lightbox instead of external viewer"
    );
    assert!(matches!(app.top_modal(), Some(Modal::ImageViewer { .. })));

    // Render fullscreen viewer (120×38), fulfill queued high-res render, re-render.
    let mut full_term = Terminal::new(TestBackend::new(120, 38)).unwrap();
    full_term
        .draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
    let fs_reqs = app.chat_images.take_pending();
    assert!(
        fs_reqs
            .iter()
            .any(|r| r.key.max_rows > 28 && r.key.cols > img_rect.width as usize),
        "expected a full-screen high-resolution render request"
    );
    for req in fs_reqs {
        let rendered = load_and_render(&req).map(Arc::new);
        assert!(rendered.is_some());
        app.update(Action::ChatImageRendered {
            key: req.key,
            result: rendered,
        });
    }
    full_term
        .draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();

    // Big 5×3 top-right close button is rendered and clickable with Pointer cursor.
    let close_rect = app.hits.image_viewer_close_rect;
    let content_rect = app.hits.image_viewer_content_rect;
    assert_eq!((close_rect.width, close_rect.height), (5, 3));
    assert!(close_rect.x >= 110 && close_rect.y <= 2);
    assert!(content_rect.width > img_rect.width);
    let fbuf = full_term.backend().buffer();
    assert_eq!(fbuf[(close_rect.x + 2, close_rect.y + 1)].symbol(), "╳");
    assert_eq!(
        resolve_pointer_shape(&app, close_rect.x + 2, close_rect.y + 1),
        PointerShape::Pointer
    );

    // Pressing `o` emits Effect::OpenExternalPath(img_path).
    let open_effects = app.update(Action::Key(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Char('o'),
        crossterm::event::KeyModifiers::NONE,
    )));
    assert!(open_effects.iter().any(|e| matches!(
        e,
        Effect::OpenExternalPath(p) if *p == img_path
    )));

    // Clicking inside image content keeps the lightbox open.
    app.update(Action::Mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: content_rect.x + content_rect.width / 2,
        row: content_rect.y + content_rect.height / 2,
        modifiers: crossterm::event::KeyModifiers::NONE,
    }));
    assert!(matches!(app.top_modal(), Some(Modal::ImageViewer { .. })));

    // Clicking the big top-right × closes the modal.
    app.update(Action::Mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: close_rect.x + 2,
        row: close_rect.y + 1,
        modifiers: crossterm::event::KeyModifiers::NONE,
    }));
    assert!(app.modals.is_empty());

    // Re-open and verify backdrop click & Esc close it cleanly.
    app.update(Action::Mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: img_rect.x + 1,
        row: img_rect.y,
        modifiers: crossterm::event::KeyModifiers::NONE,
    }));
    assert!(matches!(app.top_modal(), Some(Modal::ImageViewer { .. })));
    app.update(Action::Mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: 0,
        row: 0,
        modifiers: crossterm::event::KeyModifiers::NONE,
    }));
    assert!(app.modals.is_empty());

    let _ = std::fs::remove_dir_all(&tmp_dir);
}
