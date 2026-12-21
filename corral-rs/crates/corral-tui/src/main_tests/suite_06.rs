use super::*;

#[test]
fn chat_composer_completes_skills_and_files_as_plain_text() {
    use crate::app::chat_features::{detect_completion_trigger, CompletionKind};

    // Unit checks on trigger detection
    assert_eq!(
        detect_completion_trigger("/ux", 3),
        Some((CompletionKind::Skill, 0, 3, "ux".into()))
    );
    assert_eq!(
        detect_completion_trigger("check @src/ui", 13),
        Some((CompletionKind::File, 6, 13, "src/ui".into()))
    );
    assert_eq!(
        detect_completion_trigger("https://example.com/path", 24),
        None
    );
    assert_eq!(detect_completion_trigger("user@example.com", 16), None);

    // Full UI flow in demo Chat pane: type "/ux", verify popup, press Tab to accept
    let mut app = make_demo_app();
    app.lang = crate::core::i18n::UiLang::En;
    let key = app.panes[0].session_key.clone();
    app.base_focus = crate::app::state::BaseFocus::Pane(0);
    // Focus composer
    app.panes[0].chat_focus = crate::app::state::ChatFocus::Composer;

    for ch in ['/', 'u', 'x'] {
        let _ = app.update(Action::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        )));
    }
    let comp = app
        .composer_completion
        .as_ref()
        .expect("typing /ux should open completion popup");
    assert_eq!(comp.kind, CompletionKind::Skill);
    assert!(
        comp.items
            .iter()
            .any(|i| i.insert_text.trim() == "/ux-audit"),
        "demo skills should include /ux-audit: {:?}",
        comp.items
    );

    let mut term = Terminal::new(TestBackend::new(110, 28)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert!(
        !app.hits.chat_completion_rects.is_empty(),
        "completion popup should register clickable rows"
    );

    // Press Tab to accept /ux-audit
    let _ = app.update(Action::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
    assert!(
        app.composer_completion.is_none(),
        "Tab should dismiss popup"
    );
    assert_eq!(
        app.chat_drafts.get(&key).map(|d| d.text.as_str()),
        Some("/ux-audit ")
    );

    // Skill completion keeps the normal composer style.
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let buf = term.backend().buffer();
    let pal = app.palette;
    let skill = buf
        .content
        .windows(9)
        .find(|cells| cells.iter().map(|c| c.symbol()).collect::<String>() == "/ux-audit")
        .expect("completed skill visible");
    for cell in skill {
        assert_eq!((cell.fg, cell.bg), (pal.foreground, pal.background));
        assert!(!cell.modifier.contains(ratatui::style::Modifier::BOLD));
    }

    // Also test @ file completion
    for ch in ['@', 'p', 'a', 'n', 'e'] {
        let _ = app.update(Action::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        )));
    }
    let comp_file = app
        .composer_completion
        .as_ref()
        .expect("typing @pane should open file completion popup");
    assert_eq!(comp_file.kind, CompletionKind::File);
    assert!(
        comp_file
            .items
            .iter()
            .any(|i| i.insert_text.contains("pane.rs")),
        "demo files should match pane.rs: {:?}",
        comp_file.items
    );
}

pub(super) fn wheel_at(rect: ratatui::layout::Rect, up: bool) -> Action {
    Action::Mouse(MouseEvent {
        kind: if up {
            MouseEventKind::ScrollUp
        } else {
            MouseEventKind::ScrollDown
        },
        column: rect.x,
        row: rect.y,
        modifiers: KeyModifiers::NONE,
    })
}

#[test]
fn chat_completion_wheel_owns_popup_edges_and_clicks_the_scrolled_item() {
    for sigil in ['/', '@'] {
        let mut app = make_demo_app();
        app.base_focus = crate::app::state::BaseFocus::Pane(0);
        app.panes[0].chat_focus = crate::app::state::ChatFocus::Composer;
        let sk = app.panes[0].session_key.clone();
        app.update(key(KeyCode::Char(sigil), KeyModifiers::NONE));
        let comp = app.composer_completion.as_mut().unwrap();
        comp.items = (0..16)
            .map(|i| crate::app::chat_features::CompletionItem {
                name: format!("item{i}"),
                insert_text: format!("{sigil}item{i} "),
                detail: String::new(),
                badge: String::new(),
            })
            .collect();
        let mut term = Terminal::new(TestBackend::new(110, 28)).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let popup = app.hits.chat_completion_popup.unwrap().0;
        let offset = app.panes[0].detail_offset;
        for _ in 0..18 {
            app.update(wheel_at(popup, false));
        }
        assert_eq!(app.composer_completion.as_ref().unwrap().cursor, 15);
        let mut bottom = popup;
        bottom.y = popup.bottom() - 1;
        app.update(wheel_at(bottom, true));
        assert_eq!(app.composer_completion.as_ref().unwrap().cursor, 14);
        assert_eq!(app.panes[0].detail_offset, offset);
        assert_eq!(app.chat_drafts[&sk].text, sigil.to_string());
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let (r, _, i) = app.hits.chat_completion_rects[0];
        assert!(i > 0);
        app.update(Action::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x,
            row: r.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.chat_drafts[&sk].text, format!("{sigil}item{i} "));
        assert!(app.composer_completion.is_none());
    }
}

#[test]
fn wheel_navigates_short_modals_without_leaking_or_activating() {
    use crate::app::modal::{PluginRow, PluginRowKind};
    let plugin = PluginRow {
        kind: PluginRowKind::Installed,
        name: "fixture".into(),
        version: String::new(),
        description: String::new(),
        enabled: true,
        commands: vec![],
        status: String::new(),
        entrypoint: String::new(),
    };
    let tool = data::ToolCallItem {
        id: "1".into(),
        name: "read".into(),
        kind: "read".into(),
        summary: String::new(),
        detail: String::new(),
        status: "ok".into(),
        output: String::new(),
    };
    for modal in [
        Modal::Settings { cursor: 0 },
        Modal::LanguagePicker { cursor: 0 },
        Modal::AgentPicker { cursor: 0 },
        Modal::ProjectPicker {
            query: String::new(),
            cursor: 0,
        },
        Modal::NewPaneMenu { cursor: 0 },
        Modal::Plugins {
            rows: vec![plugin; 24],
            cursor: 0,
            pending_remove: None,
            status: String::new(),
        },
        Modal::ToolActivity {
            tools: vec![tool; 24],
            cursor: 0,
            selected_idx: None,
            detail_scroll: 0,
            max_detail_scroll: 0,
        },
    ] {
        let mut app = make_demo_app();
        app.push_modal(modal);
        let mut term = Terminal::new(TestBackend::new(105, 12)).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let rect = app.hits.modal_rect;
        let cursor = |app: &AppState| match app.top_modal().unwrap() {
            Modal::Settings { cursor }
            | Modal::LanguagePicker { cursor }
            | Modal::AgentPicker { cursor }
            | Modal::ProjectPicker { cursor, .. }
            | Modal::NewPaneMenu { cursor }
            | Modal::Plugins { cursor, .. }
            | Modal::ToolActivity {
                cursor,
                selected_idx: None,
                ..
            } => *cursor,
            other => panic!("Unexpected activation: {other:?}"),
        };
        for _ in 0..30 {
            assert!(app.update(wheel_at(rect, false)).is_empty());
        }
        let selected = cursor(&app);
        assert!(selected > 0, "{:?}", app.top_modal());
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        assert!(
            app.hits
                .modal_item_rects
                .iter()
                .any(|(r, i)| *i == selected && r.y < rect.bottom() - 1),
            "{}",
            app.top_modal().unwrap().name()
        );
        app.update(wheel_at(rect, true));
        assert_eq!(cursor(&app), selected - 1);
        assert_eq!(app.list_scroll_lines, 0);
    }
}

#[test]
fn new_session_wheel_follows_pointer_column() {
    let mut app = make_demo_app();
    app.open_new_session_modal();
    let mut term = Terminal::new(TestBackend::new(120, 32)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let [left, right] = app.hits.ns_columns;
    app.update(wheel_at(right, false));
    assert!(
        matches!(app.top_modal(),Some(Modal::NewSession(ns)) if ns.column==1 && ns.runtime_cursor==1 && ns.project_cursor==0)
    );
    app.update(wheel_at(left, false));
    assert!(
        matches!(app.top_modal(),Some(Modal::NewSession(ns)) if ns.column==0 && ns.runtime_cursor==1 && ns.project_cursor==1)
    );
}

#[test]
fn model_picker_scroll_clamps_effort_and_clicks_target_after_scroll() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let key = app.panes[0].session_key.clone();
    let models: Vec<corral_core::model_switch::ModelOption> = (0..14)
        .map(|i| corral_core::model_switch::ModelOption {
            id: format!("model-{i:02}"),
            label: format!("Model {i:02}"),
            efforts: if i == 11 {
                vec!["low".into()]
            } else {
                vec!["low".into(), "medium".into(), "high".into()]
            },
            ..Default::default()
        })
        .collect();
    app.push_modal(Modal::ModelPicker {
        session_key: key.clone(),
        runtime: "codex".into(),
        models,
        model_cursor: 0,
        effort_cursor: 2,
        current_model: Some("model-00".into()),
        current_effort: Some("high".into()),
    });

    let backend = TestBackend::new(110, 28);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    let title_row: String = (0..110)
        .map(|x| term.backend().buffer()[(x, app.hits.modal_rect.y)].symbol())
        .collect();
    assert!(
        title_row.contains("(1/14▼)"),
        "expected scroll badge (1/14▼), got: {title_row}"
    );

    let mx = app.hits.modal_rect.x + 4;
    let my = app.hits.modal_rect.y + 3;
    for _ in 0..11 {
        let _ = app.update(Action::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: mx,
            row: my,
            modifiers: KeyModifiers::NONE,
        }));
    }
    match app.modals.last() {
        Some(Modal::ModelPicker {
            model_cursor,
            effort_cursor,
            ..
        }) => {
            assert_eq!(*model_cursor, 11);
            assert_eq!(*effort_cursor, 0);
        }
        other => panic!("expected ModelPicker modal, got {other:?}"),
    }

    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let title_row_scrolled: String = (0..110)
        .map(|x| term.backend().buffer()[(x, app.hits.modal_rect.y)].symbol())
        .collect();
    assert!(
        title_row_scrolled.contains("(12/14▲▼)"),
        "expected scrolled badge (12/14▲▼), got: {title_row_scrolled}"
    );

    let _ = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: mx,
        row: my,
        modifiers: KeyModifiers::NONE,
    }));
    match app.modals.last() {
        Some(Modal::ModelPicker { model_cursor, .. }) => assert_eq!(*model_cursor, 10),
        other => panic!("expected ModelPicker modal, got {other:?}"),
    }

    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let target_rect = app
        .hits
        .modal_item_rects
        .iter()
        .find(|(_, idx)| *idx == 10)
        .map(|(r, _)| *r)
        .expect("model-10 should be visible after scrolling");
    let effects = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: target_rect.x + 2,
        row: target_rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(
        app.modals.is_empty(),
        "clicking model row should close modal"
    );
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::SwitchSessionModel { model: Some(m), width, height, .. }
                if m == "model-10" && *width >= 40 && *height >= 10
        )),
        "expected SwitchSessionModel for model-10 with pane dimensions, got: {effects:?}"
    );
}

#[test]
fn model_picker_effort_pill_click_and_switch_result_handling() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let key = app.panes[0].session_key.clone();
    app.panes[0].synced_size = Some((100, 30));
    let models = vec![
        corral_core::model_switch::ModelOption {
            id: "gpt-5.4".into(),
            label: "GPT-5.4".into(),
            efforts: vec!["low".into(), "medium".into(), "high".into()],
            ..Default::default()
        },
        corral_core::model_switch::ModelOption {
            id: "gpt-5.4-mini".into(),
            label: "GPT-5.4 Mini".into(),
            efforts: vec!["low".into()],
            ..Default::default()
        },
    ];
    app.push_modal(Modal::ModelPicker {
        session_key: key.clone(),
        runtime: "codex".into(),
        models,
        model_cursor: 0,
        effort_cursor: 0,
        current_model: Some("gpt-5.4".into()),
        current_effort: Some("low".into()),
    });

    let backend = TestBackend::new(110, 28);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    let high_rect = app
        .hits
        .model_effort_rects
        .iter()
        .find(|(_, idx)| *idx == 2)
        .map(|(r, _)| *r)
        .expect("effort pill 2 should be registered in model_effort_rects");
    assert_eq!(
        resolve_pointer_shape(&app, high_rect.x, high_rect.y),
        PointerShape::Pointer
    );
    let effects = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: high_rect.x,
        row: high_rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(
        effects.is_empty(),
        "clicking effort pill should not submit yet"
    );
    assert!(
        !app.modals.is_empty(),
        "clicking effort pill should keep modal open"
    );
    match app.modals.last() {
        Some(Modal::ModelPicker { effort_cursor, .. }) => assert_eq!(*effort_cursor, 2),
        other => panic!("expected ModelPicker, got {other:?}"),
    }

    let row1 = app
        .hits
        .modal_item_rects
        .iter()
        .find(|(_, idx)| *idx == 1)
        .map(|(r, _)| *r)
        .expect("model row 1 should be clickable");
    let effects = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: row1.x + 1,
        row: row1.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::SwitchSessionModel { model: Some(m), effort: Some(eff), .. }
                if m == "gpt-5.4-mini" && eff == "low"
        )),
        "expected SwitchSessionModel(gpt-5.4-mini, low), got: {effects:?}"
    );

    let _ = app.update(Action::SessionModelSwitched {
        key: key.clone(),
        model: Some("gpt-5.4-mini".into()),
        effort: Some("low".into()),
        catalog: None,
        error: None,
    });
    assert_eq!(
        app.session_models
            .get(&key)
            .and_then(|i| i.model.as_deref()),
        Some("gpt-5.4-mini")
    );
    assert!(app.panes[0].synced_size.is_none());

    if let Some(info) = app.session_models.get_mut(&key) {
        info.switching = true;
    }
    let _ = app.update(Action::SessionModelSwitched {
        key: key.clone(),
        model: None,
        effort: None,
        catalog: None,
        error: Some("boom".into()),
    });
    assert!(!app.session_models.get(&key).unwrap().switching);
    assert!(app
        .status_toast
        .as_deref()
        .is_some_and(|t| t.contains("boom")));
}

#[test]
fn chat_model_refreshes_on_mode_switch_conversation_reload_focus_and_picker_open() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let key = app.panes[0].session_key.clone();
    let sess = app.lookup_session(&key).unwrap().clone();
    app.panes[0].view_mode = data::PaneViewMode::Terminal;

    let mut effects = Vec::new();
    app.set_pane_view_mode(0, data::PaneViewMode::Chat, &mut effects);
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::LoadSessionModel { key: k, allow_blocking: false, .. } if k == &key
        )),
        "switching to Chat should emit LoadSessionModel: {effects:?}"
    );
    app.pending_session_models.clear();

    let effects = app.update(Action::ConversationLoaded {
        key: key.clone(),
        messages: vec![data::ConversationMessage {
            role: "assistant".into(),
            text: "hi".into(),
            timestamp: None,
            ..Default::default()
        }],
        stamp: SessionConvStamp::from_session(&sess),
        file_fp: 42,
    });
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::LoadSessionModel { key: k, allow_blocking: false, .. } if k == &key
        )),
        "ConversationLoaded should refresh Chat model: {effects:?}"
    );
    app.pending_session_models.clear();

    let effects = app.update(Action::FocusChanged(true));
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::LoadSessionModel { key: k, allow_blocking: false, .. } if k == &key
        )),
        "FocusChanged(true) should refresh open Chat models: {effects:?}"
    );
    app.pending_session_models.clear();

    let mut effects = Vec::new();
    app.open_model_picker_for_pane(0, &mut effects);
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::LoadSessionModel { key: k, allow_blocking: true, .. } if k == &key
        )),
        "open_model_picker_for_pane should emit blocking LoadSessionModel: {effects:?}"
    );
    assert!(matches!(app.modals.last(), Some(Modal::ModelPicker { .. })));
    let _ = app.update(Action::SessionModelLoaded {
        started: std::time::Instant::now(),
        key: key.clone(),
        model: Some("gpt-5.4".into()),
        effort: Some("high".into()),
        catalog: Some(serde_json::json!({
            "runtime": "codex",
            "supported": true,
            "models": [
                {
                    "id": "gpt-5.4",
                    "label": "GPT-5.4",
                    "efforts": ["low", "high"]
                }
            ],
            "source": "test",
            "stale": false,
            "refreshing": false
        })),
    });
    assert_eq!(
        app.session_models
            .get(&key)
            .and_then(|i| i.model.as_deref()),
        Some("gpt-5.4")
    );
    match app.modals.last() {
        Some(Modal::ModelPicker {
            models,
            current_model,
            current_effort,
            effort_cursor,
            ..
        }) => {
            assert_eq!(models.len(), 1);
            assert_eq!(current_model.as_deref(), Some("gpt-5.4"));
            assert_eq!(current_effort.as_deref(), Some("high"));
            assert_eq!(*effort_cursor, 1);
        }
        other => panic!("expected live-updated ModelPicker, got {other:?}"),
    }
}

#[test]
fn chat_mode_never_scrapes_vt_text_and_renders_structured_history() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let sk = "antigravity:demo-reasoning".to_string();
    app.data.sessions.insert(
        sk.clone(),
        data::SessionItem {
            key: sk.clone(),
            runtime: "antigravity".into(),
            id: "demo-reasoning".into(),
            path: String::new(),
            cwd: "/tmp/proj".into(),
            project_label: "proj".into(),
            title: "Check release".into(),
            mtime: data::now_epoch(),
            live: true,
            hosted_tmux_name: Some("corral-antigravity-leak".into()),
            loop_count: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            status_tag: String::new(),
            dot: data::AttentionDot::Working,
            needs_attention: true,
            delegated_run: None,
        },
    );
    app.data.order.insert(0, sk.clone());
    app.open_single_pane(&sk, false);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.panes[0].tmux_name = Some("corral-antigravity-leak".into());
    app.base_focus = crate::app::state::BaseFocus::Pane(0);

    // Type and send a prompt in Chat mode
    for ch in "我的corral这两天没有发布新版本？".chars() {
        app.update(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let send_effects = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(send_effects.iter().any(|e| matches!(
        e,
        Effect::SendChatMessage {
            attention_hint,
            ..
        } if attention_hint.as_deref() == Some("working")
    )));

    // Verify waiting attention hint routes through SendChatMessage for question answers.
    if let Some(s) = app.data.sessions.get_mut(&sk) {
        s.dot = data::AttentionDot::Waiting;
    }
    app.panes[0].chat_sending = false;
    app.panes[0].chat_working_status = None;
    for ch in "2".chars() {
        app.update(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let waiting_effects = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(waiting_effects.iter().any(|e| matches!(
        e,
        Effect::SendChatMessage {
            attention_hint,
            ..
        } if attention_hint.as_deref() == Some("waiting")
    )));
    if let Some(s) = app.data.sessions.get_mut(&sk) {
        s.dot = data::AttentionDot::Working;
    }
    app.panes[0].chat_optimistic_msgs.clear();
    app.panes[0].chat_sending = false;

    // Exact leaked Antigravity VT output: internal thinking block + exemption text.
    let leaked_snap = concat!(
        "我的corral这两天没有发布新版本？\n",
        "\n",
        "▸ Thought for 8s, 556 tokens\n",
        "Query involves a private local repository without external documentation. Exemption 1 applies since external s...\n",
        "◊ Working... (8s)\n",
        "────────────────────────────────────────\n",
        " > \n",
        "────────────────────────────────────────\n",
    );
    app.update(Action::LiveSnapshot {
        tmux_name: "corral-antigravity-leak".into(),
        raw_ansi: leaked_snap.into(),
        state: crate::infra::tmux::PaneState::default(),
        history_offset: 0,
        gen: 1,
    });
    assert!(
        app.panes[0].chat_streaming_text.is_empty(),
        "VT body lines must never enter chat_streaming_text"
    );
    assert_eq!(
        app.panes[0].chat_working_status.as_deref(),
        Some("Working... (8s)")
    );

    let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let screen1: String = term
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        !screen1.contains("Thought for") && !screen1.contains("Exemption 1"),
        "internal reasoning must NEVER render in Chat mode: {screen1}"
    );
    assert!(
        screen1.contains("Working... (8s)"),
        "working status pill should still render above composer"
    );

    // Persisted ConversationLoaded arrives -> renders clean structured assistant reply only.
    let final_msgs = vec![
        data::ConversationMessage::text_only(
            "user",
            "我的corral这两天没有发布新版本？",
            Some("10:15".into()),
        ),
        data::ConversationMessage::text_only(
            "assistant",
            "对，12 月 19–20 日没有发布新版本。",
            Some("10:16".into()),
        ),
    ];
    app.update(Action::ConversationLoaded {
        key: sk.clone(),
        messages: final_msgs,
        stamp: SessionConvStamp::default(),
        file_fp: 99,
    });
    assert!(app.panes[0].chat_streaming_text.is_empty());
    assert!(app.panes[0].chat_stream_anchor_prompt.is_none());

    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let screen2: String = term
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .filter(|s| !s.trim().is_empty())
        .collect();
    let expected_reply_compact = "对，12月19–20日没有发布新版本。";
    assert_eq!(
        screen2.matches(expected_reply_compact).count(),
        1,
        "persisted reply must appear exactly once"
    );
    assert!(!screen2.contains("Thoughtfor") && !screen2.contains("Exemption1"));
}

#[test]
fn chat_mode_ignores_vt_noise_across_all_six_runtimes() {
    for rt in ["antigravity", "pi", "claude", "codex", "cursor", "opencode"] {
        let mut app = make_demo_app();
        app.is_demo = false;
        let sk = format!("{rt}:noise-check");
        let tname = format!("corral-{rt}-noise");
        app.data.sessions.insert(
            sk.clone(),
            data::SessionItem {
                key: sk.clone(),
                runtime: rt.into(),
                id: "noise-check".into(),
                path: String::new(),
                cwd: "/tmp/proj".into(),
                project_label: "proj".into(),
                title: "Noise check".into(),
                mtime: data::now_epoch(),
                live: true,
                hosted_tmux_name: Some(tname.clone()),
                loop_count: None,
                first_user_msg: String::new(),
                last_user_msg: String::new(),
                last_agent_msg: String::new(),
                status_tag: String::new(),
                dot: data::AttentionDot::Working,
                needs_attention: true,
                delegated_run: None,
            },
        );
        app.data.order.insert(0, sk.clone());
        app.open_single_pane(&sk, false);
        app.panes[0].view_mode = data::PaneViewMode::Chat;
        app.panes[0].tmux_name = Some(tname.clone());
        app.panes[0].chat_sending = true;

        let raw = concat!(
            "❯ prompt\n",
            "▸ Thought for 3s\n",
            "∴ Thinking...\n",
            "⏺ UnrecognizedPlugin secret payload\n",
            "  ⎿  raw stdout leak\n",
            "✻ Worked for 2s\n",
            "────────────────────────────────────────\n",
            "ctx 45% │ internal chrome\n",
        );
        let eff = app.update(Action::LiveSnapshot {
            tmux_name: tname,
            raw_ansi: raw.into(),
            state: crate::infra::tmux::PaneState::default(),
            history_offset: 0,
            gen: 1,
        });
        assert!(
            app.panes[0].chat_streaming_text.is_empty(),
            "{rt}: VT noise leaked into chat_streaming_text"
        );
        assert!(
            !app.panes[0].chat_sending,
            "{rt}: turn_completed footer should clear chat_sending"
        );
        assert!(
            eff.iter()
                .any(|e| matches!(e, Effect::CheckConversationFreshness)),
            "{rt}: turn_completed footer should trigger CheckConversationFreshness"
        );
    }
}

#[test]
fn chat_matching_a_previous_prompt_requires_a_new_echo() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let sk = "cursor:demo-csv";
    app.open_single_pane(sk, true);
    let prompt = data::ConversationMessage::text_only("user", "again", None);
    let mut messages = vec![
        prompt.clone(),
        data::ConversationMessage::text_only("assistant", "ok", None),
    ];
    app.conversations.insert(sk.into(), messages.clone());
    app.panes[0].chat_optimistic_msgs.push(prompt.clone());
    for pending in [true, false] {
        app.update(Action::ConversationLoaded {
            key: sk.into(),
            messages: messages.clone(),
            stamp: SessionConvStamp::default(),
            file_fp: 0,
        });
        assert_eq!(
            app.panes[0].chat_optimistic_msgs.len(),
            usize::from(pending)
        );
        messages.push(prompt.clone());
    }
    assert!(crate::app::chat_stream::current_reply(&app.conversations[sk]).is_none());
}

#[test]
fn chat_refresh_notices_same_length_edits_and_tool_completion() {
    let mut msgs = vec![data::ConversationMessage::text_only(
        "assistant",
        "one",
        None,
    )];
    let before = chat_tail_signature(&msgs);
    msgs[0].text = "two".into();
    assert_ne!(before, chat_tail_signature(&msgs));
    msgs[0].tools.push(data::ToolCallItem {
        id: "1".into(),
        name: "read".into(),
        kind: "read".into(),
        summary: String::new(),
        detail: String::new(),
        status: "running".into(),
        output: String::new(),
    });
    let running = chat_tail_signature(&msgs);
    msgs[0].tools[0].status = "ok".into();
    assert_ne!(running, chat_tail_signature(&msgs));
}

#[test]
fn working_metrics_stay_visible_across_spinner_frames_and_clear_on_completion() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let sk = "pi:demo-bench";
    app.open_single_pane(sk, false);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.panes[0].tmux_name = Some("pi-metrics".into());
    let session = app.data.sessions.get_mut(sk).unwrap();
    session.live = true;
    session.hosted_tmux_name = Some("pi-metrics".into());
    session.dot = data::AttentionDot::Working;
    app.palette = Palette::light();
    let mut term = Terminal::new(TestBackend::new(110, 24)).unwrap();
    let first = "Working… (3m 44s · ↓ 5.9k tokens)";
    let next = "Working… (3m 45s · ↓ 6.0k tokens)";
    for (i, (line, expected)) in [
        ("◊ Working… (3m 44s · ↓ 5.9k tokens)", Some(first)),
        ("⟠ Working… (3m 44s · ↓ 5.9k tokens)", Some(first)),
        ("", Some(first)),
        ("● Working…", Some(first)),
        ("● Working… (3m 45s ·", Some(first)),
        ("⟠ Working… (3m 45s · ↓ 6.0k tokens)", Some(next)),
        ("✻ Worked for 3m 45s", None),
    ]
    .into_iter()
    .enumerate()
    {
        app.update(Action::LiveSnapshot {
            tmux_name: "pi-metrics".into(),
            raw_ansi: format!("prompt\n{line}\n──────────────────────────\n❯ \n"),
            state: crate::infra::tmux::PaneState::default(),
            history_offset: 0,
            gen: (i + 1) as u64,
        });
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let r = app.hits.chat_composer_rects[0].0;
        let row = (r.x..r.right())
            .map(|x| buf[(x, r.y - 1)].symbol())
            .collect::<String>();
        if let Ok(dir) = std::env::var("CORRAL_CHAT_TEST_FRAMES") {
            std::fs::write(
                format!("{dir}/metrics-{i}.svg"),
                render_buffer_to_svg(buf, 110, 24, &app.palette),
            )
            .unwrap();
        }
        assert_eq!(
            app.panes[0].chat_working_status.as_deref(),
            expected,
            "frame {i}: {row}"
        );
        if let Some(value) = expected {
            assert!(row.contains(value), "frame {i}: {row}");
        } else {
            assert!(!row.contains("Working"), "ended: {row}");
        }
    }
}

#[test]
fn pi_chat_uses_structured_history_without_vt_body_or_tool_leakage() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let sk = "pi:demo-bench";
    app.open_single_pane(sk, false);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.panes[0].tmux_name = Some("pi-essay".into());
    let session = app.data.sessions.get_mut(sk).unwrap();
    session.live = true;
    session.hosted_tmux_name = Some("pi-essay".into());
    session.dot = data::AttentionDot::Working;
    let prompt = "写一篇千字小作文";
    let user = data::ConversationMessage::text_only("user", prompt, None);
    app.conversations.insert(sk.into(), vec![user.clone()]);
    let mut term = Terminal::new(TestBackend::new(144, 32)).unwrap();
    app.palette = Palette::light();
    let mut snapshot = |app: &mut AppState, gen, body: &str| {
        app.update(Action::LiveSnapshot {
            tmux_name: "pi-essay".into(),
            raw_ansi: format!("{body}\n ⬨ Working… (12s · ↓ 1.2k tokens)\n──────────────────────\n\n──────────────────────\n"),
            state: crate::infra::tmux::PaneState::default(),
            history_offset: 0,
            gen,
        });
        term.draw(|f| {
            ui::render(f, app);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let mut screen = String::new();
        for y in 0..32 {
            let mut x = 0;
            while x < 144 {
                let glyph = buf[(x, y)].symbol();
                screen.push_str(glyph);
                x += unicode_width::UnicodeWidthStr::width(glyph).max(1) as u16;
            }
            screen.push('\n');
        }
        screen
    };
    let raw_vt = format!(
        " {prompt}\n ∴ Thought for 4s\n⏺ UnrecognizedPlugin\n   private payload\n  ⎿  secret output"
    );
    let screen = snapshot(&mut app, 1, &raw_vt);
    assert!(app.panes[0].chat_streaming_text.is_empty());
    assert!(!screen.contains("Thought for"));
    assert!(!screen.contains("private payload") && !screen.contains("secret output"));
    assert!(screen.contains("Working… (12s · ↓ 1.2k tokens)"));

    let reply =
        "# 雨后的花园\n\n雨是在午后停的。\n\n屋檐下的水还连成一串，落在青石板上。\n\n我推开了门。";
    app.update(Action::ConversationLoaded {
        key: sk.into(),
        messages: vec![
            user,
            data::ConversationMessage::text_only("assistant", reply, None),
        ],
        stamp: SessionConvStamp::default(),
        file_fp: 42,
    });
    app.data.sessions.get_mut(sk).unwrap().dot = data::AttentionDot::Working;
    let screen = snapshot(&mut app, 2, &raw_vt);
    assert_eq!(screen.matches("雨后的花园").count(), 1);
    assert!(app.panes[0].chat_streaming_text.is_empty());
}
