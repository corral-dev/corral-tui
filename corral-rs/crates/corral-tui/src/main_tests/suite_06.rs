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
                action: None,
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
        model_filter: String::new(),
        model_cursor: 0,
        effort_cursor: 2,
        column: 0,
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
        .map(|x| term.backend().buffer()[(x, app.hits.modal_rect.y + 1)].symbol())
        .collect();
    assert!(
        title_row.contains("(1/14▼)"),
        "expected scroll badge (1/14▼), got: {title_row}"
    );

    let left_col = app.hits.model_picker_columns[0];
    let mx = left_col.x + 2;
    let my = left_col.y + 2;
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
        .map(|x| term.backend().buffer()[(x, app.hits.modal_rect.y + 1)].symbol())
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
        .model_picker_model_rects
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
        effects.is_empty(),
        "clicking left-column model with efforts should not submit yet"
    );
    match app.modals.last() {
        Some(Modal::ModelPicker {
            model_cursor,
            column,
            ..
        }) => {
            assert_eq!(*model_cursor, 10);
            assert_eq!(*column, 1);
        }
        other => panic!("expected ModelPicker modal open on right column, got {other:?}"),
    }

    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let eff_rect = app
        .hits
        .model_effort_rects
        .iter()
        .find(|(_, idx)| *idx == 1)
        .map(|(r, _)| *r)
        .expect("effort row 1 should be visible in right column");
    let effects = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: eff_rect.x + 2,
        row: eff_rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(
        app.modals.is_empty(),
        "clicking right-column effort row should close modal"
    );
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::SwitchSessionModel { model: Some(m), effort: Some(eff), width, height, .. }
                if m == "model-10" && eff == "medium" && *width >= 40 && *height >= 10
        )),
        "expected SwitchSessionModel for model-10/medium with pane dimensions, got: {effects:?}"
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
        models: models.clone(),
        model_filter: String::new(),
        model_cursor: 0,
        effort_cursor: 0,
        column: 0,
        current_model: Some("gpt-5.4".into()),
        current_effort: Some("low".into()),
    });

    let backend = TestBackend::new(110, 28);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    // Clicking high effort directly on the current model commits in 1 click.
    let high_rect = app
        .hits
        .model_effort_rects
        .iter()
        .find(|(_, idx)| *idx == 2)
        .map(|(r, _)| *r)
        .expect("effort row 2 should be registered in model_effort_rects");
    assert_eq!(
        resolve_pointer_shape(&app, high_rect.x + 1, high_rect.y),
        PointerShape::Pointer
    );
    let one_click_effects = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: high_rect.x + 1,
        row: high_rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(
        app.modals.is_empty(),
        "clicking right-column effort should immediately commit and close modal"
    );
    assert!(
        one_click_effects.iter().any(|e| matches!(
            e,
            Effect::SwitchSessionModel { model: Some(m), effort: Some(eff), .. }
                if m == "gpt-5.4" && eff == "high"
        )),
        "expected SwitchSessionModel(gpt-5.4, high), got: {one_click_effects:?}"
    );

    // Re-open picker: clicking model row 1 selects it & advances to right column without closing.
    app.push_modal(Modal::ModelPicker {
        session_key: key.clone(),
        runtime: "codex".into(),
        models,
        model_filter: String::new(),
        model_cursor: 0,
        effort_cursor: 0,
        column: 0,
        current_model: Some("gpt-5.4".into()),
        current_effort: Some("low".into()),
    });
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    let row1 = app
        .hits
        .model_picker_model_rects
        .iter()
        .find(|(_, idx)| *idx == 1)
        .map(|(r, _)| *r)
        .expect("model row 1 should be clickable");
    assert_eq!(
        resolve_pointer_shape(&app, row1.x + 1, row1.y),
        PointerShape::Pointer
    );
    let effects = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: row1.x + 1,
        row: row1.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(
        effects.is_empty(),
        "clicking left-column model with efforts should not submit yet"
    );
    match app.modals.last() {
        Some(Modal::ModelPicker {
            model_cursor,
            column,
            effort_cursor,
            ..
        }) => {
            assert_eq!(*model_cursor, 1);
            assert_eq!(*column, 1);
            assert_eq!(*effort_cursor, 0);
        }
        other => panic!("expected ModelPicker on column 1, got {other:?}"),
    }

    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let low_rect = app
        .hits
        .model_effort_rects
        .iter()
        .find(|(_, idx)| *idx == 0)
        .map(|(r, _)| *r)
        .expect("effort row 0 (low) should be visible for gpt-5.4-mini");
    let effects = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: low_rect.x + 1,
        row: low_rect.y,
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

    // Optimistic display invariant: while a switch is in flight (`switching == true`),
    // `format_badge` must render the selected model immediately and never show "switching…".
    let optimistic = crate::app::chat_features::SessionModelInfo {
        model: Some("gpt-5.4-mini".into()),
        effort: Some("high".into()),
        catalog: None,
        switching: true,
    };
    let badge = optimistic.format_badge(false).unwrap_or_default();
    assert!(
        !badge.contains("switching"),
        "badge must not show synthetic switching placeholder, got: {badge}"
    );
    assert!(
        badge.contains("5.4") && badge.contains("High"),
        "expected optimistic model + effort badge, got: {badge}"
    );
}

#[test]
fn model_picker_two_column_highlights_filter_wheel_and_zero_effort_apply() {
    use corral_core::model_switch::ModelOption;

    // 1. Dark & Light dual-column active/passive highlights (mirrors NewSession)
    for dark in [true, false] {
        let mut app = make_demo_app();
        app.palette = if dark {
            Palette::dark()
        } else {
            Palette::light()
        };
        let pal = app.palette;
        let key = app.panes[0].session_key.clone();
        app.push_modal(Modal::ModelPicker {
            session_key: key,
            runtime: "codex".into(),
            models: vec![
                ModelOption {
                    id: "model-alpha".into(),
                    label: "Model Alpha".into(),
                    efforts: vec!["low".into(), "medium".into(), "high".into()],
                    ..Default::default()
                },
                ModelOption {
                    id: "model-beta".into(),
                    label: "Model Beta".into(),
                    efforts: vec![
                        "off".into(),
                        "minimal".into(),
                        "low".into(),
                        "medium".into(),
                        "high".into(),
                    ],
                    ..Default::default()
                },
            ],
            model_filter: String::new(),
            model_cursor: 0,
            effort_cursor: 1, // "medium"
            column: 0,
            current_model: Some("model-alpha".into()),
            current_effort: Some("medium".into()),
        });

        let mut term = Terminal::new(TestBackend::new(110, 28)).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();

        let (m0, _) = app.hits.model_picker_model_rects[0];
        let (e1, _) = app.hits.model_effort_rects[1];
        {
            let buf = term.backend().buffer();
            assert_eq!(buf[(m0.x, m0.y)].symbol(), "▎");
            assert_eq!(buf[(m0.x + 2, m0.y)].bg, pal.selection_bg);
            assert_eq!(buf[(e1.x + 1, e1.y)].symbol(), "✓");
            assert_eq!(buf[(e1.x + 3, e1.y)].bg, pal.split_active);
        }

        // Pressing Down preserves semantic effort "medium" (idx 1 -> idx 3 in model-beta)
        let _ = app.update(Action::Key(KeyEvent::new(
            KeyCode::Down,
            KeyModifiers::NONE,
        )));
        match app.modals.last() {
            Some(Modal::ModelPicker {
                model_cursor,
                effort_cursor,
                ..
            }) => {
                assert_eq!(*model_cursor, 1);
                assert_eq!(
                    *effort_cursor, 3,
                    "medium should map semantically to idx 3 in model-beta"
                );
            }
            other => panic!("expected ModelPicker, got {other:?}"),
        }

        // Pressing Right moves focus to right column while keeping left model passively highlighted
        let _ = app.update(Action::Key(KeyEvent::new(
            KeyCode::Right,
            KeyModifiers::NONE,
        )));
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let (m1, _) = app.hits.model_picker_model_rects[1];
        let (e3, _) = app.hits.model_effort_rects[3];
        {
            let buf = term.backend().buffer();
            assert_eq!(buf[(m1.x, m1.y)].symbol(), "✓");
            assert_eq!(buf[(m1.x + 2, m1.y)].bg, pal.split_active);
            assert_eq!(buf[(e3.x + 1, e3.y)].symbol(), "▎");
            assert_eq!(buf[(e3.x + 3, e3.y)].bg, pal.selection_bg);
        }
    }

    // 2. Filter typing + Esc clears filter before closing modal
    let mut app = make_demo_app();
    app.is_demo = false;
    let key = app.panes[0].session_key.clone();
    let models = vec![
        ModelOption {
            id: "alpha-1".into(),
            label: "Alpha One".into(),
            efforts: vec!["low".into(), "high".into()],
            ..Default::default()
        },
        ModelOption {
            id: "beta-2".into(),
            label: "Beta Two".into(),
            efforts: vec!["low".into(), "high".into()],
            ..Default::default()
        },
        ModelOption {
            id: "bare-3".into(),
            label: "Bare Three".into(),
            efforts: vec![],
            ..Default::default()
        },
    ];
    app.push_modal(Modal::ModelPicker {
        session_key: key.clone(),
        runtime: "codex".into(),
        models: models.clone(),
        model_filter: String::new(),
        model_cursor: 0,
        effort_cursor: 0,
        column: 0,
        current_model: Some("alpha-1".into()),
        current_effort: Some("low".into()),
    });
    for ch in "beta".chars() {
        let _ = app.update(Action::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        )));
    }
    match app.modals.last() {
        Some(Modal::ModelPicker {
            model_filter,
            models,
            model_cursor,
            ..
        }) => {
            assert_eq!(model_filter, "beta");
            assert_eq!(
                crate::app::state::filtered_model_indices(models, model_filter),
                vec![1]
            );
            assert_eq!(*model_cursor, 0);
        }
        other => panic!("expected filtered ModelPicker, got {other:?}"),
    }
    // First Esc clears filter and preserves highlighted model (index 1 -> beta-2)
    let _ = app.update(Action::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    match app.modals.last() {
        Some(Modal::ModelPicker {
            model_filter,
            model_cursor,
            ..
        }) => {
            assert!(model_filter.is_empty());
            assert_eq!(*model_cursor, 1);
        }
        other => panic!("expected cleared-filter ModelPicker, got {other:?}"),
    }

    // 3. Wheel over right/left column switches active column and scrolls hovered column
    let mut term = Terminal::new(TestBackend::new(110, 28)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let [left, right] = app.hits.model_picker_columns;
    let _ = app.update(wheel_at(right, false));
    assert!(matches!(
        app.top_modal(),
        Some(Modal::ModelPicker {
            column: 1,
            model_cursor: 1,
            effort_cursor: 1,
            ..
        })
    ));
    let _ = app.update(wheel_at(left, false));
    assert!(matches!(
        app.top_modal(),
        Some(Modal::ModelPicker {
            column: 0,
            model_cursor: 2,
            ..
        })
    ));

    // 4. Zero-effort model applies immediately on Enter and on left-column click
    let enter_effects = app.update(Action::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert!(app.modals.is_empty());
    assert!(enter_effects.iter().any(|e| matches!(
        e,
        Effect::SwitchSessionModel { model: Some(m), effort: None, .. } if m == "bare-3"
    )));

    app.push_modal(Modal::ModelPicker {
        session_key: key,
        runtime: "codex".into(),
        models,
        model_filter: String::new(),
        model_cursor: 0,
        effort_cursor: 0,
        column: 0,
        current_model: Some("alpha-1".into()),
        current_effort: Some("low".into()),
    });
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let (bare_rect, _) = app
        .hits
        .model_picker_model_rects
        .iter()
        .copied()
        .find(|(_, idx)| *idx == 2)
        .expect("bare-3 row should be visible");
    let click_effects = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: bare_rect.x + 2,
        row: bare_rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.modals.is_empty());
    assert!(click_effects.iter().any(|e| matches!(
        e,
        Effect::SwitchSessionModel { model: Some(m), effort: None, .. } if m == "bare-3"
    )));
}

#[test]
fn model_picker_layout_preserves_divider_and_dumps_previews() {
    use corral_core::model_switch::ModelOption;

    let long_models = vec![
        ModelOption {
            id: "subswap-opencode-go/deepseek-v4.1-flash".into(),
            label: "DeepSeek V4.1 Flash".into(),
            efforts: vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into(),
                "max".into(),
            ],
            ..Default::default()
        },
        ModelOption {
            id: "claude-opus-4-6".into(),
            label: "Opus 4.6".into(),
            efforts: vec!["low".into(), "medium".into(), "high".into(), "max".into()],
            ..Default::default()
        },
        ModelOption {
            id: "gemini-4-neon".into(),
            label: "Gemini 4 Neon".into(),
            efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            ..Default::default()
        },
        ModelOption {
            id: "gpt-6.3-astra-preview-ultra-long-identifier".into(),
            label: "GPT-6.3 Astra".into(),
            efforts: vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into(),
                "max".into(),
                "ultra".into(),
                "persistent".into(),
            ],
            ..Default::default()
        },
        ModelOption {
            id: "local-fast-no-effort".into(),
            label: "Local Fast".into(),
            efforts: vec![],
            ..Default::default()
        },
    ];

    let out_dir = std::env::var("CORRAL_MODEL_PICKER_PREVIEW_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from);
    if let Some(ref d) = out_dir {
        std::fs::create_dir_all(d).unwrap();
    }

    for (theme_name, pal) in [("dark", Palette::dark()), ("light", Palette::light())] {
        for (col_name, col) in [("col0", 0u8), ("col1", 1u8)] {
            let mut app = make_demo_app();
            app.palette = pal;
            app.open_single_pane("claude:demo-login", false);
            app.panes[0].view_mode = data::PaneViewMode::Chat;
            app.push_modal(Modal::ModelPicker {
                session_key: app.panes[0].session_key.clone(),
                runtime: "claude".into(),
                models: long_models.clone(),
                model_filter: String::new(),
                model_cursor: 0,
                effort_cursor: 2,
                column: col,
                current_model: Some("claude-opus-4-6".into()),
                current_effort: Some("high".into()),
            });
            let mut term = Terminal::new(TestBackend::new(120, 32)).unwrap();
            term.draw(|f| {
                ui::render(f, &mut app);
            })
            .unwrap();
            let [left, right] = app.hits.model_picker_columns;
            assert_eq!(left.right(), right.x);
            let buf = term.backend().buffer();
            for row in right.y..right.bottom() {
                assert_eq!(
                    buf[(right.x, row)].symbol(),
                    "│",
                    "divider broken at row {row} ({theme_name}/{col_name})"
                );
            }
            if let Some(ref d) = out_dir {
                let svg = render_buffer_to_svg(buf, 120, 32, &app.palette);
                std::fs::write(
                    d.join(format!("model_picker_{theme_name}_{col_name}.svg")),
                    svg,
                )
                .unwrap();
            }
        }
        if let Some(ref d) = out_dir {
            let mut ns_app = make_demo_app();
            ns_app.palette = pal;
            ns_app.open_single_pane("claude:demo-login", false);
            ns_app.panes[0].view_mode = data::PaneViewMode::Chat;
            ns_app.open_new_session_modal();
            let mut term = Terminal::new(TestBackend::new(120, 32)).unwrap();
            term.draw(|f| {
                ui::render(f, &mut ns_app);
            })
            .unwrap();
            let svg = render_buffer_to_svg(term.backend().buffer(), 120, 32, &ns_app.palette);
            std::fs::write(d.join(format!("new_session_{theme_name}.svg")), svg).unwrap();
        }
    }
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
fn idle_model_retry_recovers_after_empty_response_and_stops_on_delayed_evidence() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let key = app.panes[0].session_key.clone();
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.session_models.clear();
    app.pending_session_models.clear();
    let catalog = serde_json::json!({
        "runtime": "claude",
        "current_model": null,
        "current_effort": null,
        "can_switch_model": true,
        "can_switch_effort": true,
        "models": [
            {
                "id": "claude-opus-4-6",
                "label": "Opus 4.6",
                "efforts": ["low", "high"]
            }
        ]
    });

    // Initial after-draw missing fast path still runs once.
    let fast = app.collect_missing_model_effects();
    assert_eq!(
        fast.len(),
        1,
        "missing Chat model should fast-path once: {fast:?}"
    );
    assert!(app.collect_missing_model_effects().is_empty());
    assert!(app.pending_session_models.contains(&key));

    // Empty result with a catalog must remain unresolved.
    app.update(Action::SessionModelLoaded {
        started: std::time::Instant::now(),
        key: key.clone(),
        model: None,
        effort: None,
        catalog: Some(catalog.clone()),
    });
    assert!(app
        .session_models
        .get(&key)
        .is_some_and(|info| info.model.is_none() && info.catalog.is_some()));
    assert!(app.collect_missing_model_effects().is_empty());

    // Idle tick retries non-blocking; pending prevents duplicate requests.
    let retry = app.collect_unresolved_model_effects();
    assert_eq!(
        retry.len(),
        1,
        "blank cached model should trigger retry: {retry:?}"
    );
    assert!(retry.iter().all(|e| matches!(
        e,
        Effect::LoadSessionModel { key: k, allow_blocking: false, .. } if k == &key
    )));
    assert!(app.collect_unresolved_model_effects().is_empty());
    assert!(app.pending_session_models.contains(&key));

    // Identical empty result clears pending without forcing a redraw loop.
    app.dirty = false;
    app.update(Action::SessionModelLoaded {
        started: std::time::Instant::now(),
        key: key.clone(),
        model: None,
        effort: None,
        catalog: Some(catalog.clone()),
    });
    assert!(!app.dirty, "repeated empty result must not dirty redraw");
    assert!(!app.pending_session_models.contains(&key));

    // Next idle tick retries again; delayed real session evidence resolves it.
    let retry_again = app.collect_unresolved_model_effects();
    assert_eq!(
        retry_again.len(),
        1,
        "unresolved Chat model should retry after idle: {retry_again:?}"
    );
    app.update(Action::SessionModelLoaded {
        started: std::time::Instant::now(),
        key: key.clone(),
        model: Some("claude-opus-4-6".into()),
        effort: Some("high".into()),
        catalog: Some(catalog),
    });
    assert_eq!(
        app.session_models
            .get(&key)
            .and_then(|info| info.model.as_deref()),
        Some("claude-opus-4-6")
    );
    assert!(app.collect_unresolved_model_effects().is_empty());
    assert!(!app.pending_session_models.contains(&key));

    // A blank cached model is also unresolved even when a catalog exists.
    if let Some(info) = app.session_models.get_mut(&key) {
        info.model = Some("   ".into());
    }
    let blank_retry = app.collect_unresolved_model_effects();
    assert_eq!(
        blank_retry.len(),
        1,
        "blank cached model should retry even with catalog: {blank_retry:?}"
    );
}

#[test]
fn idle_model_retry_deduplicates_and_skips_pending_switching_nonchat_closed_and_demo() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let key = app.panes[0].session_key.clone();
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.panes.push(app.panes[0].clone());
    app.session_models.insert(
        key.clone(),
        crate::app::chat_features::SessionModelInfo {
            model: Some("  ".into()),
            effort: None,
            catalog: Some(serde_json::json!({"models": []})),
            switching: false,
        },
    );
    app.pending_session_models.clear();

    // Lookup uses the latest session snapshot.
    if let Some(session) = app.data.sessions.get_mut(&key) {
        session.path = "/tmp/latest-model-history.jsonl".into();
    }
    let effects = app.collect_unresolved_model_effects();
    assert_eq!(
        effects.len(),
        1,
        "duplicate panes should emit one effect: {effects:?}"
    );
    match &effects[0] {
        Effect::LoadSessionModel {
            key: effect_key,
            runtime,
            id,
            path,
            allow_blocking,
        } => {
            let latest = app.lookup_session(&key).expect("latest session");
            assert_eq!(effect_key, &key);
            assert_eq!(runtime, &latest.runtime);
            assert_eq!(id, &latest.id);
            assert_eq!(path, "/tmp/latest-model-history.jsonl");
            assert!(!allow_blocking);
        }
        other => panic!("expected LoadSessionModel, got {other:?}"),
    }
    assert!(app.pending_session_models.contains(&key));

    // Pending in-flight request blocks duplicate effects.
    assert!(app.collect_unresolved_model_effects().is_empty());
    app.pending_session_models.clear();

    // Switching skips periodic retry.
    if let Some(info) = app.session_models.get_mut(&key) {
        info.switching = true;
    }
    assert!(app.collect_unresolved_model_effects().is_empty());
    if let Some(info) = app.session_models.get_mut(&key) {
        info.switching = false;
    }

    // Resolved model stops retries.
    if let Some(info) = app.session_models.get_mut(&key) {
        info.model = Some("claude-opus-4-6".into());
    }
    assert!(app.collect_unresolved_model_effects().is_empty());
    if let Some(info) = app.session_models.get_mut(&key) {
        info.model = Some("   ".into());
    }

    // Non-chat (Terminal) panes are skipped.
    app.panes[0].view_mode = data::PaneViewMode::Terminal;
    app.panes[1].view_mode = data::PaneViewMode::Terminal;
    assert!(app.collect_unresolved_model_effects().is_empty());
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.panes[1].view_mode = data::PaneViewMode::Chat;

    // Shell panes are skipped.
    let original_key = key.clone();
    app.panes[0].session_key = "shell:test".into();
    app.panes[1].session_key = "shell:test".into();
    assert!(app.collect_unresolved_model_effects().is_empty());
    app.panes[0].session_key = original_key.clone();
    app.panes[1].session_key = original_key.clone();

    // Demo mode skips idle model retries.
    app.is_demo = true;
    assert!(app.collect_unresolved_model_effects().is_empty());
    app.is_demo = false;

    // No open panes (closed) emits no effects.
    app.panes.clear();
    assert!(app.collect_unresolved_model_effects().is_empty());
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
            completion_id: String::new(),
            terminal_error_retryable: None,
            event_time: None,
            question_token: None,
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
    app.chat_optimistic_msgs.remove(&sk);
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
                completion_id: String::new(),
                terminal_error_retryable: None,
                event_time: None,
                question_token: None,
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
    app.push_optimistic_message(sk, prompt.clone(), 1, messages.len(), None, false, true);
    for pending in [true, false] {
        app.update(Action::ConversationLoaded {
            key: sk.into(),
            messages: messages.clone(),
            stamp: SessionConvStamp::default(),
            file_fp: 0,
        });
        assert_eq!(app.optimistic_msgs_for(sk).len(), usize::from(pending));
        messages.push(prompt.clone());
    }
    assert!(crate::app::chat_stream::current_reply(&app.conversations[sk]).is_none());
}

#[test]
fn chat_multiline_cr_paste_tabs_and_attachments_never_duplicate_bubbles_across_runtimes() {
    let pasted_cr = concat!(
        "继续 把反对claude全部给我都安排上：仓库禁止 Claude 使用的许可证 https://github.com/the-shop/mitnc\r",
        "GitHub 仓库一键添加 Claude 禁用声明 https://github.com/no-claude/guard\r",
        "Claude 官方 IP cidr https://platform.claude.com/docs/en/api/ip-addresses\r\r",
        "Claude ASN: AS4167、AS60808\r",
        "Claude UA: ClaudeBot、claude-cli"
    );
    let persisted_lf = pasted_cr.replace('\r', "\n");

    for rt in ["claude", "codex", "opencode", "cursor", "pi", "antigravity"] {
        let mut app = make_demo_app();
        app.is_demo = false;
        let sk = format!("{rt}:dup-guard");
        let mut s = app.data.sessions.values().next().unwrap().clone();
        s.key = sk.clone();
        s.runtime = rt.into();
        s.id = "dup-guard".into();
        s.title = "Resume handoff, fix license, sync".into();
        s.live = true;
        s.hosted_tmux_name = Some(format!("corral-{rt}-dupguard"));
        s.dot = data::AttentionDot::None;
        app.data.sessions.insert(sk.clone(), s);
        app.data.order.insert(0, sk.clone());
        app.conversations.insert(
            sk.clone(),
            vec![data::ConversationMessage::text_only(
                "assistant",
                "关于 GitHub 右侧栏仍缓存 @claude 的 6 个仓库，等你确认方案 A / B / C 我再继续处理。",
                Some("14:15".into()),
            )],
        );
        app.open_single_pane(&sk, true);
        app.panes[0].view_mode = data::PaneViewMode::Chat;
        app.base_focus = crate::app::state::BaseFocus::Pane(0);

        // 1. Bracketed paste with bare \r (exact macOS terminal payload).
        app.update(Action::Paste(pasted_cr.into()));
        let draft_text = &app.chat_drafts[&sk].text;
        assert!(
            !draft_text.contains('\r'),
            "{rt}: draft must normalize bare CR to LF"
        );
        assert!(draft_text.contains("mitnc\nGitHub"));

        // 2. Submit -> sends LF text and stages one normalized optimistic bubble.
        let eff = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
        let sent_text = eff
            .iter()
            .find_map(|e| match e {
                Effect::SendChatMessage { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .expect("SendChatMessage effect");
        assert!(
            !sent_text.contains('\r'),
            "{rt}: wire text must not contain CR"
        );
        let sent_text_owned = sent_text.to_string();
        assert_eq!(app.optimistic_msgs_for(&sk).len(), 1);
        app.update(Action::ChatMessageSent {
            key: sk.clone(),
            tmux_name: format!("corral-{rt}-dupguard"),
            text: sent_text_owned,
        });

        // 3. Persisted LF turn arrives -> consumes optimistic bubble cleanly.
        let mut msgs = app.conversations[&sk].clone();
        msgs.push(data::ConversationMessage {
            role: "user".into(),
            text: persisted_lf.clone(),
            timestamp: Some("14:15".into()),
            ts_epoch: Some(1_797_833_735.0),
            tools: Vec::new(),
            ..Default::default()
        });
        app.update(Action::ConversationLoaded {
            key: sk.clone(),
            messages: msgs.clone(),
            stamp: SessionConvStamp::default(),
            file_fp: 1,
        });
        assert!(
            app.optimistic_msgs_for(&sk).is_empty(),
            "{rt}: persisted LF turn must consume optimistic bubble"
        );

        // Render and assert single user bubble with preserved line breaks (never "mitncGitHub").
        app.palette = Palette::light();
        let mut term = Terminal::new(TestBackend::new(132, 34)).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let rows: Vec<String> = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .filter(|s| !s.trim().is_empty())
                    .collect()
            })
            .collect();
        let joined_rows = rows.join("\n");
        for needle in [
            "把反对claude全部给我都安排上",
            "the-shop/mitnc",
            "no-claude/guard",
            "AS4167",
            "ClaudeBot",
        ] {
            assert_eq!(
                joined_rows.matches(needle).count(),
                1,
                "{rt}: '{needle}' must appear in exactly one user bubble"
            );
        }
        assert!(
            !rows
                .iter()
                .any(|r| r.contains("mitncGitHub") || r.contains("guardClaude")),
            "{rt}: bare CR must not glue lines together on any row"
        );
        let row_mitnc = rows
            .iter()
            .position(|r| r.contains("the-shop/mitnc"))
            .expect("mitnc row");
        let row_guard = rows
            .iter()
            .position(|r| r.contains("no-claude/guard"))
            .expect("guard row");
        assert!(
            row_mitnc < row_guard,
            "{rt}: multi-line user prompt lines must render on separate rows (mitnc={row_mitnc}, guard={row_guard})"
        );
        if rt == "antigravity" {
            if let Ok(dir) = std::env::var("CORRAL_CHAT_TEST_FRAMES") {
                let _ = std::fs::create_dir_all(&dir);
                let svg = render_buffer_to_svg(term.backend().buffer(), 132, 34, &app.palette);
                let _ = std::fs::write(format!("{dir}/single-multiline-bubble.svg"), svg);
            }
        }

        // 4. Tab -> spaces and pasted image path rewrite (.corral-pastes -> .user_uploaded).
        app.update(Action::Paste(
            "/Users/me/proj/.corral-pastes/paste-abc123.jpg fn\tmain()\r\tcheck()".into(),
        ));
        app.update(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.optimistic_msgs_for(&sk).len(), 1);
        msgs.push(data::ConversationMessage::text_only(
            "user",
            "fn    main()\n    check()\n/Users/me/.gemini/antigravity-cli/brain/id/.user_uploaded/uploaded_media_1.jpg",
            Some("14:16".into()),
        ));
        app.update(Action::ConversationLoaded {
            key: sk.clone(),
            messages: msgs,
            stamp: SessionConvStamp::default(),
            file_fp: 2,
        });
        assert!(
            app.optimistic_msgs_for(&sk).is_empty(),
            "{rt}: tab-expanded + rewritten attachment path must consume optimistic bubble"
        );
    }
}

#[test]
fn chat_optimistic_watermark_survives_stale_reload_and_exact_failure_rollback() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let sk = "antigravity:watermark-race";
    let mut s = app.data.sessions.values().next().unwrap().clone();
    s.key = sk.into();
    s.runtime = "antigravity".into();
    s.id = "watermark-race".into();
    s.live = true;
    s.dot = data::AttentionDot::None;
    s.hosted_tmux_name = Some("corral-antigravity-wm".into());
    app.data.sessions.insert(sk.into(), s);
    app.data.order.insert(0, sk.into());
    let base_msgs = vec![
        data::ConversationMessage::text_only("user", "继续", None),
        data::ConversationMessage::text_only("assistant", "第一轮完成", None),
    ];
    app.conversations.insert(sk.into(), base_msgs.clone());
    app.open_single_pane(sk, true);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.base_focus = crate::app::state::BaseFocus::Pane(0);

    // Send two consecutive identical "继续" turns.
    app.update(Action::Paste("继续".into()));
    let eff1 = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    let opt_id_1 = eff1
        .iter()
        .find_map(|e| match e {
            Effect::SendChatMessage { opt_id, .. } => Some(*opt_id),
            _ => None,
        })
        .expect("opt_id_1");
    // Allow second send (chat_sending cleared once first transport acked).
    app.panes[0].chat_sending = false;
    app.update(Action::Paste("继续".into()));
    let eff2 = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    let opt_id_2 = eff2
        .iter()
        .find_map(|e| match e {
            Effect::SendChatMessage { opt_id, .. } => Some(*opt_id),
            _ => None,
        })
        .expect("opt_id_2");
    assert_ne!(opt_id_1, opt_id_2);
    assert_eq!(app.optimistic_msgs_for(sk).len(), 2);

    // If send #2 fails, only opt_id_2 is removed; opt_id_1 remains.
    app.update(Action::ChatSendFailed {
        key: sk.into(),
        opt_id: opt_id_2,
        text: "继续".into(),
        error: "busy".into(),
    });
    assert_eq!(app.optimistic_msgs_for(sk).len(), 1);
    assert_eq!(app.optimistic_msgs_for(sk)[0].id, opt_id_1);

    // Stale reload with an unrelated assistant reply arrives before user turn persists:
    // the optimistic user bubble must stay anchored BEFORE that later assistant reply,
    // and the watermark must not advance past opt_id_1.
    let mut intermediate = base_msgs.clone();
    intermediate.push(data::ConversationMessage::text_only(
        "assistant",
        "later-assistant-reply",
        None,
    ));
    app.update(Action::ConversationLoaded {
        key: sk.into(),
        messages: intermediate,
        stamp: SessionConvStamp::default(),
        file_fp: 10,
    });
    assert_eq!(app.optimistic_msgs_for(sk).len(), 1);
    let mut term = Terminal::new(TestBackend::new(112, 30)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let lines_text: String = app.panes[0]
        .preview_cached_lines
        .iter()
        .map(|l| l.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let first_reply_pos = lines_text.find("第一轮完成").expect("first reply");
    let opt_pos = lines_text[first_reply_pos..]
        .find("继续")
        .map(|p| p + first_reply_pos)
        .expect("anchored optimistic user bubble");
    let later_reply_pos = lines_text
        .find("later-assistant-reply")
        .expect("later reply");
    assert!(
        opt_pos < later_reply_pos,
        "optimistic user bubble must remain anchored before later assistant reply"
    );

    // Once the real persisted user turn arrives, opt_id_1 is consumed cleanly.
    let mut persisted = base_msgs;
    persisted.push(data::ConversationMessage::text_only("user", "继续", None));
    app.update(Action::ConversationLoaded {
        key: sk.into(),
        messages: persisted,
        stamp: SessionConvStamp::default(),
        file_fp: 11,
    });
    assert!(app.optimistic_msgs_for(sk).is_empty());

    // Single-line paste normalization in FilterInput collapses bare CR/LF to spaces.
    app.base_focus = crate::app::state::BaseFocus::FilterInput;
    app.update(Action::Paste("alpha\rbeta\r\ngamma".into()));
    assert_eq!(app.filter_query, "alpha beta gamma");
}

#[test]
fn chat_queued_steering_messages_stay_visible_through_active_turn_and_pane_switches() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let sk = "codex:steering-live";
    let other_sk = "claude:demo-login";
    let mut s = app.data.sessions.values().next().unwrap().clone();
    s.key = sk.into();
    s.runtime = "codex".into();
    s.id = "steering-live".into();
    s.live = true;
    s.dot = data::AttentionDot::Working;
    s.hosted_tmux_name = Some("corral-codex-steer".into());
    app.data.sessions.insert(sk.into(), s);
    app.data.order.insert(0, sk.into());

    // Turn 1 is actively running on disk (partial commentary, no final answer yet).
    let mut turn1_msgs = vec![
        data::ConversationMessage {
            role: "user".into(),
            text: "先查一下登录接口".into(),
            turn_id: Some(1),
            ..Default::default()
        },
        data::ConversationMessage {
            role: "assistant".into(),
            text: "正在检查登录接口实现…".into(),
            turn_id: Some(1),
            phase: Some("commentary".into()),
            ..Default::default()
        },
    ];
    app.conversations.insert(sk.into(), turn1_msgs.clone());
    app.open_single_pane(sk, true);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.base_focus = crate::app::state::BaseFocus::Pane(0);

    // 1. User sends two queued steering messages while Turn 1 is still working.
    app.update(Action::Paste("顺便把 token 过期逻辑也看看".into()));
    app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    app.update(Action::ChatMessageSent {
        key: sk.into(),
        tmux_name: "corral-codex-steer".into(),
        text: "顺便把 token 过期逻辑也看看".into(),
    });
    app.update(Action::Paste("改完跑一下单测".into()));
    app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    app.update(Action::ChatMessageSent {
        key: sk.into(),
        tmux_name: "corral-codex-steer".into(),
        text: "改完跑一下单测".into(),
    });
    assert_eq!(app.optimistic_msgs_for(sk).len(), 2);
    assert!(app.optimistic_msgs_for(sk)[0].sent_while_working);
    assert!(app.optimistic_msgs_for(sk)[1].sent_while_working);

    // 2. While both steering messages are still queued (not yet persisted on disk),
    //    Turn 1 emits a long multi-line final answer. The queued messages must stay
    //    pinned at the bottom (visible in viewport), never pushed up into Turn 1,
    //    and Working dot must stay active.
    let long_reply = (1..=28)
        .map(|i| format!("Turn 1 analysis line {i:02}: inspected login handler"))
        .collect::<Vec<_>>()
        .join("\n");
    turn1_msgs.push(data::ConversationMessage {
        role: "assistant".into(),
        text: long_reply,
        turn_id: Some(1),
        phase: Some("final".into()),
        ..Default::default()
    });
    app.update(Action::ConversationLoaded {
        key: sk.into(),
        messages: turn1_msgs.clone(),
        stamp: SessionConvStamp::default(),
        file_fp: 20,
    });
    assert_eq!(app.optimistic_msgs_for(sk).len(), 2);
    assert_eq!(
        app.data.sessions[sk].dot,
        data::AttentionDot::Working,
        "finishing Turn 1 must not clear Working while steering messages are still queued"
    );

    let mut term = Terminal::new(TestBackend::new(112, 26)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let compact_screen = |buf: &ratatui::buffer::Buffer| -> String {
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .filter(|s| !s.trim().is_empty())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let visible_screen = compact_screen(term.backend().buffer());
    assert!(
        visible_screen.contains("顺便把token过期逻辑也看看"),
        "first queued steering bubble must stay visible at the bottom viewport, not scrolled off-screen; got:\n{visible_screen}"
    );
    assert!(
        visible_screen.contains("改完跑一下单测"),
        "second queued steering bubble must stay visible at the bottom viewport; got:\n{visible_screen}"
    );
    let cached_all: String = app.panes[0]
        .preview_cached_lines
        .iter()
        .map(|l| l.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let turn1_end = cached_all
        .find("Turn 1 analysis line 28")
        .expect("turn 1 final line");
    let steer1_pos = cached_all
        .find("顺便把 token 过期逻辑也看看")
        .expect("steer 1");
    let steer2_pos = cached_all.find("改完跑一下单测").expect("steer 2");
    assert!(
        turn1_end < steer1_pos && steer1_pos < steer2_pos,
        "queued steering bubbles must stay ordered strictly after Turn 1's ongoing/final output"
    );

    // 3. Re-clicking the same session or switching away to another session and back
    //    must never lose queued optimistic bubbles.
    app.open_single_pane(sk, true);
    assert_eq!(app.optimistic_msgs_for(sk).len(), 2);
    app.open_single_pane(other_sk, false);
    assert_eq!(app.optimistic_msgs_for(sk).len(), 2);
    app.open_single_pane(sk, true);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    assert_eq!(app.optimistic_msgs_for(sk).len(), 2);
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let after_switch_screen = compact_screen(term.backend().buffer());
    assert!(
        after_switch_screen.contains("顺便把token过期逻辑也看看")
            && after_switch_screen.contains("改完跑一下单测"),
        "returning to session must still render queued steering messages; got:\n{after_switch_screen}"
    );

    // 4. First steering message persists while user is viewing another session ->
    //    background ConversationLoaded still reconciles steer 1 and keeps steer 2.
    app.open_single_pane(other_sk, false);
    turn1_msgs.push(data::ConversationMessage {
        role: "user".into(),
        text: "顺便把 token 过期逻辑也看看".into(),
        turn_id: Some(2),
        ..Default::default()
    });
    turn1_msgs.push(data::ConversationMessage {
        role: "assistant".into(),
        text: "已检查 token 过期逻辑".into(),
        turn_id: Some(2),
        phase: Some("final".into()),
        ..Default::default()
    });
    app.update(Action::ConversationLoaded {
        key: sk.into(),
        messages: turn1_msgs.clone(),
        stamp: SessionConvStamp::default(),
        file_fp: 21,
    });
    assert_eq!(app.optimistic_msgs_for(sk).len(), 1);
    assert_eq!(
        app.optimistic_msgs_for(sk)[0].message.text,
        "改完跑一下单测"
    );

    // 5. Second steering message persists -> fully reconciled with zero duplicates.
    turn1_msgs.push(data::ConversationMessage {
        role: "user".into(),
        text: "改完跑一下单测".into(),
        turn_id: Some(3),
        ..Default::default()
    });
    app.update(Action::ConversationLoaded {
        key: sk.into(),
        messages: turn1_msgs,
        stamp: SessionConvStamp::default(),
        file_fp: 22,
    });
    assert!(app.optimistic_msgs_for(sk).is_empty());
}

#[test]
fn chat_idle_send_advances_past_late_same_turn_messages_and_migrates_key() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let old_key = "claude:__hosted__:provisional-1";
    let new_key = "claude:canonical-1";
    let mut s = app.data.sessions.values().next().unwrap().clone();
    s.key = old_key.into();
    s.runtime = "claude".into();
    s.id = "__hosted__-1".into();
    s.live = true;
    s.dot = data::AttentionDot::None;
    s.hosted_tmux_name = Some("corral-claude-prov1".into());
    app.data.sessions.insert(old_key.into(), s);
    app.data.order.insert(0, old_key.into());

    let mut msgs = vec![
        data::ConversationMessage {
            role: "user".into(),
            text: "第一问".into(),
            turn_id: Some(1),
            ..Default::default()
        },
        data::ConversationMessage {
            role: "assistant".into(),
            text: "第一段输出".into(),
            turn_id: Some(1),
            ..Default::default()
        },
    ];
    app.conversations.insert(old_key.into(), msgs.clone());
    app.open_single_pane(old_key, true);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.base_focus = crate::app::state::BaseFocus::Pane(0);

    // Send when dot appeared idle (`sent_while_working == false`, `anchor_turn_id == Some(1)`).
    app.update(Action::Paste("第二问".into()));
    app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.optimistic_msgs_for(old_key).len(), 1);
    assert!(!app.optimistic_msgs_for(old_key)[0].sent_while_working);
    assert_eq!(app.optimistic_msgs_for(old_key)[0].anchor_turn_id, Some(1));

    // Late Turn-1 message arrives with the same turn_id=1 -> optimistic bubble stays AFTER it.
    msgs.push(data::ConversationMessage {
        role: "assistant".into(),
        text: "第一问的补全收尾".into(),
        turn_id: Some(1),
        phase: Some("final".into()),
        ..Default::default()
    });
    app.update(Action::ConversationLoaded {
        key: old_key.into(),
        messages: msgs,
        stamp: SessionConvStamp::default(),
        file_fp: 30,
    });
    let mut term = Terminal::new(TestBackend::new(112, 24)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let rendered: String = app.panes[0]
        .preview_cached_lines
        .iter()
        .map(|l| l.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rendered.find("第一问的补全收尾").expect("late turn1")
            < rendered.find("第二问").expect("opt prompt"),
        "optimistic bubble must stay after late-arriving messages from the same anchor_turn_id"
    );

    // Provisional -> canonical key migration preserves queued optimistic bubbles.
    app.migrate_session_chat_state(old_key, new_key);
    assert!(app.optimistic_msgs_for(old_key).is_empty());
    assert_eq!(app.optimistic_msgs_for(new_key).len(), 1);
    assert_eq!(app.optimistic_msgs_for(new_key)[0].message.text, "第二问");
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

#[test]
fn chat_slash_model_opens_picker_via_completion_direct_submit_filter_and_click() {
    use crate::app::chat_features::{CompletionAction, CompletionItem, CompletionKind};

    let mut app = make_demo_app();
    app.lang = crate::core::i18n::UiLang::En;
    let sk = app.panes[0].session_key.clone();
    app.base_focus = crate::app::state::BaseFocus::Pane(0);
    app.panes[0].chat_focus = crate::app::state::ChatFocus::Composer;
    let initial_msg_count = app.conversations.get(&sk).map_or(0, Vec::len);

    // 1. Typing `/m` shows built-in `/model` at index 0; Enter opens ModelPicker and clears draft
    for ch in ['/', 'm'] {
        let _ = app.update(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let comp = app
        .composer_completion
        .as_ref()
        .expect("typing /m should open completion popup");
    assert_eq!(comp.items[0].name, "model");
    assert_eq!(comp.items[0].badge, "command");
    assert_eq!(
        comp.items[0].action,
        Some(CompletionAction::OpenModelPicker)
    );

    let mut term = Terminal::new(TestBackend::new(110, 28)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let popup_text: String = {
        let buf = term.backend().buffer();
        let popup = app.hits.chat_completion_popup.expect("popup hit").0;
        let mut s = String::new();
        for y in popup.y..popup.y + popup.height {
            for x in popup.x..popup.x + popup.width {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        s
    };
    assert!(
        popup_text.contains("Commands") && popup_text.contains("Enter Open"),
        "popup should advertise built-in command action; got:\n{popup_text}"
    );

    let _ = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        matches!(app.modals.last(), Some(Modal::ModelPicker { .. })),
        "Enter on /model completion should open ModelPicker"
    );
    assert!(app.composer_completion.is_none());
    assert_eq!(
        app.chat_drafts
            .get(&sk)
            .map(|d| d.text.as_str())
            .unwrap_or(""),
        ""
    );
    assert_eq!(
        app.conversations.get(&sk).map_or(0, Vec::len),
        initial_msg_count,
        "running /model must not append a user chat message"
    );
    app.pop_modal();

    // 2. Tab completes `/model ` without opening; pressing Enter executes it
    for ch in ['/', 'm'] {
        let _ = app.update(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let _ = app.update(key(KeyCode::Tab, KeyModifiers::NONE));
    assert!(app.modals.is_empty(), "Tab should only complete text");
    assert_eq!(
        app.chat_drafts.get(&sk).map(|d| d.text.as_str()),
        Some("/model ")
    );
    let _ = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(app.modals.last(), Some(Modal::ModelPicker { .. })));
    assert_eq!(
        app.chat_drafts
            .get(&sk)
            .map(|d| d.text.as_str())
            .unwrap_or(""),
        ""
    );
    app.pop_modal();

    // 3. `/model sonnet` + Enter opens ModelPicker pre-filtered to sonnet
    for ch in "/model sonnet".chars() {
        let _ = app.update(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let _ = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    match app.modals.last() {
        Some(Modal::ModelPicker {
            models,
            model_filter,
            model_cursor,
            ..
        }) => {
            assert_eq!(model_filter, "sonnet");
            let filtered = crate::app::state::filtered_model_indices(models, model_filter);
            assert!(!filtered.is_empty());
            let selected = &models[filtered[*model_cursor]];
            assert!(selected.id.to_ascii_lowercase().contains("sonnet"));
        }
        other => panic!("expected filtered ModelPicker, got {other:?}"),
    }
    app.pop_modal();

    // 4. Esc dismisses popup; pressing Enter still intercepts standalone `/model`
    for ch in "/model".chars() {
        let _ = app.update(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert!(app.composer_completion.is_some());
    let _ = app.update(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.composer_completion.is_none());
    let _ = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(app.modals.last(), Some(Modal::ModelPicker { .. })));
    app.pop_modal();

    // 5. Clicking the `/model` row opens ModelPicker and clears draft
    for ch in ['/', 'm'] {
        let _ = app.update(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let click_rect = app.hits.chat_completion_rects[0].0;
    let _ = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: click_rect.x + 1,
        row: click_rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(matches!(app.modals.last(), Some(Modal::ModelPicker { .. })));
    assert_eq!(
        app.chat_drafts
            .get(&sk)
            .map(|d| d.text.as_str())
            .unwrap_or(""),
        ""
    );
    app.pop_modal();

    // 6. Non-standalone `check /model` does not offer built-in `/model` and sends normally
    for ch in "check /model".chars() {
        let _ = app.update(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert!(
        app.composer_completion
            .as_ref()
            .is_none_or(|c| c.items.iter().all(|it| it.action.is_none())),
        "non-standalone /model must not surface built-in command"
    );
    let _ = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.modals.is_empty());
    assert_eq!(
        app.conversations.get(&sk).map_or(0, Vec::len),
        initial_msg_count + 2,
        "demo send should append user + assistant reply"
    );

    // 7. Live mode ComposerCompletionsLoaded keeps built-in `/model` ranked first over skill description match
    app.is_demo = false;
    app.chat_drafts
        .entry(sk.clone())
        .or_default()
        .set_text_end("/model".into());
    app.refresh_composer_completion(0, &mut Vec::new());
    let _ = app.update(Action::ComposerCompletionsLoaded {
        key: sk,
        kind: CompletionKind::Skill,
        query: "model".into(),
        items: vec![CompletionItem {
            name: "eval-helper".into(),
            detail: "Pick a model for evals".into(),
            badge: "user".into(),
            insert_text: "/eval-helper ".into(),
            action: None,
        }],
    });
    let live_comp = app.composer_completion.as_ref().expect("live completion");
    assert_eq!(live_comp.items[0].name, "model");
    assert_eq!(
        live_comp.items[0].action,
        Some(CompletionAction::OpenModelPicker)
    );
}

#[test]
fn chat_split_panes_apply_subtle_inactive_contrast_veil_only_when_split() {
    use ratatui::style::Modifier;

    for pal in [Palette::dark(), Palette::light()] {
        let mut app = make_demo_app();
        app.palette = pal;
        let keys: Vec<String> = app.data.order.iter().take(2).cloned().collect();
        app.open_single_pane(&keys[0], false);
        app.panes[0].view_mode = data::PaneViewMode::Chat;
        app.base_focus = crate::app::state::BaseFocus::Sidebar;

        let mut term = Terminal::new(TestBackend::new(136, 32)).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        {
            let buf = term.backend().buffer();
            let p0 = app.hits.pane_rects[0];
            assert_eq!(
                buf[(p0.x, p0.y)].bg,
                pal.background,
                "single Chat pane must stay unveiled even when sidebar has focus"
            );
        }

        // Open a second Chat split pane and focus pane 0
        app.add_split_pane(&keys[1]);
        for p in &mut app.panes {
            p.view_mode = data::PaneViewMode::Chat;
        }
        app.active_pane_idx = 0;
        app.base_focus = crate::app::state::BaseFocus::Pane(0);
        app.conversations.insert(
            keys[0].clone(),
            vec![data::ConversationMessage::text_only(
                "assistant",
                "Active pane text sample",
                None,
            )],
        );
        app.conversations.insert(
            keys[1].clone(),
            vec![data::ConversationMessage::text_only(
                "assistant",
                "Inactive pane text sample",
                None,
            )],
        );

        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        {
            let buf = term.backend().buffer();
            let p0 = app.hits.pane_rects[0];
            let p1 = app.hits.pane_rects[1];
            let bar_y = app.hits.pane_close_rects[0].0.y;
            assert_eq!(buf[(p0.x, p0.y)].bg, pal.background);
            assert_ne!(
                buf[(p1.x, p1.y)].bg,
                pal.background,
                "inactive split Chat pane must receive subtle RGB veil background"
            );
            assert!(
                matches!(buf[(p1.x, p1.y)].bg, ratatui::style::Color::Rgb(..)),
                "inactive veil must use RGB color"
            );
            // Footer bars keep exact pane_active / footer_bg contrast
            assert_eq!(buf[(p0.x, bar_y)].bg, pal.pane_active);
            assert_eq!(buf[(p1.x, bar_y)].bg, pal.footer_bg);
            // Find rendered assistant text cell in pane 1 and verify no harsh Modifier::DIM
            let mut found_text = false;
            for y in p1.y..p1.y + p1.height {
                for x in p1.x..p1.x + p1.width {
                    if buf[(x, y)].symbol() == "I" && buf[(x + 1, y)].symbol() == "n" {
                        assert!(!buf[(x, y)].modifier.contains(Modifier::DIM));
                        assert_ne!(buf[(x, y)].fg, pal.foreground);
                        found_text = true;
                        break;
                    }
                }
                if found_text {
                    break;
                }
            }
            assert!(found_text, "expected assistant text in inactive pane 1");
        }

        // Switching active pane to 1 flips the veil to pane 0
        app.active_pane_idx = 1;
        app.base_focus = crate::app::state::BaseFocus::Pane(1);
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        {
            let buf = term.backend().buffer();
            let p0 = app.hits.pane_rects[0];
            let p1 = app.hits.pane_rects[1];
            assert_ne!(buf[(p0.x, p0.y)].bg, pal.background);
            assert_eq!(buf[(p1.x, p1.y)].bg, pal.background);
        }
    }
}
