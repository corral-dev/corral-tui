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
        assert!(r.right() <= hit.lane.x, "HUD must align to text edge");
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
        assert!(r.right() <= hit_top.lane.x);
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
    for y in hit0.lane.y..hit0.lane.y + hit0.lane.height {
        let in_thumb = y >= hit0.thumb_top && y < hit0.thumb_top + hit0.thumb_len;
        if in_thumb {
            assert_eq!(buf[(hit0.lane.x, y)].symbol(), "▐");
            assert_eq!(buf[(hit0.lane.x + 1, y)].symbol(), "▌");
        } else {
            assert_eq!(buf[(hit0.lane.x, y)].symbol(), "│");
            assert_eq!(buf[(hit0.lane.x + 1, y)].symbol(), " ");
        }
    }
    for y in hit1.lane.y..hit1.lane.y + hit1.lane.height {
        let sym = buf[(hit1.lane.x, y)].symbol();
        let in_thumb = y >= hit1.thumb_top && y < hit1.thumb_top + hit1.thumb_len;
        assert_eq!(sym == "┃", in_thumb, "other pane must stay idle at row {y}");
        assert_eq!(buf[(hit1.lane.x + 1, y)].symbol(), " ");
    }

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
    for y in hit0.lane.y..hit0.lane.y + hit0.lane.height {
        let sym = buf[(hit0.lane.x, y)].symbol();
        let in_thumb = y >= hit0.thumb_top && y < hit0.thumb_top + hit0.thumb_len;
        assert_eq!(sym == "┃", in_thumb, "first pane must collapse at row {y}");
        assert_eq!(buf[(hit0.lane.x + 1, y)].symbol(), " ");
    }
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
    for hit in &app.hits.chat_scrollbar_hits {
        let outer_x = hit.lane.x + 1;
        for y in hit.lane.y..hit.lane.y + hit.lane.height {
            assert_eq!(
                buf[(outer_x, y)].symbol(),
                " ",
                "resize must collapse pane {} at row {y}",
                hit.pane_idx
            );
        }
    }
}
