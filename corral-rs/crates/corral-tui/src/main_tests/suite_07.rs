use super::*;

#[test]
fn pi_chat_uses_history_and_pins_status_even_when_scrolled_and_wrapped() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let sk = "pi:demo-bench";
    app.palette = Palette::light();
    app.open_single_pane(sk, false);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.panes[0].tmux_name = Some("pi-fixture".into());
    let session = app.data.sessions.get_mut(sk).unwrap();
    session.live = true;
    session.hosted_tmux_name = Some("pi-fixture".into());
    session.dot = data::AttentionDot::Working;
    app.conversations.insert(
        sk.to_owned(),
        vec![
            data::ConversationMessage::text_only("user", "prompt", None),
            data::ConversationMessage::text_only("assistant", "Only once.", None),
        ],
    );
    app.update(Action::LiveSnapshot {
        tmux_name: "pi-fixture".into(),
        raw_ansi: "prompt\nOnly once.\nUnrecognized custom tool\nsecret payload\n◊ Working… (7m 49s · ↓ 10k tokens)\n───────────────────────\n❯ \n".into(),
        state: crate::infra::tmux::PaneState::default(), history_offset: 0, gen: 1,
    });
    assert!(app.panes[0].chat_streaming_text.is_empty());
    let mut term = Terminal::new(TestBackend::new(110, 28)).unwrap();
    for scrolled in [false, true] {
        if scrolled {
            app.chat_drafts
                .entry(sk.into())
                .or_default()
                .insert_str("first\nsecond\nthird");
            app.conversations
                .get_mut(sk)
                .unwrap()
                .push(data::ConversationMessage::text_only(
                    "assistant",
                    "more\n".repeat(60),
                    None,
                ));
            app.panes[0].preview_total_lines = 80;
            app.panes[0].detail_stick_bottom = false;
            app.panes[0].detail_offset = 0;
        }
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let screen = buf.content.iter().map(|c| c.symbol()).collect::<String>();
        if let Ok(dir) = std::env::var("CORRAL_CHAT_TEST_FRAMES") {
            let svg = render_buffer_to_svg(buf, 110, 28, &app.palette);
            std::fs::write(format!("{dir}/working-{scrolled}.svg"), svg).unwrap();
        }
        assert_eq!(screen.matches("Only once.").count(), 1);
        assert!(!screen.contains("secret payload"));
        assert_eq!(screen.matches("Working…").count(), 1);
        let rect = app.hits.chat_composer_rects[0].0;
        let row = (rect.x..rect.right())
            .map(|x| buf[(x, rect.y - 1)].symbol())
            .collect::<String>();
        assert!(row.contains("Working… (7m 49s"), "{row:?}");
        assert!(!row.contains(['▎', '▍']));
        assert!(
            (rect.x..rect.right()).all(|x| buf[(x, rect.y - 2)].symbol().trim().is_empty()),
            "gap above Working must be blank"
        );
        if scrolled {
            assert!(!app.hits.chat_latest_rects.is_empty());
        }
    }
}

#[test]
fn chat_mode_pins_working_indicator_directly_above_composer() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let sk = "claude:demo-login".to_string();
    app.conversations.insert(
        sk.clone(),
        vec![data::ConversationMessage::text_only("user", "你好", None)],
    );
    app.open_single_pane(&sk, false);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.panes[0].tmux_name = Some("corral-pi-working-pin".into());
    if let Some(s) = app.data.sessions.get_mut(&sk) {
        s.live = true;
        s.hosted_tmux_name = Some("corral-pi-working-pin".into());
        s.dot = data::AttentionDot::Working;
    }
    app.panes[0].chat_stream_anchor_prompt = Some("你好".into());

    // Pi renders `• Working... (8s · thinking with max effort)` in its live pane
    let snap = concat!(
        "你好\n",
        "• Working... (8s · thinking with max effort)\n",
        "────────────────────────────────────────\n",
        "❯ \n",
    );
    app.update(Action::LiveSnapshot {
        tmux_name: "corral-pi-working-pin".into(),
        raw_ansi: snap.into(),
        state: crate::infra::tmux::PaneState::default(),
        history_offset: 0,
        gen: 1,
    });
    assert!(
        app.panes[0].chat_streaming_text.is_empty(),
        "working indicator must not be treated as message body"
    );
    assert_eq!(
        app.panes[0].chat_working_status.as_deref(),
        Some("Working... (8s · thinking with max effort)")
    );

    let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let content_rect = app.hits.pane_rects[0];
    let comp = app.hits.chat_composer_rects[0].0;
    let expected_status_y = comp.y - 1;
    let buf = term.backend().buffer();
    let row_text = |y: u16| -> String {
        (content_rect.x..content_rect.x + content_rect.width)
            .map(|x| buf[(x, y)].symbol())
            .collect()
    };
    let status_row = row_text(expected_status_y);
    assert!(
        status_row.contains("Working... (8s · thinking with max effort)"),
        "expected working indicator pinned on composer top row {expected_status_y}, got: {status_row:?}"
    );
    assert!(!status_row.contains(['▎', '▍']));
    assert!(
        row_text(comp.y - 2).trim().is_empty(),
        "gap row above Working must stay blank"
    );
    for y in content_rect.y..expected_status_y {
        assert!(
            !row_text(y).contains("Working..."),
            "working indicator must not float on row {y} above composer top row {expected_status_y}"
        );
    }
}

#[test]
fn chat_mode_hides_stop_button_after_turn_or_session_ends() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let sk = "claude:demo-login".to_string();
    app.open_single_pane(&sk, false);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.panes[0].tmux_name = Some("corral-pi-stop-test".into());
    if let Some(s) = app.data.sessions.get_mut(&sk) {
        s.live = true;
        s.hosted_tmux_name = Some("corral-pi-stop-test".into());
        s.dot = data::AttentionDot::Working;
    }
    app.base_focus = crate::app::state::BaseFocus::Pane(0);

    let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();

    // While working, the padded text-only Stop button must be visible
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert!(
        !app.hits.chat_stop_rects.is_empty(),
        "Stop button must be visible while session is working"
    );

    // Turn completes via ConversationLoaded -> Stop button must immediately hide
    let mut msgs = app.conversations.get(&sk).cloned().unwrap_or_default();
    msgs.push(data::ConversationMessage::text_only("user", "ping", None));
    msgs.push(data::ConversationMessage::text_only(
        "assistant",
        "pong",
        None,
    ));
    app.update(Action::ConversationLoaded {
        key: sk.clone(),
        messages: msgs,
        stamp: SessionConvStamp::default(),
        file_fp: 202,
    });
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert!(
        app.hits.chat_stop_rects.is_empty(),
        "Stop button must hide immediately after turn completes"
    );

    // Simulate session ending while chat_sending/working_status were set
    app.panes[0].chat_sending = true;
    app.panes[0].chat_working_status = Some("Working... (2s)".into());
    let mut ended_data = app.data.clone();
    if let Some(s) = ended_data.sessions.get_mut(&sk) {
        s.live = false;
        s.hosted_tmux_name = None;
        s.dot = data::AttentionDot::None;
    }
    app.update(Action::WorkspaceReloaded(ended_data));
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert!(
        app.hits.chat_stop_rects.is_empty(),
        "Stop button must hide after hosted session ends"
    );
}

#[test]
fn chat_streaming_keeps_latest_lines_pinned_to_bottom_after_scroll_back_down() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let sk = "claude:demo-login".to_string();
    app.open_single_pane(&sk, false);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.panes[0].tmux_name = Some("corral-pi-stick-test".into());
    app.base_focus = crate::app::state::BaseFocus::Pane(0);

    // Seed enough history to overflow the 24-row viewport
    let mut msgs = Vec::new();
    for i in 0..20 {
        msgs.push(data::ConversationMessage::text_only(
            if i % 2 == 0 { "user" } else { "assistant" },
            format!("History line {i}"),
            None,
        ));
    }
    app.conversations.insert(sk.clone(), msgs);

    let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let pane_rect = app.hits.pane_rects[0];
    assert!(app.panes[0].detail_stick_bottom);

    // Scroll up with mouse wheel -> disengages stick_bottom
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: pane_rect.x + 2,
        row: pane_rect.y + 2,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(!app.panes[0].detail_stick_bottom);
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    // Scroll back down to bottom with mouse wheel -> MUST re-engage detail_stick_bottom
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: pane_rect.x + 2,
        row: pane_rect.y + 2,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(
        app.panes[0].detail_stick_bottom,
        "scrolling back to max_scroll must re-enable detail_stick_bottom"
    );

    // Now deliver 30 new structured lines via ConversationLoaded
    // -> latest line must stay pinned at the bottom!
    let mut updated_msgs = app.conversations.get(&sk).cloned().unwrap_or_default();
    updated_msgs.push(data::ConversationMessage::text_only(
        "user",
        "Write 30 lines",
        None,
    ));
    let reply_body = (1..=30)
        .map(|i| format!("Line #{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    updated_msgs.push(data::ConversationMessage::text_only(
        "assistant",
        reply_body,
        None,
    ));
    app.update(Action::ConversationLoaded {
        key: sk.clone(),
        messages: updated_msgs,
        stamp: SessionConvStamp::default(),
        file_fp: 42,
    });

    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert!(app.panes[0].detail_stick_bottom);
    let visible = app.panes[0].rendered_plain_lines.join("\n");
    assert!(
        visible.contains("Line #30"),
        "latest structured line must stay pinned at bottom of viewport; got:\n{visible}"
    );
}

#[test]
fn chat_bottom_bar_and_model_picker_dedup_effort_and_spacing() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use serde_json::json;

    let mut app = make_demo_app();
    app.lang = crate::core::i18n::UiLang::En;
    let key = app.panes[0].session_key.clone();
    app.session_models.insert(
        key.clone(),
        crate::app::chat_features::SessionModelInfo {
            model: Some("Gemini 4 Neon High".into()),
            effort: Some("high".into()),
            catalog: Some(json!({
                "current_model": "gemini-4-neon",
                "current_effort": "high",
                "can_switch_model": true,
                "can_switch_effort": true,
                "models": [
                    {
                        "id": "gemini-4-carbon",
                        "label": "Gemini 4 Carbon",
                        "efforts": ["low", "medium", "high"]
                    },
                    {
                        "id": "gemini-4-neon",
                        "label": "Gemini 4 Neon",
                        "efforts": ["low", "medium", "high", "xhigh"]
                    },
                    {
                        "id": "gpt-6.3-astra",
                        "label": "GPT-6.3-Astra",
                        "efforts": ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"]
                    }
                ]
            })),
            switching: false,
        },
    );

    let backend = TestBackend::new(120, 30);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let buf = term.backend().buffer().clone();
    let mut screen = String::new();
    for y in 0..30 {
        for x in 0..120 {
            screen.push_str(buf[(x, y)].symbol());
        }
        screen.push('\n');
    }
    assert!(
        screen.contains("◇ Gemini 4 Neon · High"),
        "bottom bar should render deduplicated model + effort; got:\n{screen}"
    );
    assert!(
        !screen.contains("High · High"),
        "bottom bar must never duplicate effort; got:\n{screen}"
    );
    assert!(
        !screen.contains("]  ×") && !screen.contains("[ Chat") && !screen.contains("Chat │"),
        "bottom bar must use text-only mode switch without brackets/separator or double space before close; got:\n{screen}"
    );
    assert!(
        screen.contains("Chat   TUI    ×"),
        "bottom bar should render active/inactive text-only mode switch separated from close; got:\n{screen}"
    );

    let mut effects = Vec::new();
    app.open_model_picker_for_pane(0, &mut effects);
    match app.modals.last() {
        Some(Modal::ModelPicker {
            model_cursor,
            effort_cursor,
            ..
        }) => {
            assert_eq!(*model_cursor, 1, "model_cursor should match gemini-4-neon");
            assert_eq!(*effort_cursor, 2, "effort_cursor should match high");
        }
        other => panic!("expected ModelPicker, got {other:?}"),
    }

    app.update(Action::Key(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Down,
        crossterm::event::KeyModifiers::NONE,
    )));
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let buf2 = term.backend().buffer().clone();
    let mut screen2 = String::new();
    for y in 0..30 {
        for x in 0..120 {
            screen2.push_str(buf2[(x, y)].symbol());
        }
        screen2.push('\n');
    }
    assert!(
        screen2.contains("● Gemini 4 Neon"),
        "ModelPicker should show current-model dot ● on Gemini 4 Neon; got:\n{screen2}"
    );
    assert!(
        screen2.contains("Persistent"),
        "ModelPicker should fit all 7 effort levels including Persistent; got:\n{screen2}"
    );
}

#[test]
fn chat_empty_art_centers_in_transcript_viewport_not_composer_or_scrollback() {
    let mut app = make_demo_app();
    let key = test_insert_empty_session(&mut app, "claude", "empty-center");
    app.open_single_pane(&key, false);
    app.panes[0].detail_offset = 9;
    app.panes[0].detail_stick_bottom = false;
    app.panes[0].preview_total_lines = 11;

    let mut term = Terminal::new(TestBackend::new(120, 36)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let buf = term.backend().buffer();
    let viewport = app.hits.pane_rects[0];
    assert!(
        viewport.height >= 14,
        "expected room for large art: {viewport:?}"
    );
    assert_eq!(app.hits.chat_composer_rects.len(), 1);
    let composer = app.hits.chat_composer_rects[0].0;
    assert!(viewport.y + viewport.height <= composer.y);
    test_assert_empty_art(buf, viewport, "claude");
    let full = test_screen_text(buf, 120, 36);
    assert!(
        !full.contains("Send a message below"),
        "old empty-state hint must be gone; got:\n{full}"
    );
    assert!(
        app.panes[0].preview_cached_lines.is_empty(),
        "empty-state art must not be stored as scrollback lines"
    );
    assert_eq!(app.panes[0].preview_total_lines, 0);
    assert_eq!(app.panes[0].detail_offset, 0);
    assert!(app.panes[0].detail_stick_bottom);
    let viewport_text = test_rect_text(buf, viewport);
    assert!(!viewport_text.contains("Send a message"));
}

#[test]
fn chat_empty_art_selects_runtime_and_skips_kimi() {
    let mut app = make_demo_app();
    let mut rendered: Vec<(String, String)> = Vec::new();
    for runtime in ["antigravity", "claude", "codex", "cursor", "opencode", "pi"] {
        let key = test_insert_empty_session(&mut app, runtime, "empty-runtime");
        app.open_single_pane(&key, false);
        let mut term = Terminal::new(TestBackend::new(120, 36)).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let viewport = app.hits.pane_rects[0];
        test_assert_empty_art(buf, viewport, runtime);
        rendered.push((runtime.to_string(), test_rect_text(buf, viewport)));
    }
    for i in 0..rendered.len() {
        for j in i + 1..rendered.len() {
            assert_ne!(
                rendered[i].1, rendered[j].1,
                "runtime {} and {} must render distinct art",
                rendered[i].0, rendered[j].0
            );
        }
    }

    app.installed_runtimes.insert("kimi".into(), true);
    let kimi_key = test_insert_empty_session(&mut app, "kimi", "empty-kimi");
    app.open_single_pane(&kimi_key, false);
    let mut term = Terminal::new(TestBackend::new(120, 36)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let viewport = app.hits.pane_rects[0];
    assert!(
        test_braille_bounds(term.backend().buffer(), viewport).is_none(),
        "dormant Kimi must not render Braille art"
    );
}

#[test]
fn chat_empty_art_adapts_large_compact_and_tiny_on_resize() {
    let mut app = make_demo_app();
    let key = test_insert_empty_session(&mut app, "claude", "empty-resize");
    app.open_single_pane(&key, false);

    let mut large_term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    large_term
        .draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
    let large_vp = app.hits.pane_rects[0];
    test_assert_empty_art(large_term.backend().buffer(), large_vp, "claude");
    assert_eq!(
        test_braille_bounds(large_term.backend().buffer(), large_vp)
            .map(|(x0, y0, x1, y1)| (x1 + 1 - x0, y1 + 1 - y0)),
        Some((28, 14))
    );

    let mut compact_term = Terminal::new(TestBackend::new(120, 15)).unwrap();
    compact_term
        .draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
    let compact_vp = app.hits.pane_rects[0];
    test_assert_empty_art(compact_term.backend().buffer(), compact_vp, "claude");
    assert_eq!(
        test_braille_bounds(compact_term.backend().buffer(), compact_vp)
            .map(|(x0, y0, x1, y1)| (x1 + 1 - x0, y1 + 1 - y0)),
        Some((16, 8))
    );

    let mut tiny_term = Terminal::new(TestBackend::new(120, 8)).unwrap();
    tiny_term
        .draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
    let tiny_vp = app.hits.pane_rects[0];
    test_assert_empty_art(tiny_term.backend().buffer(), tiny_vp, "claude");
    assert_eq!(
        test_braille_bounds(tiny_term.backend().buffer(), tiny_vp)
            .map(|(x0, y0, x1, y1)| (x1 + 1 - x0, y1 + 1 - y0)),
        Some((1, 1))
    );
}

#[test]
fn chat_empty_art_disappears_for_optimistic_streaming_and_history() {
    let mut app = make_demo_app();
    let key = test_insert_empty_session(&mut app, "pi", "empty-hide");
    app.open_single_pane(&key, false);
    let mut term = Terminal::new(TestBackend::new(120, 36)).unwrap();
    let draw_art_present =
        |app: &mut AppState, term: &mut Terminal<TestBackend>, expected: bool| {
            term.draw(|f| {
                ui::render(f, app);
            })
            .unwrap();
            let viewport = app.hits.pane_rects[0];
            let present = test_braille_bounds(term.backend().buffer(), viewport).is_some();
            assert_eq!(present, expected, "art presence mismatch");
        };

    draw_art_present(&mut app, &mut term, true);

    app.push_optimistic_message(
        &key,
        data::ConversationMessage::text_only("user", "hello", None),
        0,
        0,
        None,
        false,
        true,
    );
    draw_art_present(&mut app, &mut term, false);
    app.chat_optimistic_msgs.remove(&key);
    draw_art_present(&mut app, &mut term, true);

    app.panes[0].chat_streaming_text = "partial reply".into();
    draw_art_present(&mut app, &mut term, false);
    app.panes[0].chat_streaming_text = "   ".into();
    draw_art_present(&mut app, &mut term, false);
    app.panes[0].chat_streaming_text.clear();
    draw_art_present(&mut app, &mut term, true);

    app.conversations.insert(
        key.clone(),
        vec![data::ConversationMessage::text_only("user", "hello", None)],
    );
    draw_art_present(&mut app, &mut term, false);
}

#[test]
fn chat_empty_art_shows_for_new_session_and_pending_launch_chat() {
    let mut app = make_demo_app();
    app.update(Action::HostedCreated {
        key: "codex:new-empty-session".into(),
        pending_key: None,
        tmux_name: "corral-codex-new-empty".into(),
        runtime: "codex".into(),
        cwd: "/tmp/art-project".into(),
        as_split: false,
    });
    assert_eq!(app.panes[0].session_key, "codex:new-empty-session");
    let mut term = Terminal::new(TestBackend::new(120, 36)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let viewport = app.hits.pane_rects[0];
    test_assert_empty_art(term.backend().buffer(), viewport, "codex");

    let mut pending_app = make_demo_app();
    pending_app.is_demo = false;
    let pending_key = "__pending__:claude:42";
    pending_app.open_pending_pane(pending_key, "claude", false);
    pending_app.panes[0].detail_offset = 7;
    pending_app.panes[0].detail_stick_bottom = false;
    pending_app.panes[0].preview_total_lines = 9;
    pending_app.panes[0].preview_cached_lines = vec![ratatui::text::Line::raw("stale")];
    term.draw(|f| {
        ui::render(f, &mut pending_app);
    })
    .unwrap();
    let pending_viewport = pending_app.hits.pane_rects[0];
    let pending_buf = term.backend().buffer();
    test_assert_empty_art(pending_buf, pending_viewport, "claude");
    let pending_content = test_rect_text(pending_buf, pending_viewport);
    assert!(!pending_content.contains("Starting"));
    assert!(!pending_content.contains("Working"));
    assert_eq!(pending_app.panes[0].detail_offset, 0);
    assert!(pending_app.panes[0].detail_stick_bottom);
    assert_eq!(pending_app.panes[0].preview_total_lines, 0);
    assert!(pending_app.panes[0].preview_cached_lines.is_empty());

    pending_app.update(Action::HostedCreated {
        key: "claude:new-pending-session".into(),
        pending_key: Some(pending_key.into()),
        tmux_name: "corral-claude-new-pending".into(),
        runtime: "claude".into(),
        cwd: "/tmp/art-project".into(),
        as_split: false,
    });
    term.draw(|f| {
        ui::render(f, &mut pending_app);
    })
    .unwrap();
    let hosted_viewport = pending_app.hits.pane_rects[0];
    assert_eq!(pending_app.hits.chat_composer_rects.len(), 1);
    test_assert_empty_art(term.backend().buffer(), hosted_viewport, "claude");
}

#[test]
fn chat_empty_art_preserves_failure_and_terminal_loading_states() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let pending_key = "__pending__:claude:43";
    app.open_pending_pane(pending_key, "claude", false);
    app.panes[0].view_mode = data::PaneViewMode::Terminal;
    let mut term = Terminal::new(TestBackend::new(120, 36)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let viewport = app.hits.pane_rects[0];
    assert!(
        test_braille_bounds(term.backend().buffer(), viewport).is_none(),
        "pending Terminal view must keep its loading state without art"
    );
    assert!(test_rect_text(term.backend().buffer(), viewport).contains("Starting claude"));

    app.update(Action::HostedFailed {
        pending_key: pending_key.into(),
        runtime: "claude".into(),
        error: "launch failed hard".into(),
    });
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let viewport = app.hits.pane_rects[0];
    let content = test_rect_text(term.backend().buffer(), viewport);
    assert!(content.contains("claude exited during startup"));
    assert!(content.contains("launch failed hard"));
    assert!(test_braille_bounds(term.backend().buffer(), viewport).is_none());
}

pub(super) fn test_draw(term: &mut Terminal<TestBackend>, app: &mut AppState) {
    term.draw(|f| {
        ui::render(f, app);
    })
    .unwrap();
}

pub(super) fn test_mouse_action(kind: MouseEventKind, column: u16, row: u16) -> Action {
    Action::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

pub(super) fn test_rects_overlap(a: ratatui::layout::Rect, b: ratatui::layout::Rect) -> bool {
    a.x < b.right() && b.x < a.right() && a.y < b.bottom() && b.y < a.bottom()
}

pub(super) fn test_chat_column(width: usize) -> (usize, usize) {
    if width >= 100 {
        let col_w = 92;
        ((width - col_w) / 2, col_w)
    } else {
        let pad = usize::from(width >= 10);
        (pad, width.saturating_sub(pad * 2).max(12.min(width)))
    }
}

pub(super) fn test_chat_lane_x(pane: ratatui::layout::Rect) -> u16 {
    let (pad, col_w) = test_chat_column(pane.width as usize);
    pane.x + (pad + col_w) as u16
}

pub(super) fn test_columns_text(
    buf: &ratatui::buffer::Buffer,
    x0: u16,
    x1: u16,
    y0: u16,
    height: u16,
) -> String {
    let mut out = String::new();
    for y in y0..y0 + height {
        for x in x0..x1 {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

pub(super) fn test_long_chat_app() -> AppState {
    let mut app = make_demo_app();
    app.is_demo = false;
    let sk = "claude:demo-login".to_string();
    app.open_single_pane(&sk, false);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.panes[0].tmux_name = Some("corral-chat-scrollbar".into());
    app.base_focus = crate::app::state::BaseFocus::Pane(0);
    let mut msgs = Vec::new();
    for i in 0..24 {
        msgs.push(data::ConversationMessage::text_only(
            if i % 2 == 0 { "user" } else { "assistant" },
            format!("Scrollbar test line {i:02}"),
            None,
        ));
    }
    app.conversations.insert(sk, msgs);
    app
}

#[test]
fn chat_scrollbar_tracks_top_mid_bottom_and_hides_when_fit() {
    let mut app = test_long_chat_app();
    let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    test_draw(&mut term, &mut app);
    let pane = app.hits.pane_rects[0];
    assert_eq!(app.hits.chat_scrollbar_hits.len(), 1);
    let hit = app.hits.chat_scrollbar_hits[0];
    assert_eq!(hit.pane_idx, 0);
    assert_eq!(hit.lane.x, pane.x + pane.width - 1);
    assert_eq!(hit.lane.y, pane.y);
    assert_eq!(hit.lane.width, 1);
    assert_eq!(hit.lane.height, pane.height);
    assert_eq!(hit.view_h, pane.height as usize);
    assert!(hit.max_scroll > 0);
    assert_eq!(
        hit.thumb_top + hit.thumb_len,
        hit.lane.y + hit.lane.height,
        "stick-bottom starts with thumb at the bottom endpoint"
    );
    let buf = term.backend().buffer();
    for y in hit.lane.y..hit.lane.y + hit.lane.height {
        let sym = buf[(hit.lane.x, y)].symbol();
        assert!(
            sym == "│" || sym == "┃",
            "unexpected scrollbar symbol {sym:?} at row {y}"
        );
        let in_thumb = y >= hit.thumb_top && y < hit.thumb_top + hit.thumb_len;
        assert_eq!(sym == "┃", in_thumb, "thumb mismatch at row {y}");
    }
    let plain = app.panes[0].rendered_plain_lines.join("\n");
    assert!(
        !plain.contains('┃') && !plain.contains('│'),
        "scrollbar glyphs must never enter copied/plain transcript lines"
    );
    assert_eq!(app.panes[0].preview_cache_width, pane.width as usize);
    let max_scroll = hit.max_scroll;
    let lane_bottom = hit.lane.y + hit.lane.height;

    // Top
    app.panes[0].detail_stick_bottom = false;
    app.panes[0].detail_offset = 0;
    test_draw(&mut term, &mut app);
    let hit_top = app.hits.chat_scrollbar_hits[0];
    assert_eq!(hit_top.thumb_top, hit_top.lane.y);
    let buf = term.backend().buffer();
    for y in hit_top.lane.y..hit_top.lane.y + hit_top.lane.height {
        let sym = buf[(hit_top.lane.x, y)].symbol();
        let in_thumb = y >= hit_top.thumb_top && y < hit_top.thumb_top + hit_top.thumb_len;
        assert_eq!(sym == "┃", in_thumb, "top thumb mismatch at row {y}");
    }

    // Middle
    app.panes[0].detail_offset = max_scroll / 2;
    test_draw(&mut term, &mut app);
    let hit_mid = app.hits.chat_scrollbar_hits[0];
    assert!(hit_mid.thumb_top > hit_mid.lane.y);
    assert!(
        hit_mid.thumb_top + hit_mid.thumb_len < hit_mid.lane.y + hit_mid.lane.height,
        "mid thumb must sit strictly inside the track"
    );

    // Bottom
    app.panes[0].detail_offset = max_scroll;
    app.panes[0].detail_stick_bottom = true;
    test_draw(&mut term, &mut app);
    let hit_bottom = app.hits.chat_scrollbar_hits[0];
    assert_eq!(hit_bottom.thumb_top + hit_bottom.thumb_len, lane_bottom);

    // Fit: no overflow means no scrollbar and no lane glyphs.
    let sk = "claude:demo-login".to_string();
    app.conversations.insert(
        sk,
        vec![data::ConversationMessage::text_only(
            "assistant",
            "short reply",
            None,
        )],
    );
    test_draw(&mut term, &mut app);
    assert!(app.hits.chat_scrollbar_hits.is_empty());
    let pane = app.hits.pane_rects[0];
    assert!(app.panes[0].preview_total_lines <= pane.height as usize);
    let buf = term.backend().buffer();
    for y in pane.y..pane.bottom() {
        let sym = buf[(pane.right() - 1, y)].symbol();
        assert!(
            sym != "┃" && sym != "│",
            "fit chat must not render scrollbar glyphs: {sym:?} at row {y}"
        );
    }
}

#[test]
fn chat_scrollbar_resizes_and_excludes_working_footer_and_terminal_views() {
    let mut app = test_long_chat_app();
    let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    test_draw(&mut term, &mut app);
    let old_hit = app.hits.chat_scrollbar_hits[0];
    let old_pane = app.hits.pane_rects[0];

    let mut small = Terminal::new(TestBackend::new(96, 24)).unwrap();
    test_draw(&mut small, &mut app);
    let pane = app.hits.pane_rects[0];
    let hit = app.hits.chat_scrollbar_hits[0];
    assert_eq!(hit.lane.x, pane.x + pane.width - 1);
    assert_eq!(hit.lane.y, pane.y);
    assert_eq!(hit.lane.height, pane.height);
    assert_ne!(
        (pane.x, pane.y, pane.width, pane.height),
        (old_pane.x, old_pane.y, old_pane.width, old_pane.height)
    );
    assert!(
        hit.max_scroll > old_hit.max_scroll,
        "narrower and shorter pane must reflow and grow scroll range"
    );
    let buf = small.backend().buffer();
    for y in hit.lane.y..hit.lane.y + hit.lane.height {
        let sym = buf[(hit.lane.x, y)].symbol();
        let in_thumb = y >= hit.thumb_top && y < hit.thumb_top + hit.thumb_len;
        assert_eq!(sym == "┃", in_thumb, "resized thumb mismatch at row {y}");
    }

    // Working footer uses 1 blank gap row in `content_rect` plus `comp_top_y` (above composer).
    app.panes[0].chat_sending = true;
    app.panes[0].chat_working_status = Some("Working…".into());
    test_draw(&mut small, &mut app);
    let pane = app.hits.pane_rects[0];
    let hit = app.hits.chat_scrollbar_hits[0];
    assert_eq!(hit.view_h, pane.height as usize - 1);
    assert_eq!(hit.lane.height, pane.height - 1);
    assert_eq!(hit.lane.y + hit.lane.height, pane.y + pane.height - 1);
    let buf = small.backend().buffer();
    for y in (pane.y + pane.height - 1)..=pane.bottom() {
        let sym = buf[(hit.lane.x, y)].symbol();
        assert!(
            sym != "┃" && sym != "│",
            "working gap / model row must not contain scrollbar glyphs: {sym:?} at row {y}"
        );
    }
    let composer = app.hits.chat_composer_rects[0].0;
    assert_eq!(composer.y, pane.bottom() + 1);
    assert!(!test_rects_overlap(composer, hit.lane));

    // Agent TUI (and the shared shell terminal path) never render the Chat scrollbar.
    app.panes[0].view_mode = data::PaneViewMode::Terminal;
    app.panes[0].chat_sending = false;
    app.panes[0].chat_working_status = None;
    test_draw(&mut small, &mut app);
    assert!(app.hits.chat_scrollbar_hits.is_empty());
    let pane = app.hits.pane_rects[0];
    let buf = small.backend().buffer();
    for y in pane.y..pane.bottom() {
        assert_ne!(
            buf[(pane.right() - 1, y)].symbol(),
            "┃",
            "terminal view must not render the Chat thumb"
        );
    }
}

#[test]
fn chat_scrollbar_mouse_drag_and_track_pages_without_selection() {
    let mut app = test_long_chat_app();
    app.panes[0].detail_stick_bottom = false;
    app.panes[0].detail_offset = 0;
    let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    test_draw(&mut term, &mut app);
    let hit = app.hits.chat_scrollbar_hits[0];
    assert!(hit.thumb_len >= 1);
    let grab_offset = (hit.thumb_len / 2).min(hit.thumb_len.saturating_sub(1));
    let grab_y = hit.thumb_top + grab_offset;
    let down_effects = app.update(test_mouse_action(
        MouseEventKind::Down(MouseButton::Left),
        hit.lane.x,
        grab_y,
    ));
    assert!(down_effects
        .iter()
        .all(|e| !matches!(e, Effect::CopyClipboard(_))));
    let drag = app
        .dragging_chat_scrollbar
        .expect("thumb drag must start on thumb hit");
    assert_eq!(drag.pane_idx, 0);
    assert_eq!(drag.grab_offset, grab_offset);
    assert_eq!(drag.max_scroll, hit.max_scroll);
    assert!(app.selection.is_none());
    assert!(app.mouse_down_in_pane.is_none());

    // Drag past the bottom endpoint clamps to max_scroll and re-engages stick-bottom.
    let bottom_y = hit.lane.y + hit.lane.height + 6;
    app.update(test_mouse_action(
        MouseEventKind::Drag(MouseButton::Left),
        hit.lane.x,
        bottom_y,
    ));
    assert_eq!(app.panes[0].detail_offset, hit.max_scroll);
    assert!(app.panes[0].detail_stick_bottom);
    app.update(test_mouse_action(
        MouseEventKind::Up(MouseButton::Left),
        hit.lane.x,
        bottom_y,
    ));
    assert!(app.dragging_chat_scrollbar.is_none());
    assert!(app.selection.is_none());
    test_draw(&mut term, &mut app);
    let hit_bottom = app.hits.chat_scrollbar_hits[0];
    assert_eq!(
        hit_bottom.thumb_top + hit_bottom.thumb_len,
        hit_bottom.lane.y + hit_bottom.lane.height
    );

    // Drag from the bottom thumb to above the top endpoint clamps to offset 0.
    let grab_y2 = hit_bottom.thumb_top;
    app.update(test_mouse_action(
        MouseEventKind::Down(MouseButton::Left),
        hit_bottom.lane.x,
        grab_y2,
    ));
    let drag2 = app
        .dragging_chat_scrollbar
        .expect("bottom thumb drag must start");
    assert_eq!(drag2.grab_offset, 0);
    let top_y = hit_bottom.lane.y.saturating_sub(4);
    app.update(test_mouse_action(
        MouseEventKind::Drag(MouseButton::Left),
        hit_bottom.lane.x,
        top_y,
    ));
    assert_eq!(app.panes[0].detail_offset, 0);
    assert!(!app.panes[0].detail_stick_bottom);
    let up_effects = app.update(test_mouse_action(
        MouseEventKind::Up(MouseButton::Left),
        hit_bottom.lane.x,
        top_y,
    ));
    assert!(app.dragging_chat_scrollbar.is_none());
    assert!(up_effects
        .iter()
        .all(|e| !matches!(e, Effect::CopyClipboard(_))));
    assert!(app.selection.is_none());
    test_draw(&mut term, &mut app);
    let hit_top = app.hits.chat_scrollbar_hits[0];
    assert_eq!(hit_top.thumb_top, hit_top.lane.y);

    // Track click below the thumb pages down; above the thumb pages back up.
    assert!(
        hit_top.thumb_len < hit_top.lane.height,
        "long chat must leave track outside the thumb"
    );
    let below_y = hit_top.thumb_top + hit_top.thumb_len;
    let page_effects = app.update(test_mouse_action(
        MouseEventKind::Down(MouseButton::Left),
        hit_top.lane.x,
        below_y,
    ));
    assert!(app.dragging_chat_scrollbar.is_none());
    assert!(app.selection.is_none());
    assert!(app.mouse_down_in_pane.is_none());
    assert!(page_effects
        .iter()
        .all(|e| !matches!(e, Effect::CopyClipboard(_))));
    let expected_down = hit_top.view_h.min(hit_top.max_scroll);
    assert_eq!(app.panes[0].detail_offset, expected_down);
    assert_eq!(
        app.panes[0].detail_stick_bottom,
        expected_down >= hit_top.max_scroll
    );
    app.update(test_mouse_action(
        MouseEventKind::Up(MouseButton::Left),
        hit_top.lane.x,
        below_y,
    ));
    assert!(app.selection.is_none());
    test_draw(&mut term, &mut app);
    let hit_mid = app.hits.chat_scrollbar_hits[0];
    assert!(hit_mid.thumb_top > hit_mid.lane.y);
    let above_y = hit_mid.lane.y;
    app.update(test_mouse_action(
        MouseEventKind::Down(MouseButton::Left),
        hit_mid.lane.x,
        above_y,
    ));
    assert_eq!(
        app.panes[0].detail_offset,
        expected_down.saturating_sub(hit_mid.view_h)
    );
    app.update(test_mouse_action(
        MouseEventKind::Up(MouseButton::Left),
        hit_mid.lane.x,
        above_y,
    ));

    // Wheel and keyboard scrolling keep working and preserve stick-bottom.
    app.panes[0].detail_stick_bottom = false;
    app.panes[0].detail_offset = 5;
    let pane = app.hits.pane_rects[0];
    app.update(test_mouse_action(
        MouseEventKind::ScrollUp,
        pane.x + 2,
        pane.y + 2,
    ));
    assert_eq!(app.panes[0].detail_offset, 2);
    app.update(test_mouse_action(
        MouseEventKind::ScrollDown,
        pane.x + 2,
        pane.y + 2,
    ));
    assert_eq!(app.panes[0].detail_offset, 5);
    app.panes[0].chat_focus = crate::app::state::ChatFocus::Transcript;
    app.update(key(KeyCode::End, KeyModifiers::NONE));
    assert!(app.panes[0].detail_stick_bottom);
    assert_eq!(app.panes[0].detail_offset, hit_mid.max_scroll);
    app.update(key(KeyCode::Home, KeyModifiers::NONE));
    assert!(!app.panes[0].detail_stick_bottom);
    assert_eq!(app.panes[0].detail_offset, 0);
}

#[test]
fn chat_model_chip_shares_working_row_above_composer_right_aligned() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut app = make_demo_app();
    app.lang = crate::core::i18n::UiLang::En;
    let key = app.panes[0].session_key.clone();
    app.open_single_pane(&key, false);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.base_focus = crate::app::state::BaseFocus::Pane(0);
    app.session_models.insert(
        key.clone(),
        crate::app::chat_features::SessionModelInfo {
            model: Some("Orchestrator (Neon)".into()),
            effort: None,
            catalog: None,
            switching: false,
        },
    );
    app.conversations.insert(
        key.clone(),
        (0..30)
            .map(|i| data::ConversationMessage::text_only("assistant", format!("Line {i}"), None))
            .collect(),
    );

    let mut term = Terminal::new(TestBackend::new(120, 28)).unwrap();

    // 1. Idle state: model chip sits on `composer.y - 1` flush right, absent from footer bar.
    test_draw(&mut term, &mut app);
    let comp = app.hits.chat_composer_rects[0].0;
    let model_hit = app.hits.pane_model_rects[0].0;
    let footer_y = 26u16;
    assert_eq!(model_hit.y, comp.y - 1);
    assert_eq!(model_hit.right(), comp.right());
    let buf = term.backend().buffer();
    let row_txt = |b: &ratatui::buffer::Buffer, y: u16| -> String {
        (0..120).map(|x| b[(x, y)].symbol()).collect()
    };
    assert!(row_txt(buf, model_hit.y).contains("◇ Orchestrator (Neon)"));
    assert!(!row_txt(buf, footer_y).contains('◇'));

    // 2. Working + scrolled up: Working (left) and ◇ Model (right) share `comp.y - 1`,
    //    `comp.y - 2` stays blank, and `[↓ Latest]` sits strictly above without overlapping.
    app.panes[0].chat_sending = true;
    app.panes[0].chat_working_status = Some("Working… (4s)".into());
    app.panes[0].detail_stick_bottom = false;
    app.panes[0].detail_offset = 0;
    test_draw(&mut term, &mut app);

    if let Ok(dir) = std::env::var("CORRAL_CHAT_TEST_FRAMES") {
        let svg = render_buffer_to_svg(term.backend().buffer(), 120, 28, &app.palette);
        std::fs::write(format!("{dir}/model-on-working-row.svg"), svg).unwrap();
    }

    let buf = term.backend().buffer();
    let comp = app.hits.chat_composer_rects[0].0;
    let model_hit = app.hits.pane_model_rects[0].0;
    let latest_hit = app.hits.chat_latest_rects[0].0;
    let shared_row = row_txt(buf, comp.y - 1);
    let gap_row = (comp.x..comp.right())
        .map(|x| buf[(x, comp.y - 2)].symbol())
        .collect::<String>();
    assert_eq!(model_hit.y, comp.y - 1);
    assert_eq!(model_hit.right(), comp.right());
    assert!(shared_row.contains("Working… (4s)"), "{shared_row:?}");
    assert!(
        shared_row.contains("◇ Orchestrator (Neon)"),
        "{shared_row:?}"
    );
    assert!(
        gap_row.trim().is_empty(),
        "expected blank gap row above Working: {gap_row:?}"
    );
    assert!(
        latest_hit.y < comp.y - 2,
        "Latest pill must sit above blank gap"
    );
    assert!(!test_rects_overlap(latest_hit, model_hit));
    assert!(!row_txt(buf, footer_y).contains('◇'));

    // 3. Clicking the model chip hitbox opens Modal::ModelPicker.
    app.update(test_mouse_action(
        MouseEventKind::Down(MouseButton::Left),
        model_hit.x + 1,
        model_hit.y,
    ));
    assert!(matches!(app.modals.last(), Some(Modal::ModelPicker { .. })));
}

#[test]
fn chat_question_panel_multi_question_flow_and_submit() {
    use corral_core::questions::{PendingPrompt, PendingPromptOption};

    let mut app = make_demo_app();
    app.is_demo = false;
    let sk = "antigravity:demo-q4";
    app.data.sessions.insert(
        sk.into(),
        data::SessionItem {
            key: sk.into(),
            runtime: "antigravity".into(),
            id: "demo-q4".into(),
            path: String::new(),
            cwd: "/tmp/corral".into(),
            project_label: "Corral".into(),
            title: "Boundary decisions".into(),
            mtime: 100.0,
            live: true,
            hosted_tmux_name: Some("corral-ag-q4".into()),
            loop_count: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            status_tag: String::new(),
            dot: data::AttentionDot::Waiting,
            needs_attention: true,
            completion_id: String::new(),
            terminal_error_retryable: None,
            event_time: None,
            question_token: None,
            delegated_run: None,
        },
    );
    app.conversations.insert(
        sk.into(),
        vec![
            data::ConversationMessage::text_only("user", "请帮我重构并补全提问回答功能", None),
            data::ConversationMessage::text_only("assistant", "请确认以下选项：", None),
        ],
    );
    app.open_single_pane(sk, true);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.panes[0].tmux_name = Some("corral-ag-q4".into());
    app.base_focus = app::state::BaseFocus::Pane(0);
    app.session_models.insert(
        sk.into(),
        crate::app::chat_features::SessionModelInfo {
            model: Some("Orchestrator (Neon)".into()),
            effort: None,
            ..Default::default()
        },
    );

    let prompts = vec![
        PendingPrompt {
            id: "call-4:0".into(),
            request_id: "call-4".into(),
            question_id: "0".into(),
            name: "ask_question".into(),
            prompt: "如何处理工作区里未提交的 Coco 改动？".into(),
            header: String::new(),
            detail: String::new(),
            options: vec![
                PendingPromptOption {
                    id: "0".into(),
                    label: "(Recommended) 保持原样，仅暂存本次改动".into(),
                    description: None,
                    value: None,
                },
                PendingPromptOption {
                    id: "1".into(),
                    label: "先跳过本次提交".into(),
                    description: None,
                    value: None,
                },
            ],
            multi_select: false,
            allow_custom: true,
            custom_needs_choice: false,
            is_secret: false,
            blocks_input: true,
        },
        PendingPrompt {
            id: "call-4:1".into(),
            request_id: "call-4".into(),
            question_id: "1".into(),
            name: "ask_question".into(),
            prompt: "需要同步哪些运行时？".into(),
            header: String::new(),
            detail: String::new(),
            options: vec![
                PendingPromptOption {
                    id: "0".into(),
                    label: "Claude Code".into(),
                    description: None,
                    value: None,
                },
                PendingPromptOption {
                    id: "1".into(),
                    label: "Antigravity".into(),
                    description: None,
                    value: None,
                },
                PendingPromptOption {
                    id: "2".into(),
                    label: "OpenCode".into(),
                    description: None,
                    value: None,
                },
            ],
            multi_select: true,
            allow_custom: true,
            custom_needs_choice: false,
            is_secret: false,
            blocks_input: true,
        },
        PendingPrompt {
            id: "call-4:2".into(),
            request_id: "call-4".into(),
            question_id: "2".into(),
            name: "ask_question".into(),
            prompt: "完成后是否立即构建并安装本机？".into(),
            header: String::new(),
            detail: String::new(),
            options: vec![
                PendingPromptOption {
                    id: "0".into(),
                    label: "立即安装".into(),
                    description: None,
                    value: None,
                },
                PendingPromptOption {
                    id: "1".into(),
                    label: "仅跑测试".into(),
                    description: None,
                    value: None,
                },
            ],
            multi_select: false,
            allow_custom: true,
            custom_needs_choice: false,
            is_secret: false,
            blocks_input: true,
        },
        PendingPrompt {
            id: "call-4:3".into(),
            request_id: "call-4".into(),
            question_id: "3".into(),
            name: "ask_question".into(),
            prompt: "有补充说明吗？".into(),
            header: String::new(),
            detail: String::new(),
            options: vec![PendingPromptOption {
                id: "0".into(),
                label: "无".into(),
                description: None,
                value: None,
            }],
            multi_select: false,
            allow_custom: true,
            custom_needs_choice: false,
            is_secret: false,
            blocks_input: true,
        },
    ];

    app.update(Action::SessionPromptsLoaded {
        key: sk.into(),
        prompts,
    });
    assert!(app.panes[0].question_panel.is_active());
    assert!(app.panes[0].question_panel.blocks_input());

    let mut term = Terminal::new(TestBackend::new(120, 32)).unwrap();
    test_draw(&mut term, &mut app);
    let model_hit = app.hits.pane_model_rects[0].0;
    let card_hit = app.hits.chat_question_card_rects[0].0;
    assert_eq!(
        card_hit.bottom(),
        model_hit.y,
        "card must dock above comp_top_y"
    );
    assert_eq!(app.hits.chat_question_step_rects.len(), 4);
    assert!(app.hits.chat_question_submit_rects.is_empty());

    let key_action = |code: crossterm::event::KeyCode| {
        Action::Key(crossterm::event::KeyEvent::new(
            code,
            crossterm::event::KeyModifiers::NONE,
        ))
    };

    // Select Q1 option 1 via digit key, advance via Tab.
    app.update(key_action(KeyCode::Char('1')));
    app.update(key_action(KeyCode::Tab));
    assert_eq!(app.panes[0].question_panel.active_idx, 1);

    // Multi-select Q2 options 1 and 3.
    app.update(key_action(KeyCode::Char('1')));
    app.update(key_action(KeyCode::Char('3')));
    test_draw(&mut term, &mut app);
    if let Ok(dir) = std::env::var("CORRAL_CHAT_TEST_FRAMES") {
        let svg = render_buffer_to_svg(term.backend().buffer(), 120, 32, &app.palette);
        std::fs::write(format!("{dir}/question-card-ag.svg"), svg).unwrap();
    }

    // Complete Q3 and Q4 custom write-in.
    app.update(key_action(KeyCode::Tab));
    app.update(key_action(KeyCode::Char('1')));
    app.update(key_action(KeyCode::Tab));
    let custom_rect = {
        test_draw(&mut term, &mut app);
        app.hits.chat_question_custom_rects[0].0
    };
    app.update(test_mouse_action(
        MouseEventKind::Down(MouseButton::Left),
        custom_rect.x + 1,
        custom_rect.y,
    ));
    assert!(app.panes[0].question_panel.editing_custom);
    for ch in "keep ".chars() {
        app.update(key_action(KeyCode::Char(ch)));
    }
    app.update(Action::Paste("clean\n".into()));
    assert_eq!(
        app.panes[0].question_panel.current_custom_text(),
        "keep clean "
    );
    assert!(app.chat_drafts.get(sk).is_none_or(|d| d.text.is_empty()));
    test_draw(&mut term, &mut app);
    assert_eq!(
        app.hits.chat_composer_cursor.map(|(_, y)| y),
        Some(custom_rect.y),
        "IME cursor must anchor inside custom write-in row"
    );
    assert!(app.panes[0].question_panel.can_submit());
    assert_eq!(app.hits.chat_question_submit_rects.len(), 1);

    // Click Submit -> emits Effect::AnswerChatQuestion with all 4 answers.
    let sub = app.hits.chat_question_submit_rects[0].0;
    let fx = app.update(test_mouse_action(
        MouseEventKind::Down(MouseButton::Left),
        sub.x + 1,
        sub.y,
    ));
    let answer_fx = fx.iter().find_map(|e| match e {
        Effect::AnswerChatQuestion {
            request_id,
            answers,
            ..
        } => Some((request_id.clone(), answers.clone())),
        _ => None,
    });
    let (req_id, answers) = answer_fx.expect("expected Effect::AnswerChatQuestion");
    assert_eq!(req_id, "call-4");
    assert_eq!(answers.len(), 4);
    assert_eq!(answers[0].selected, vec!["0"]);
    assert_eq!(answers[1].selected, vec!["0", "2"]);
    assert_eq!(answers[2].selected, vec!["0"]);
    assert_eq!(answers[3].text, "keep clean");

    // Backend delivery clears panel and sets toast.
    app.update(Action::ChatQuestionAnswered {
        key: sk.into(),
        request_id: "call-4".into(),
        status: "delivered".into(),
        detail: None,
    });
    assert!(!app.panes[0].question_panel.is_active());
    assert!(app.status_toast.is_some());
}

#[test]
fn chat_question_blocks_composer_send_with_quiet_notice() {
    use corral_core::questions::{PendingPrompt, PendingPromptOption};

    let mut app = make_demo_app();
    app.is_demo = false;
    let sk = "claude:demo-login";
    app.open_single_pane(sk, true);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.panes[0].tmux_name = Some("corral-cc-q".into());
    app.update(Action::SessionPromptsLoaded {
        key: sk.into(),
        prompts: vec![PendingPrompt {
            id: "tu_1".into(),
            request_id: "tu_1".into(),
            question_id: "0".into(),
            name: "AskUserQuestion".into(),
            prompt: "Deploy target?".into(),
            header: "Target".into(),
            detail: String::new(),
            options: vec![PendingPromptOption {
                id: "0".into(),
                label: "Staging".into(),
                description: None,
                value: None,
            }],
            multi_select: false,
            allow_custom: true,
            custom_needs_choice: false,
            is_secret: false,
            blocks_input: true,
        }],
    });
    app.panes[0].question_panel.collapsed = true;
    app.chat_drafts
        .entry(sk.into())
        .or_default()
        .insert_str("hi");

    let mut effects = Vec::new();
    app.send_chat_message(0, &mut effects);
    assert!(
        effects
            .iter()
            .all(|e| !matches!(e, Effect::SendChatMessage { .. })),
        "blocked question must prevent raw composer send"
    );
    assert!(!app.panes[0].question_panel.collapsed);
    assert_eq!(
        app.panes[0].question_panel.status_notice.as_deref(),
        Some(app.lang.chat_question_blocked_hint())
    );
}

#[test]
fn chat_question_non_answerable_runtime_shows_tui_hint() {
    use corral_core::questions::{PendingPrompt, PendingPromptOption};

    let mut app = make_demo_app();
    app.is_demo = false;
    let sk = "cursor:demo-ro";
    app.data.sessions.insert(
        sk.into(),
        data::SessionItem {
            key: sk.into(),
            runtime: "cursor".into(),
            id: "demo-ro".into(),
            path: String::new(),
            cwd: "/tmp/corral".into(),
            project_label: "Corral".into(),
            title: "Cursor prompt".into(),
            mtime: 100.0,
            live: true,
            hosted_tmux_name: Some("corral-cursor-ro".into()),
            loop_count: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            status_tag: String::new(),
            dot: data::AttentionDot::Waiting,
            needs_attention: true,
            completion_id: String::new(),
            terminal_error_retryable: None,
            event_time: None,
            question_token: None,
            delegated_run: None,
        },
    );
    app.open_single_pane(sk, true);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.update(Action::SessionPromptsLoaded {
        key: sk.into(),
        prompts: vec![PendingPrompt {
            id: "cur_1".into(),
            request_id: "cur_1".into(),
            question_id: "0".into(),
            name: "question".into(),
            prompt: "Choose branch?".into(),
            header: String::new(),
            detail: String::new(),
            options: vec![PendingPromptOption {
                id: "0".into(),
                label: "main".into(),
                description: None,
                value: None,
            }],
            multi_select: false,
            allow_custom: false,
            custom_needs_choice: false,
            is_secret: false,
            blocks_input: false,
        }],
    });
    let mut term = Terminal::new(TestBackend::new(110, 28)).unwrap();
    test_draw(&mut term, &mut app);
    let screen = term
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect::<String>();
    assert!(
        screen.contains(app.lang.chat_question_open_tui_hint()),
        "expected read-only TUI hint in {screen}"
    );
    assert!(app.hits.chat_question_submit_rects.is_empty());
    assert!(app.hits.chat_question_custom_rects.is_empty());
    app.panes[0].question_panel.select_option(0, "0");
    let mut effects = Vec::new();
    app.submit_chat_question(0, &mut effects);
    assert!(effects
        .iter()
        .all(|e| !matches!(e, Effect::AnswerChatQuestion { .. })));
}

#[test]
fn live_stream_events_update_chat_draft_reload_on_complete_and_clear() {
    let mut app = make_demo_app();
    let key = test_insert_empty_session(&mut app, "opencode", "ses_stream_test");
    app.open_single_pane(&key, false);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.pending_convs.clear();

    // 1. replace sets draft text and marks dirty
    let eff1 = app.update(Action::LiveStreamEvent {
        key: key.clone(),
        payload: serde_json::json!({
            "op": "replace",
            "stream_id": "s1",
            "rev": 1,
            "text": "Hello ",
            "complete": false
        }),
    });
    assert_eq!(app.panes[0].chat_streaming_text, "Hello ");
    assert!(app.dirty);
    assert!(eff1.is_empty());

    // 2. delta appends text; complete=true triggers LoadConversation
    let eff2 = app.update(Action::LiveStreamEvent {
        key: key.clone(),
        payload: serde_json::json!({
            "op": "delta",
            "stream_id": "s1",
            "rev": 2,
            "delta": "OpenCode!",
            "complete": true
        }),
    });
    assert_eq!(app.panes[0].chat_streaming_text, "Hello OpenCode!");
    assert!(
        eff2.iter()
            .any(|e| matches!(e, Effect::LoadConversation(s) if s.key == key)),
        "expected LoadConversation on complete=true, got {eff2:?}"
    );

    // 3. clear removes transient draft
    app.update(Action::LiveStreamEvent {
        key: key.clone(),
        payload: serde_json::json!({
            "op": "clear",
            "stream_id": "s1"
        }),
    });
    assert!(app.panes[0].chat_streaming_text.is_empty());

    // 4. Persisted reply suppresses duplicate streaming replace
    app.conversations.insert(
        key.clone(),
        vec![
            data::ConversationMessage::text_only("user", "hi", None),
            data::ConversationMessage::text_only("assistant", "Hello OpenCode!", None),
        ],
    );
    app.pending_convs.clear();
    let eff4 = app.update(Action::LiveStreamEvent {
        key: key.clone(),
        payload: serde_json::json!({
            "op": "replace",
            "stream_id": "s1",
            "rev": 3,
            "text": "Hello OpenCode!",
            "complete": false
        }),
    });
    assert!(app.panes[0].chat_streaming_text.is_empty());
    assert!(eff4.is_empty());

    // 5. Turn activity triggers LoadConversation for open chat pane
    let eff5 = app.update(Action::LiveStreamTurnActivity { key: key.clone() });
    assert!(
        eff5.iter()
            .any(|e| matches!(e, Effect::LoadConversation(s) if s.key == key)),
        "expected LoadConversation on LiveStreamTurnActivity, got {eff5:?}"
    );
}
