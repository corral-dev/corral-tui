use super::*;

#[test]
fn renders_clean_demo_frame_with_modern_elements() {
    let mut app = make_demo_app();
    let backend = TestBackend::new(120, 30);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let buf = term.backend().buffer();
    let mut full = String::new();
    for y in 0..30 {
        for x in 0..120 {
            full.push_str(buf[(x, y)].symbol());
        }
        full.push('\n');
    }
    assert!(full.contains("New session"));
    assert!(full.contains("Agent ▾"));
    assert!(full.contains("Project ▾"));
    assert!(full.contains("Pinned↑"));
    assert!(full.contains("Today↑"));
    assert!(full.contains("Older ·"));
    assert!(full.contains("^n New"));
    assert!(full.contains("^f Search"));
    assert!(full.contains("^p Pin"));
    assert!(full.contains("^t Actions"));
    assert!(!full.contains("^x Delete"));
    assert!(!full.contains("^k Commands"));
    assert!(full.contains("▎"));
}

#[test]
fn hovering_resizer_toggles_highlight_state() {
    let mut app = make_demo_app();
    let backend = TestBackend::new(120, 30);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let rx = app.hits.resizer_rect.x;
    let ry = app.hits.resizer_rect.y + 2;
    assert!(!app.hovering_resizer);

    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Moved,
        column: rx,
        row: ry,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.hovering_resizer);

    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Moved,
        column: 0,
        row: ry,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(!app.hovering_resizer);
}

#[test]
fn split_panes_render_vertical_divider_and_sidebar_wheel_scrolls_freely() {
    let mut app = make_demo_app();
    app.add_split_pane("antigravity:demo-rate");
    assert_eq!(app.panes.len(), 2);

    let backend = TestBackend::new(120, 14);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    let div_x = app.hits.pane_rects[0].x + app.hits.pane_rects[0].width;
    let div_y = app.hits.pane_rects[0].y + 2;
    assert_eq!(term.backend().buffer()[(div_x, div_y)].symbol(), "│");

    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 5,
        row: 6,
        modifiers: KeyModifiers::NONE,
    }));
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert_eq!(app.list_scroll_lines, 3);
}

#[test]
fn python_global_keys_intercept_in_live_pane_and_terminal_keys_pass_through() {
    let mut app = make_demo_app();
    app.panes[0].tmux_name = Some("corral-claude-live".into());
    app.panes[0].view_mode = data::PaneViewMode::Terminal;
    app.base_focus = crate::app::state::BaseFocus::Pane(0);

    // Ctrl+T opens Actions modal globally even inside a live pane
    let eff_t = app.update(key(KeyCode::Char('t'), KeyModifiers::CONTROL));
    assert!(!eff_t.iter().any(|e| matches!(e, Effect::ForwardKey { .. })));
    assert!(matches!(app.top_modal(), Some(Modal::Actions { .. })));
    // Default cursor lands on top SwitchPaneMode so Ctrl+T -> Enter toggles Chat <-> TUI
    if let Some(Modal::Actions { choices, cursor }) = app.top_modal() {
        assert!(matches!(
            &choices[*cursor],
            crate::app::modal::ActionChoice::SwitchPaneMode {
                to_terminal: false,
                available: true,
                ..
            }
        ));
        assert!(choices.iter().any(|c| matches!(
            c,
            crate::app::modal::ActionChoice::NewFromHistory {
                runtime,
                same_assistant: false,
            } if runtime == "codex"
        )));
        assert!(choices.iter().any(|c| matches!(
            c,
            crate::app::modal::ActionChoice::CopySession {
                available: true,
                ..
            }
        )));
        assert!(choices.iter().any(|c| matches!(
            c,
            crate::app::modal::ActionChoice::CopyCorralId { corral_id, available: true, .. }
            if corral_id.starts_with("claude:") && corral_id.len() == "claude:".len() + 8
        )));
        assert!(choices.iter().any(|c| matches!(
            c,
            crate::app::modal::ActionChoice::CopySessionLink { link, available: true, .. }
            if link.starts_with("corral://session/claude:")
        )));
        assert!(choices
            .iter()
            .any(|c| matches!(c, crate::app::modal::ActionChoice::DeleteSession)));
    }
    app.update(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.modals.is_empty());

    // Ctrl+N opens NewSession globally inside a live pane
    let eff_n = app.update(key(KeyCode::Char('n'), KeyModifiers::CONTROL));
    assert!(!eff_n.iter().any(|e| matches!(e, Effect::ForwardKey { .. })));
    assert!(matches!(app.top_modal(), Some(Modal::NewSession(_))));
    app.update(key(KeyCode::Esc, KeyModifiers::NONE));

    // Ctrl+S opens Settings modal globally inside a live pane; Plugins is row 5 inside Settings
    let eff_s = app.update(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
    assert!(!eff_s.iter().any(|e| matches!(e, Effect::ForwardKey { .. })));
    assert!(matches!(app.top_modal(), Some(Modal::Settings { .. })));
    for _ in 0..5 {
        app.update(key(KeyCode::Down, KeyModifiers::NONE));
    }
    let eff_plugins = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(eff_plugins.iter().any(|e| matches!(e, Effect::LoadPlugins)));
    assert!(matches!(app.top_modal(), Some(Modal::Plugins { .. })));
    app.update(key(KeyCode::Esc, KeyModifiers::NONE));

    // Removed shortcuts (F2, F8, F12) must NOT open modals or trigger screenshots
    for fkey in [KeyCode::F(2), KeyCode::F(8), KeyCode::F(12)] {
        let eff = app.update(key(fkey, KeyModifiers::NONE));
        assert!(!eff
            .iter()
            .any(|e| matches!(e, Effect::LoadPlugins | Effect::SaveScreenshot)));
        assert!(app.modals.is_empty());
    }

    // Terminal / readline keys (Ctrl+K, Ctrl+B, Ctrl+G, Ctrl+A, Ctrl+O, Ctrl+W, Ctrl+X, Ctrl+\) MUST pass through
    for ch in ['k', 'b', 'g', 'a', 'o', 'w', 'x', '\\'] {
        let eff = app.update(key(KeyCode::Char(ch), KeyModifiers::CONTROL));
        assert!(
            eff.iter().any(|e| matches!(e, Effect::ForwardKey { .. })),
            "Ctrl+{ch} must be forwarded to live pane"
        );
        assert!(app.modals.is_empty(), "Ctrl+{ch} must not open a TUI modal");
    }
}

#[test]
fn sidebar_space_multiselect_opens_split_view_and_esc_clears() {
    let mut app = make_demo_app();
    // Ensure all demo sessions share one project cwd so split multi-select succeeds
    for s in app.data.sessions.values_mut() {
        s.cwd = "/tmp/shared-project".into();
    }
    app.base_focus = crate::app::state::BaseFocus::Sidebar;
    // Select first session with Space
    app.update(key(KeyCode::Char(' '), KeyModifiers::NONE));
    assert_eq!(app.multi_selected.len(), 1);
    // Move down and select second session with Space
    app.update(key(KeyCode::Down, KeyModifiers::NONE));
    app.update(key(KeyCode::Char(' '), KeyModifiers::NONE));
    assert_eq!(app.multi_selected.len(), 2);
    // Enter opens both in split view
    app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.multi_selected.is_empty());
    assert_eq!(app.panes.len(), 2);

    // Selecting one and pressing Esc clears multi_selected
    app.base_focus = crate::app::state::BaseFocus::Sidebar;
    app.update(key(KeyCode::Char(' '), KeyModifiers::NONE));
    assert_eq!(app.multi_selected.len(), 1);
    app.update(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.multi_selected.is_empty());
}

#[test]
fn settings_modal_toggles_theme_and_f2_is_removed() {
    let mut app = make_demo_app();
    assert!(app.palette.is_dark);
    // F2 no longer toggles theme directly
    app.update(key(KeyCode::F(2), KeyModifiers::NONE));
    assert!(app.palette.is_dark);
    // Ctrl+S opens Settings, Enter on row 0 toggles theme live
    app.update(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
    assert!(matches!(
        app.top_modal(),
        Some(Modal::Settings { cursor: 0 })
    ));
    app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!app.palette.is_dark);
}

#[test]
fn settings_modal_opens_language_picker_and_renders_japanese() {
    use crate::core::i18n::{UiLang, UiLangPref};
    let mut app = make_demo_app();
    app.read_only = false;
    app.lang_pref = UiLangPref::Auto;

    let render_screen = |app: &mut AppState| -> String {
        let backend = TestBackend::new(120, 32);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                crate::ui::render(f, app);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..buf.area.height {
            let mut x = 0;
            while x < buf.area.width {
                let sym = buf[(x, y)].symbol();
                screen.push_str(sym);
                let w = unicode_width::UnicodeWidthStr::width(sym).max(1) as u16;
                x += w;
            }
            screen.push('\n');
        }
        screen
    };

    // Open Settings and navigate to row 1 (Language), then press Enter to open picker
    app.update(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
    app.update(key(KeyCode::Down, KeyModifiers::NONE));
    assert!(matches!(
        app.top_modal(),
        Some(Modal::Settings { cursor: 1 })
    ));
    app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        app.top_modal(),
        Some(Modal::LanguagePicker { cursor: 0 })
    ));

    // Picker renders all 4 choices at once
    let picker_screen = render_screen(&mut app);
    assert!(picker_screen.contains("English"));
    assert!(picker_screen.contains("简体中文"));
    assert!(picker_screen.contains("日本語"));

    // Move down to index 3 (日本語) and press Enter -> applies immediately and pops back to Settings
    app.update(key(KeyCode::Down, KeyModifiers::NONE));
    app.update(key(KeyCode::Down, KeyModifiers::NONE));
    app.update(key(KeyCode::Down, KeyModifiers::NONE));
    assert!(matches!(
        app.top_modal(),
        Some(Modal::LanguagePicker { cursor: 3 })
    ));
    let fx = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.lang_pref, UiLangPref::Ja);
    assert_eq!(app.lang, UiLang::Ja);
    assert!(fx
        .iter()
        .any(|e| matches!(e, Effect::SetUiLang(UiLangPref::Ja))));
    assert!(matches!(
        app.top_modal(),
        Some(Modal::Settings { cursor: 1 })
    ));

    // Settings modal immediately re-renders in Japanese
    let settings_screen = render_screen(&mut app);
    assert!(
        settings_screen.contains("設定"),
        "expected Japanese settings title:\n{settings_screen}"
    );
    assert!(
        settings_screen.contains("言語"),
        "expected Japanese language label:\n{settings_screen}"
    );
    assert!(
        settings_screen.contains("日本語 ▸"),
        "expected Japanese submenu indicator:\n{settings_screen}"
    );

    // Opening picker again starts cursor on current choice (3), Esc cancels back to Settings
    app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        app.top_modal(),
        Some(Modal::LanguagePicker { cursor: 3 })
    ));
    app.update(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(
        app.top_modal(),
        Some(Modal::Settings { cursor: 1 })
    ));
    assert_eq!(app.lang_pref, UiLangPref::Ja);
}

#[test]
fn ui_lang_layout_db_persists_preference() {
    use crate::core::i18n::UiLangPref;
    let dir = std::env::temp_dir().join(format!("corral-tui-lang-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = SidebarLayoutDb::new(dir.join("sidebar-layout.sqlite3"));

    db.set_ui_lang(UiLangPref::Ja);
    let mut data = crate::infra::data::WorkspaceData::default();
    db.load_into(&mut data);
    assert_eq!(data.ui_lang_pref, UiLangPref::Ja);

    db.set_ui_lang(UiLangPref::Auto);
    let mut data2 = crate::infra::data::WorkspaceData::default();
    db.load_into(&mut data2);
    assert_eq!(data2.ui_lang_pref, UiLangPref::Auto);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn live_snapshot_enforces_generation_and_history_offset_and_dec2026_tracker() {
    let mut app = make_demo_app();
    app.panes[0].tmux_name = Some("corral-claude-test".into());
    app.panes[0].vt.clear_all();

    // Newer authoritative snapshot applies cleanly (including cursor visibility).
    let st = crate::infra::tmux::PaneState {
        cursor_x: 5,
        cursor_y: 1,
        cursor_visible: false,
        ..Default::default()
    };
    app.update(Action::LiveSnapshot {
        tmux_name: "corral-claude-test".into(),
        raw_ansi: "Authoritative \x1b[1mHello\x1b[0m\nLine 2\n".into(),
        state: st.clone(),
        history_offset: 0,
        gen: 5,
    });
    let lines = app.panes[0].vt.plain_lines();
    assert_eq!(lines[0].trim_end(), "Authoritative Hello");
    assert_eq!(lines[1].trim_end(), "Line 2");
    assert!(!app.panes[0].vt.cursor_visible());

    // Stale out-of-order snapshot (gen 4 < 5) must be ignored.
    app.update(Action::LiveSnapshot {
        tmux_name: "corral-claude-test".into(),
        raw_ansi: "STALE FRAME".into(),
        state: st.clone(),
        history_offset: 0,
        gen: 4,
    });
    assert_eq!(
        app.panes[0].vt.plain_lines()[0].trim_end(),
        "Authoritative Hello"
    );

    // Live snapshot (history_offset 0) must not overwrite scrollback (history_offset 6).
    app.panes[0].history_offset = 6;
    app.update(Action::LiveSnapshot {
        tmux_name: "corral-claude-test".into(),
        raw_ansi: "LIVE OVERWRITE".into(),
        state: st,
        history_offset: 0,
        gen: 6,
    });
    assert_eq!(
        app.panes[0].vt.plain_lines()[0].trim_end(),
        "Authoritative Hello"
    );

    // DEC 2026 tracker handles split escape boundaries across %output chunks.
    let now = Instant::now();
    let mut slot = PaneCaptureSlot::new(now);
    slot.observe_output(b"abc\x1b[?20", now);
    assert!(!slot.sync_open);
    slot.observe_output(b"26hpartial", now);
    assert!(slot.sync_open);
    slot.observe_output(b"done\x1b[?202", now);
    assert!(slot.sync_open);
    slot.observe_output(b"6l", now);
    assert!(!slot.sync_open);
}

#[test]
fn filter_intersection_and_focus_active_cycle() {
    let mut app = make_demo_app();
    assert_eq!(app.visible_session_keys().len(), 6);

    app.quick_filter = app.quick_filter.next();
    assert_eq!(app.visible_session_keys().len(), 4);

    app.quick_filter = app.quick_filter.next();
    assert_eq!(app.visible_session_keys().len(), 2);

    app.filter_query = "lgn".to_string();
    assert_eq!(app.visible_session_keys(), vec!["claude:demo-login"]);
}

#[test]
fn delete_tombstone_prevents_resurrection() {
    let mut app = make_demo_app();
    // Ctrl+X is no longer bound to Delete
    app.update(key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    assert!(app.modals.is_empty());

    // Delete is accessible from Actions (Ctrl+T)
    app.update(key(KeyCode::Char('t'), KeyModifiers::CONTROL));
    if let Some(Modal::Actions { choices, cursor }) = app.modals.last_mut() {
        let idx = choices
            .iter()
            .position(|c| matches!(c, crate::app::modal::ActionChoice::DeleteSession))
            .expect("Actions modal must include DeleteSession");
        *cursor = idx;
    } else {
        panic!("expected Actions modal");
    }
    app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(app.top_modal(), Some(Modal::ConfirmDelete { .. })));
    app.update(key(KeyCode::Char('x'), KeyModifiers::NONE));
    assert!(app.modals.is_empty());
    assert!(app.tombstones.contains("claude:demo-login"));
    assert!(!app.data.sessions.contains_key("claude:demo-login"));
}

#[test]
fn new_session_click_hits_full_two_row_header() {
    let mut app = make_demo_app();
    let backend = TestBackend::new(120, 30);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    let rect = app.hits.new_session_rect;
    assert_eq!(rect.height, 2);
    assert_eq!(rect.width, app.hits.sidebar_rect.width);

    // Click on the blank space to the right of "New session" on row 0
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x + rect.width - 5,
        row: rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(matches!(app.top_modal(), Some(Modal::NewSession(_))));
    app.update(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.modals.is_empty());

    // Click on the owned blank row directly beneath "+ New session" (row 1)
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x + 1,
        row: rect.y + 1,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(matches!(app.top_modal(), Some(Modal::NewSession(_))));
}

#[test]
fn footer_brand_renders_canonical_repo_keeps_version_and_opens_url_on_click() {
    use crate::core::{repo_url, REPO_SLUG};
    use terminal::proto::PointerShape;

    let expected_label = format!("{REPO_SLUG} v{} ", env!("CARGO_PKG_VERSION"));
    let expected_url = "https://github.com/corral-dev/corral-tui";
    assert_eq!(repo_url(), expected_url);

    for width in [120u16, 80u16] {
        let mut app = make_demo_app();
        let backend = TestBackend::new(width, 30);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();

        let brand = app.hits.footer_brand_rect;
        assert_eq!(brand.y, 29, "brand must sit on the footer row");
        assert_eq!(brand.height, 1);
        assert_eq!(brand.width as usize, expected_label.len());
        assert_eq!(
            brand.x + brand.width,
            width,
            "brand must align to right edge"
        );
        assert_eq!(
            test_rect_text(term.backend().buffer(), brand),
            format!("{expected_label}\n"),
            "rendered footer brand mismatch at width {width}"
        );
        let full = test_screen_text(term.backend().buffer(), width, 30);
        assert!(!full.contains("x0c/corral"));

        assert_eq!(
            resolve_pointer_shape(&app, brand.x, brand.y),
            PointerShape::Pointer
        );
        assert_eq!(
            resolve_pointer_shape(&app, brand.x + brand.width - 1, brand.y),
            PointerShape::Pointer
        );

        let click = |app: &mut AppState, column: u16| {
            app.update(Action::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row: brand.y,
                modifiers: KeyModifiers::NONE,
            }))
        };
        for column in [brand.x, brand.x + brand.width - 1] {
            let effects = click(&mut app, column);
            let urls: Vec<String> = effects
                .iter()
                .filter_map(|effect| match effect {
                    Effect::OpenUrl(url) => Some(url.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(urls, vec![expected_url.to_string()]);
        }

        let outside = click(&mut app, brand.x - 1);
        assert!(
            !outside
                .iter()
                .any(|effect| matches!(effect, Effect::OpenUrl(_))),
            "click just left of the brand hit rect must not open the repo URL"
        );
    }
}

#[test]
fn footer_shortcuts_are_clickable_in_main_and_modal_views() {
    use crate::app::state::FooterAction;

    let mut app = make_demo_app();
    let backend = TestBackend::new(120, 30);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    assert_eq!(app.hits.footer_item_rects.len(), 6);

    let click = |app: &mut AppState, rect: ratatui::layout::Rect| {
        app.update(Action::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + rect.width / 2,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        }))
    };

    // 1. Click ^n New -> opens NewSession modal
    let new_rect = app
        .hits
        .footer_item_rects
        .iter()
        .find(|(_, a)| *a == FooterAction::NewSession)
        .expect("footer must expose NewSession")
        .0;
    click(&mut app, new_rect);
    assert!(matches!(app.top_modal(), Some(Modal::NewSession(_))));

    // Re-render with modal open and click modal footer Esc Close
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let esc_rect = app
        .hits
        .footer_item_rects
        .iter()
        .find(|(_, a)| {
            matches!(
                a,
                FooterAction::ModalKey(ev) if ev.code == KeyCode::Esc
            )
        })
        .expect("modal footer must expose Esc")
        .0;
    click(&mut app, esc_rect);
    assert!(app.modals.is_empty());

    // 2. Re-render main screen and click ^f Search
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let search_rect = app
        .hits
        .footer_item_rects
        .iter()
        .find(|(_, a)| *a == FooterAction::Search)
        .expect("footer must expose Search")
        .0;
    click(&mut app, search_rect);
    assert!(matches!(app.top_modal(), Some(Modal::Search { .. })));
    app.update(key(KeyCode::Esc, KeyModifiers::NONE));

    // 3. Click ^p Pin toggles pin state
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let was_pinned = app.data.pinned_sessions.contains_key("claude:demo-login");
    let pin_rect = app
        .hits
        .footer_item_rects
        .iter()
        .find(|(_, a)| *a == FooterAction::Pin)
        .expect("footer must expose Pin")
        .0;
    click(&mut app, pin_rect);
    assert_ne!(
        app.data.pinned_sessions.contains_key("claude:demo-login"),
        was_pinned
    );

    // 4. Click ^t Actions -> opens Actions modal
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let actions_rect = app
        .hits
        .footer_item_rects
        .iter()
        .find(|(_, a)| *a == FooterAction::Actions)
        .expect("footer must expose Actions")
        .0;
    click(&mut app, actions_rect);
    assert!(matches!(app.top_modal(), Some(Modal::Actions { .. })));
}

#[test]
fn modal_stack_pops_on_outside_click() {
    let mut app = make_demo_app();
    let backend = TestBackend::new(120, 30);
    let mut term = Terminal::new(backend).unwrap();

    app.update(key(KeyCode::Char('n'), KeyModifiers::CONTROL));
    assert!(matches!(app.top_modal(), Some(Modal::NewSession(_))));
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    let outside = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    };
    app.update(Action::Mouse(outside));
    assert!(app.modals.is_empty());
}

#[test]
fn cell_accurate_selection_extracts_exact_columns() {
    let mut app = make_demo_app();
    let backend = TestBackend::new(120, 30);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let row_idx = app.panes[0]
        .rendered_plain_lines
        .iter()
        .position(|l| !l.trim().is_empty())
        .expect("expected at least one non-empty rendered line") as u16;
    app.selection = Some(TextSelection {
        pane_idx: 0,
        start: (2, row_idx),
        end: (12, row_idx),
    });
    let extracted = app.extract_selected_text().unwrap();
    assert!(!extracted.trim().is_empty());
}

#[test]
fn hidden_cursor_in_live_pane_returns_ime_anchor() {
    let mut app = make_demo_app();
    app.panes[0].view_mode = data::PaneViewMode::Terminal;
    app.base_focus = crate::app::state::BaseFocus::Pane(0);
    // Hide hardware cursor (Claude Code / Codex style) and park it at (7, 4)
    app.panes[0].vt.feed(b"\x1b[?25l\x1b[5;8H");
    assert!(!app.panes[0].vt.cursor_visible());

    let backend = TestBackend::new(120, 30);
    let mut term = Terminal::new(backend).unwrap();
    let mut ime_anchor = None;
    term.draw(|f| {
        ime_anchor = ui::render(f, &mut app);
    })
    .unwrap();
    let rect = app.hits.pane_rects[0];
    assert_eq!(ime_anchor, Some((rect.x + 7, rect.y + 4)));
}

#[test]
fn external_live_session_blocks_enter_and_historical_session_resumes() {
    let mut app = make_demo_app();
    app.is_demo = false;
    // antigravity:demo-rate is live=true, hosted_tmux_name=None (external running session)
    app.open_single_pane("antigravity:demo-rate", false);
    app.base_focus = crate::app::state::BaseFocus::Pane(0);
    assert!(app.is_pane_external_readonly(0));
    let effects = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!effects.iter().any(|e| matches!(
        e,
        Effect::ResumeSession { .. } | Effect::SpawnHosted { .. } | Effect::SendChatMessage { .. }
    )));

    // cursor:demo-csv is non-live historical session -> typing + Enter emits SendChatMessage
    app.open_single_pane("cursor:demo-csv", true);
    app.base_focus = crate::app::state::BaseFocus::Pane(0);
    app.update(key(KeyCode::Char('h'), KeyModifiers::NONE));
    app.update(key(KeyCode::Char('i'), KeyModifiers::NONE));
    let effects2 = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects2.iter().any(
        |e| matches!(e, Effect::SendChatMessage { session, text, .. } if session.id == "demo-csv" && text == "hi")
    ));
}

#[test]
fn active_cross_process_acp_lease_blocks_tui_terminal_switch_until_released() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let session_key = "cursor:demo-csv";
    app.open_single_pane(session_key, false);
    assert_eq!(
        app.panes[0].view_mode,
        crate::infra::data::PaneViewMode::Chat
    );

    corral_core::acp_mux::register_active_acp_key(session_key);
    let mut blocked_effects = Vec::new();
    app.set_pane_view_mode(
        0,
        crate::infra::data::PaneViewMode::Terminal,
        &mut blocked_effects,
    );
    assert_eq!(
        app.panes[0].view_mode,
        crate::infra::data::PaneViewMode::Chat,
        "must stay in Chat mode while an active ACP turn owns the session"
    );
    assert!(
        !blocked_effects
            .iter()
            .any(|e| matches!(e, Effect::ResumeSession { .. })),
        "must never spawn a competing tmux process while ACP turn is active"
    );
    assert!(app.status_toast.is_some());

    corral_core::acp_mux::unregister_active_acp_key(session_key);
    let mut resumed_effects = Vec::new();
    app.set_pane_view_mode(
        0,
        crate::infra::data::PaneViewMode::Terminal,
        &mut resumed_effects,
    );
    assert_eq!(
        app.panes[0].view_mode,
        crate::infra::data::PaneViewMode::Terminal
    );
    assert!(resumed_effects
        .iter()
        .any(|e| matches!(e, Effect::ResumeSession { .. })));
}

#[test]
fn preview_resume_composer_keeps_a_clear_outline_while_scrolling() {
    let mut app = make_demo_app();
    app.lang = crate::core::i18n::UiLang::En;
    let session_key = "cursor:demo-csv";
    app.open_single_pane(session_key, false);
    app.conversations.insert(
        session_key.into(),
        (0..30)
            .map(|i| crate::infra::data::ConversationMessage {
                role: "assistant".into(),
                text: format!("Example message {i}"),
                timestamp: None,
                ..Default::default()
            })
            .collect(),
    );
    let mut term = Terminal::new(TestBackend::new(120, 26)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let [(field, 0)] = app.hits.chat_composer_rects.as_slice() else {
        panic!("expected one chat composer");
    };
    let field = *field;
    let transcript = app.hits.pane_rects[0];
    assert_eq!(
        field.height, 3,
        "composer needs a prompt row between two rules"
    );
    assert_eq!(field.y, transcript.y + transcript.height + 1);
    assert_eq!(field.y + field.height, app.hits.pane_close_rects[0].0.y);
    let before = app.panes[0].rendered_plain_lines.clone();
    app.update(key(KeyCode::Home, KeyModifiers::NONE));
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert_ne!(app.panes[0].rendered_plain_lines, before);
    assert_eq!(app.hits.chat_composer_rects, [(field, 0)]);
    let luminance = |color| {
        let ratatui::style::Color::Rgb(r, g, b) = color else {
            panic!("expected an RGB theme color");
        };
        let rgb = [r, g, b].map(|channel| {
            let v = f64::from(channel) / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        });
        0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]
    };
    for palette in [Palette::light(), Palette::dark()] {
        app.palette = palette;
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let frame = term.backend().buffer();
        let row = |y| -> String {
            (field.x..field.x + field.width)
                .map(|x| frame[(x, y)].symbol())
                .collect()
        };
        let prompt_y = field.y + 1;
        let horizontal = "─".repeat(field.width as usize);
        assert_eq!(row(field.y), horizontal);
        assert_eq!(row(field.y + 2), horizontal);
        let prompt = row(prompt_y);
        assert!(
            prompt.starts_with("› Message "),
            "expected flush-left minimalist prompt, got: {prompt:?}"
        );
        assert!(
            !prompt.contains('│'),
            "composer should have no vertical side borders"
        );
        assert_eq!(frame[(field.x, prompt_y)].fg, palette.muted);
        for y in [field.y, field.y + 2] {
            let cell = &frame[(field.x + 1, y)];
            let (fg, bg) = (luminance(cell.fg), luminance(cell.bg));
            let contrast = (fg.max(bg) + 0.05) / (fg.min(bg) + 0.05);
            assert!(contrast >= 4.5, "outline contrast: {contrast:.2}:1");
        }
    }
    assert!(app.panes[0].rendered_plain_lines.len() <= transcript.height as usize);
}

#[test]
fn preview_resume_click_targets_only_the_clicked_split_pane() {
    use crate::app::state::BaseFocus;
    let mut app = make_demo_app();
    app.is_demo = false;
    let left = "cursor:demo-csv";
    let right = "codex:demo-review";
    app.open_group_panes_focus(&[left.into(), right.into()], Some(left), false);
    let mut term = Terminal::new(TestBackend::new(120, 26)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let body = app.hits.pane_rects[1];
    let click = |x, y| {
        Action::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        })
    };
    assert!(!app
        .update(click(body.x, body.y))
        .iter()
        .any(|e| matches!(e, Effect::ResumeSession { .. })));
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: body.x,
        row: body.y,
        modifiers: KeyModifiers::NONE,
    }));
    app.base_focus = BaseFocus::Sidebar;
    app.active_pane_idx = 0;
    let field = app.hits.chat_composer_rects[1].0;
    let _effects = app.update(click(field.x + field.width - 1, field.y + 1));
    assert_eq!(app.base_focus, BaseFocus::Pane(1));
    assert_eq!(
        app.panes[1].chat_focus,
        crate::app::state::ChatFocus::Composer
    );
    assert!(app.mouse_down_in_pane.is_none());

    // Switching right pane to Terminal removes its chat composer while left pane keeps it
    app.panes[1].tmux_name = Some("corral-codex-preview-test".into());
    app.panes[1].view_mode = data::PaneViewMode::Terminal;
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert_eq!(app.hits.chat_composer_rects.len(), 1);
    assert_eq!(app.hits.chat_composer_rects[0].1, 0);
    assert_eq!(
        app.hits.pane_rects[1].height,
        body.height + field.height + 1
    );
    assert!(app.update(key(KeyCode::Char('a'), KeyModifiers::NONE)).iter().any(|effect| matches!(effect, Effect::ForwardKey { tmux_name, .. } if tmux_name == "corral-codex-preview-test")));
}

#[test]
fn resuming_stale_pi_session_never_shows_green_dot_or_clobbers_mtime() {
    let mut app = make_demo_app();
    let stale_key = "pi:stale-old-01".to_string();
    let old_mtime = 1_700_000_000.0;
    app.data.sessions.insert(
        stale_key.clone(),
        data::SessionItem {
            key: stale_key.clone(),
            runtime: "pi".into(),
            id: "stale-old-01".into(),
            path: "/tmp/stale-old-01.jsonl".into(),
            cwd: "/Users/dev/webapp".into(),
            project_label: "webapp".into(),
            title: "Stale Pi Session".into(),
            mtime: old_mtime,
            live: false,
            hosted_tmux_name: None,
            loop_count: None,
            first_user_msg: "old question".into(),
            last_user_msg: "old question".into(),
            last_agent_msg: "old answer".into(),
            status_tag: "✅已完成".into(),
            dot: data::AttentionDot::None,
            needs_attention: false,
            completion_id: String::new(),
            terminal_error_retryable: None,
            event_time: None,
            question_token: None,
            delegated_run: None,
        },
    );
    app.data.order.push(stale_key.clone());

    app.update(Action::HostedCreated {
        key: stale_key.clone(),
        pending_key: None,
        tmux_name: "corral-pi-stale-ol".into(),
        runtime: "pi".into(),
        cwd: "/Users/dev/webapp".into(),
        as_split: false,
    });

    let resumed = app.data.sessions.get(&stale_key).unwrap();
    assert!(resumed.live);
    assert_eq!(
        resumed.hosted_tmux_name.as_deref(),
        Some("corral-pi-stale-ol")
    );
    assert_eq!(
        resumed.dot,
        data::AttentionDot::None,
        "opening/resuming a stale Pi session TUI must NEVER pop up a green working dot"
    );
    assert_eq!(
        resumed.mtime, old_mtime,
        "resuming a stale Pi session must preserve its real historical mtime"
    );
    assert_eq!(resumed.status_tag, "✅已完成");

    // Brand-new blank hosted session must also start idle (no green dot until agent actually runs).
    app.update(Action::HostedCreated {
        key: "pi:brandnew01".into(),
        pending_key: None,
        tmux_name: "corral-pi-brandnew".into(),
        runtime: "pi".into(),
        cwd: "/Users/dev/webapp".into(),
        as_split: false,
    });
    let created = app.data.sessions.get("pi:brandnew01").unwrap();
    assert_eq!(created.dot, data::AttentionDot::None);
    assert_eq!(created.status_tag, "");
}

#[test]
fn preview_resume_composer_preserves_a_transcript_row_in_short_windows() {
    let mut app = make_demo_app();
    app.open_single_pane("cursor:demo-csv", false);
    for (height, expected_min_transcript, expected_composer_count) in [(5, 2, 0), (7, 1, 1)] {
        let mut term = Terminal::new(TestBackend::new(120, height)).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        assert!(app.hits.pane_rects[0].height >= expected_min_transcript);
        assert_eq!(app.hits.chat_composer_rects.len(), expected_composer_count);
    }
}

#[test]
fn preview_resume_row_is_absent_from_external_live_and_launch_states() {
    let mut app = make_demo_app();
    let mut term = Terminal::new(TestBackend::new(120, 26)).unwrap();
    let draw = |term: &mut Terminal<TestBackend>, app: &mut AppState| {
        term.draw(|f| {
            ui::render(f, app);
        })
        .unwrap();
        assert!(app.hits.preview_resume_rects.is_empty());
    };
    app.open_single_pane("antigravity:demo-rate", false);
    draw(&mut term, &mut app);
    app.open_single_pane("cursor:demo-csv", false);
    app.panes[0].pending_launch = true;
    draw(&mut term, &mut app);
    app.panes[0].pending_launch = false;
    app.panes[0].startup_failure = Some((Some(1), Vec::new()));
    draw(&mut term, &mut app);
}

#[test]
fn double_clicking_resizer_resets_sidebar_width_to_default() {
    let mut app = make_demo_app();
    app.sidebar_width = 56;
    let backend = TestBackend::new(120, 30);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let rx = app.hits.resizer_rect.x;
    let ry = app.hits.resizer_rect.y + 2;
    let down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rx,
        row: ry,
        modifiers: KeyModifiers::NONE,
    };
    app.update(Action::Mouse(down));
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: rx,
        row: ry,
        modifiers: KeyModifiers::NONE,
    }));
    app.update(Action::Mouse(down));
    assert_eq!(app.sidebar_width, 39);
    assert!(!app.dragging_resizer);
}

#[test]
fn ctrl_f_and_ctrl_p_intercept_globally_inside_live_pane() {
    let mut app = make_demo_app();
    app.panes[0].tmux_name = Some("corral-claude-live".into());
    app.base_focus = crate::app::state::BaseFocus::Pane(0);

    // Ctrl+P toggles pin even while focused in a live pane
    let was_pinned = app.data.pinned_sessions.contains_key("claude:demo-login");
    let effects_p = app.update(key(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert!(!effects_p
        .iter()
        .any(|e| matches!(e, Effect::ForwardKey { .. })));
    assert_ne!(
        app.data.pinned_sessions.contains_key("claude:demo-login"),
        was_pinned
    );

    // Ctrl+F opens Search modal even while focused in a live pane
    let effects_f = app.update(key(KeyCode::Char('f'), KeyModifiers::CONTROL));
    assert!(!effects_f
        .iter()
        .any(|e| matches!(e, Effect::ForwardKey { .. })));
    assert!(matches!(app.top_modal(), Some(Modal::Search { .. })));
}

#[test]
fn delete_failed_rolls_back_session_and_clears_tombstone() {
    let mut app = make_demo_app();
    let orig = app.data.sessions.get("claude:demo-login").unwrap().clone();
    app.open_delete_modal();
    app.update(key(KeyCode::Char('x'), KeyModifiers::NONE));
    assert!(app.tombstones.contains("claude:demo-login"));
    assert!(!app.data.sessions.contains_key("claude:demo-login"));

    app.update(Action::DeleteFailed {
        sessions: vec![orig],
        error: "permission denied".into(),
    });
    assert!(!app.tombstones.contains("claude:demo-login"));
    assert!(app.data.sessions.contains_key("claude:demo-login"));
    assert!(app
        .status_toast
        .as_deref()
        .unwrap_or("")
        .contains("permission denied"));
}

#[test]
fn workspace_reloaded_migrates_provisional_key_and_falls_back_dead_pane() {
    let mut app = make_demo_app();
    app.panes[0].session_key = "claude:prov-1".into();
    app.panes[0].tmux_name = Some("corral-claude-live-1".into());

    let (mut fresh, _, _) = data::build_demo_workspace();
    fresh
        .sessions
        .get_mut("claude:demo-login")
        .unwrap()
        .hosted_tmux_name = Some("corral-claude-live-1".into());
    app.update(Action::WorkspaceReloaded(fresh));
    assert_eq!(app.panes[0].session_key, "claude:demo-login");
    assert_eq!(
        app.panes[0].tmux_name.as_deref(),
        Some("corral-claude-live-1")
    );

    // When tmux disappears and pane is not restarting, falls back to preview
    let (mut dead_ws, _, _) = data::build_demo_workspace();
    dead_ws
        .sessions
        .get_mut("claude:demo-login")
        .unwrap()
        .hosted_tmux_name = None;
    app.update(Action::WorkspaceReloaded(dead_ws));
    assert!(app.panes[0].tmux_name.is_none());
}

#[test]
fn hud_filters_injected_prompts_and_space_multiselect_enforces_same_project() {
    assert!(crate::ui::pane::is_injected_user_prompt(
        "<skill>foo</skill>"
    ));
    assert!(crate::ui::pane::is_injected_user_prompt(
        "  <turn_aborted>x"
    ));
    assert!(crate::ui::pane::is_injected_user_prompt(
        "Briefly inform the user"
    ));
    assert!(!crate::ui::pane::is_injected_user_prompt(
        "Fix the fork session bug"
    ));

    let mut app = make_demo_app();
    let keys = app.visible_session_keys();
    assert!(keys.len() >= 2);
    // Force first two visible sessions to have different projects
    app.data.sessions.get_mut(&keys[0]).unwrap().cwd = "/tmp/proj-a".into();
    app.data.sessions.get_mut(&keys[1]).unwrap().cwd = "/tmp/proj-b".into();
    app.base_focus = crate::app::state::BaseFocus::Sidebar;
    app.update(key(KeyCode::Char(' '), KeyModifiers::NONE));
    assert_eq!(app.multi_selected.len(), 1);
    app.update(key(KeyCode::Down, KeyModifiers::NONE));
    app.update(key(KeyCode::Char(' '), KeyModifiers::NONE));
    assert_eq!(app.multi_selected.len(), 1);
    assert!(app
        .status_toast
        .as_deref()
        .unwrap_or("")
        .contains("same project"));
}
