use super::*;

#[test]
fn subswap_quotas_modal_entry_points_scrolling_refresh_and_swr_work() {
    use crate::app::modal::{PluginRow, PluginRowKind};
    use crate::app::state::FooterAction;
    use crate::infra::quotas::{demo_quotas_snapshot, QuotaFetchResult, SUBSWAP_INSTALL_CMD};

    let mut app = make_demo_app();
    app.is_demo = false;
    app.quotas_available = false;

    // 1. When subswap plugin is disabled/absent, footer hides Quotas button and Settings has 3 rows
    let backend = TestBackend::new(120, 34);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert!(
        !app.hits
            .footer_item_rects
            .iter()
            .any(|(_, a)| matches!(a, FooterAction::Quotas)),
        "Quotas button must stay hidden when subswap plugin is disabled"
    );

    // 2. Enabling subswap via PluginsLoaded flips quotas_available on
    app.update(Action::PluginsLoaded {
        rows: vec![PluginRow {
            kind: PluginRowKind::Installed,
            name: "subswap".into(),
            version: "0.1.1".into(),
            description: "Read-only Subswap quota monitoring".into(),
            enabled: true,
            commands: vec!["quotas".into()],
            status: "ready".into(),
            entrypoint: "/tmp/corral-subswap".into(),
        }],
        status: "1 installed".into(),
    });
    assert!(app.quotas_available);

    // 3. Footer now shows clickable ◎ Quotas button with Pointer shape; clicking opens Modal::Quotas
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let (q_rect, _) = app
        .hits
        .footer_item_rects
        .iter()
        .copied()
        .find(|(_, a)| matches!(a, FooterAction::Quotas))
        .expect("Footer should render clickable Quotas item when subswap is enabled");
    assert_eq!(
        resolve_pointer_shape(&app, q_rect.x, q_rect.y),
        PointerShape::Pointer
    );
    let click_eff = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: q_rect.x,
        row: q_rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(matches!(app.top_modal(), Some(Modal::Quotas { scroll: 0 })));
    assert!(click_eff
        .iter()
        .any(|e| matches!(e, Effect::LoadQuotas { refresh: false })));

    // 4. Cold not-installed error renders install command and 'c' copies it
    app.quotas_snapshot = None;
    app.update(Action::QuotasLoaded(QuotaFetchResult::Unavailable {
        reason: "subswap_not_installed".into(),
        message: "subswap CLI not found".into(),
    }));
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let screen_err: String = (0..34)
        .map(|y| {
            (0..120)
                .map(|x| term.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        screen_err.contains(SUBSWAP_INSTALL_CMD),
        "Not-installed state must show install command"
    );
    let copy_eff = app.update(key(KeyCode::Char('c'), KeyModifiers::NONE));
    assert!(copy_eff
        .iter()
        .any(|e| matches!(e, Effect::CopyClipboard(s) if s == SUBSWAP_INSTALL_CMD)));

    // 5. Ready snapshot renders providers, multi-pool Antigravity, remaining %, and resets
    let snap = demo_quotas_snapshot();
    app.update(Action::QuotasLoaded(QuotaFetchResult::Ready(snap)));
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let screen_ok: String = (0..34)
        .map(|y| {
            (0..120)
                .map(|x| term.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(screen_ok.contains("Account Quotas"));
    assert!(screen_ok.contains("Antigravity"));
    assert!(screen_ok.contains("Gemini"));
    assert!(screen_ok.contains("Claude/GPT"));
    assert!(
        screen_ok.contains("93%"),
        "7% used must display as 93% remaining"
    );
    assert!(
        screen_ok.contains("4%"),
        "96% used must display as 4% remaining"
    );
    assert!(screen_ok.contains("Codex"));
    assert!(screen_ok.contains("metered"));

    // Verify strict vertical column alignment across multi-pool Antigravity & single-pool Codex
    let pct_col = |needle: &str| -> usize {
        screen_ok
            .lines()
            .find_map(|line| {
                line.find(needle)
                    .map(|byte_idx| line[..byte_idx].chars().count() + needle.chars().count())
            })
            .unwrap_or_else(|| panic!("expected {needle} in rendered Quotas modal"))
    };
    let col_93 = pct_col("93%");
    let col_4 = pct_col("4%");
    let col_97 = pct_col("97%");
    let col_0 = pct_col("0%");
    assert_eq!(col_93, col_4, "Multi-pool rows must align % column");
    assert_eq!(col_93, col_97, "Antigravity and Codex must align % column");
    assert_eq!(col_97, col_0, "Active and standby rows must align % column");

    // 6. Background refresh failure preserves cached snapshot (calm SWR)
    let ref_eff = app.update(key(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(ref_eff
        .iter()
        .any(|e| matches!(e, Effect::LoadQuotas { refresh: true })));
    app.update(Action::QuotasLoaded(QuotaFetchResult::Unavailable {
        reason: "error".into(),
        message: "transient timeout".into(),
    }));
    assert!(app.quotas_snapshot.is_some());
    assert!(app.quotas_error.is_none());

    // 7. Scrolling via keyboard & mouse wheel clamps within bounds on a compact terminal
    let small_backend = TestBackend::new(90, 18);
    let mut small_term = Terminal::new(small_backend).unwrap();
    small_term
        .draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
    assert!(app.quotas_max_scroll > 0);
    app.update(key(KeyCode::Down, KeyModifiers::NONE));
    assert!(matches!(app.top_modal(), Some(Modal::Quotas { scroll: 1 })));
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 45,
        row: 9,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(matches!(app.top_modal(), Some(Modal::Quotas { scroll: s }) if *s > 1));
    app.update(key(KeyCode::Home, KeyModifiers::NONE));
    assert!(matches!(app.top_modal(), Some(Modal::Quotas { scroll: 0 })));

    // 8. Esc closes Quotas; Settings row 3 opens Quotas; Plugins 'o' opens Quotas
    app.update(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.modals.is_empty());

    app.update(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
    assert!(matches!(
        app.top_modal(),
        Some(Modal::Settings { cursor: 0 })
    ));
    for _ in 0..6 {
        app.update(key(KeyCode::Down, KeyModifiers::NONE));
    }
    assert!(matches!(
        app.top_modal(),
        Some(Modal::Settings { cursor: 6 })
    ));
    app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(app.top_modal(), Some(Modal::Quotas { .. })));
    app.update(key(KeyCode::Esc, KeyModifiers::NONE));

    app.modals.push(Modal::Plugins {
        rows: vec![PluginRow {
            kind: PluginRowKind::Installed,
            name: "subswap".into(),
            version: "0.1.1".into(),
            description: "Read-only Subswap quota monitoring".into(),
            enabled: true,
            commands: vec!["quotas".into()],
            status: "ready".into(),
            entrypoint: "/tmp/corral-subswap".into(),
        }],
        cursor: 0,
        pending_remove: None,
        status: "1 installed".into(),
    });
    app.update(key(KeyCode::Char('o'), KeyModifiers::NONE));
    assert!(matches!(app.top_modal(), Some(Modal::Quotas { .. })));
}

#[test]
fn subswap_quotas_model_prunes_expired_windows_and_renders_zh_light_theme() {
    use crate::core::i18n::UiLang;
    use crate::infra::quotas::{demo_quotas_snapshot, QuotaWindow};

    let mut snap = demo_quotas_snapshot();
    let past = (chrono::Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
    snap.accounts[2].quotas.push(QuotaWindow {
        provider: "codex".into(),
        account_id: "primary@example.com".into(),
        window: "20d".into(),
        used: 80.0,
        limit: 100.0,
        reset_at: Some(past),
        status: "ok".into(),
        note: None,
    });
    let codex_accounts = snap.accounts_for_provider("codex", chrono::Utc::now());
    assert_eq!(
        codex_accounts[0].quotas.len(),
        2,
        "Expired reset window must be pruned"
    );

    let mut app = make_demo_app();
    app.palette = Palette::light();
    app.lang = UiLang::Zh;
    app.quotas_available = true;
    app.quotas_snapshot = Some(snap);
    app.modals.push(Modal::Quotas { scroll: 0 });

    let backend = TestBackend::new(110, 30);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let buf = term.backend().buffer();
    let screen: String = (0..30u16)
        .map(|y| {
            let mut row = String::new();
            let mut x = 0u16;
            while x < 110 {
                let sym = buf[(x, y)].symbol();
                row.push_str(sym);
                x = x.saturating_add(unicode_width::UnicodeWidthStr::width(sym).max(1) as u16);
            }
            row
        })
        .collect::<Vec<_>>()
        .join("\n");
    if let Ok(dir) = std::env::var("CORRAL_DUMP_QUOTAS_SVG_DIR") {
        let light_svg = render_buffer_to_svg(buf, 110, 30, &app.palette);
        let _ = std::fs::write(format!("{dir}/quotas-light-zh.svg"), light_svg);
        app.palette = Palette::dark();
        app.lang = UiLang::En;
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let dark_svg = render_buffer_to_svg(term.backend().buffer(), 110, 30, &app.palette);
        let _ = std::fs::write(format!("{dir}/quotas-dark-en.svg"), dark_svg);
    }
    assert!(screen.contains("账号额度"));
    assert!(screen.contains("按量计费"));
    assert!(screen.contains("自动切换 99%"));
}

#[test]
fn chat_mode_renders_tool_capsule_and_opens_two_level_tool_activity_modal() {
    let mut app = make_demo_app();
    assert!(!app.show_agent_activity);
    app.show_agent_activity = true;
    app.open_single_pane("claude:demo-auth", true);
    app.base_focus = crate::app::state::BaseFocus::Pane(0);
    for tool in app
        .conversations
        .get_mut("claude:demo-login")
        .unwrap()
        .iter_mut()
        .flat_map(|m| m.tools.iter_mut())
    {
        tool.status = "failed".into();
        tool.output = "FAIL auth\n- old lock\n+ new lock".into();
    }

    let mut term = Terminal::new(TestBackend::new(120, 34)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    assert!(app.panes[0].is_chat_view());
    assert!(
        !app.panes[0].chat_tool_groups.is_empty(),
        "demo auth conversation should render collapsed tool-call capsule(s)"
    );
    assert!(
        !app.hits.chat_tool_capsule_rects.is_empty(),
        "visible tool capsule should register clickable hit rect"
    );
    let buf = term.backend().buffer();
    let (capsule_rect, _, _) = app.hits.chat_tool_capsule_rects[0];
    let capsule_row: String = (capsule_rect.x..capsule_rect.right())
        .map(|x| buf[(x, capsule_rect.y)].symbol())
        .collect();
    assert!(
        capsule_row.contains("step") && capsule_row.contains('▸') && !capsule_row.contains('·'),
        "tool capsule should show only minimal 'N steps ▸' without tool breakdown: {capsule_row:?}"
    );
    let glyph_x = (capsule_rect.x..capsule_rect.right())
        .find(|&x| buf[(x, capsule_rect.y)].symbol() == "⚠")
        .expect("warning glyph");
    assert_eq!(buf[(glyph_x, capsule_rect.y)].fg, app.palette.muted);

    // Clicking a tool capsule opens Modal::ToolActivity at Level 1 (list)
    let (cap_rect, pane_idx, _group_idx) = app.hits.chat_tool_capsule_rects[0];
    assert_eq!(pane_idx, 0);
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: cap_rect.x + 1,
        row: cap_rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(matches!(
        app.top_modal(),
        Some(Modal::ToolActivity {
            selected_idx: None,
            ..
        })
    ));
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let modal = app.hits.modal_rect;
    let buf = term.backend().buffer();
    let glyph_row = (modal.y..modal.bottom())
        .find(|&y| (modal.x..modal.right()).any(|x| buf[(x, y)].symbol() == "⚠"))
        .expect("warning glyph row");
    let glyph_x = (modal.x..modal.right())
        .find(|&x| buf[(x, glyph_row)].symbol() == "⚠")
        .unwrap();
    assert_eq!(buf[(glyph_x, glyph_row)].fg, app.palette.muted);

    // Enter drills into Level 2 (detail)
    app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        app.top_modal(),
        Some(Modal::ToolActivity {
            selected_idx: Some(0),
            ..
        })
    ));
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let modal = app.hits.modal_rect;
    let buf = term.backend().buffer();
    let find = |needle: &str| {
        (modal.y..modal.bottom()).find_map(|y| {
            let row: String = (modal.x..modal.right())
                .map(|x| buf[(x, y)].symbol())
                .collect();
            let i = row.find(needle)?;
            Some((modal.x + row[..i].chars().count() as u16, y))
        })
    };
    let (x, y) = find("Output").expect("Output heading");
    assert_eq!(buf[(x, y)].fg, app.palette.primary);
    let (x, y) = find("FAIL auth").expect("normal output");
    assert_eq!(buf[(x, y)].fg, app.palette.foreground);
    let (x, y) = find("- old lock").expect("removed line");
    assert_eq!(buf[(x, y)].fg, app.palette.error);
    let (x, y) = find("+ new lock").expect("added line");
    assert_eq!(buf[(x, y)].fg, app.palette.success);

    // Esc returns from Level 2 to Level 1; second Esc closes modal
    app.update(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(
        app.top_modal(),
        Some(Modal::ToolActivity {
            selected_idx: None,
            ..
        })
    ));
    app.update(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.top_modal().is_none());
}

#[test]
fn chat_and_tui_toggle_via_footer_click_and_settings_persistence() {
    let mut app = make_demo_app();
    app.is_demo = false;
    app.read_only = false;
    app.panes[0].tmux_name = Some("corral-claude-demo".into());

    let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    // Wide pane renders segmented [ Chat │ >_ TUI ] toggle with 2 clickable rects
    assert_eq!(app.hits.pane_mode_toggle_rects.len(), 2);
    let tui_rect = app
        .hits
        .pane_mode_toggle_rects
        .iter()
        .find(|(_, _, m)| *m == data::PaneViewMode::Terminal)
        .unwrap()
        .0;
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: tui_rect.x + 1,
        row: tui_rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.panes[0].is_terminal_view());

    // FTUE defaults hide Agent activity; Settings toggles Default view (row 2) and Agent activity (row 3)
    assert!(!app.show_agent_activity);
    app.update(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
    app.update(key(KeyCode::Down, KeyModifiers::NONE));
    app.update(key(KeyCode::Down, KeyModifiers::NONE));
    let eff_view = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.default_pane_mode, data::PaneViewMode::Terminal);
    assert!(eff_view
        .iter()
        .any(|e| matches!(e, Effect::SetDefaultPaneMode(data::PaneViewMode::Terminal))));

    app.update(key(KeyCode::Down, KeyModifiers::NONE));
    let eff_act = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.show_agent_activity);
    assert!(eff_act
        .iter()
        .any(|e| matches!(e, Effect::SetShowAgentActivity(true))));

    // Row 4 toggles Auto-collapse completed steps (defaults to true)
    assert!(app.auto_collapse_completed_turns);
    app.update(key(KeyCode::Down, KeyModifiers::NONE));
    let eff_fold = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!app.auto_collapse_completed_turns);
    assert!(eff_fold
        .iter()
        .any(|e| matches!(e, Effect::SetAutoCollapseCompletedTurns(false))));
}

#[test]
fn ftue_empty_layout_defaults_to_chat_and_hides_agent_activity() {
    let dir = std::env::temp_dir().join(format!("corral-tui-ftue-layout-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = SidebarLayoutDb::new(dir.join("sidebar-layout.sqlite3"));
    db.set_sidebar_width(39);

    let mut ws = data::WorkspaceData::default();
    db.load_into(&mut ws);
    assert_eq!(ws.default_pane_mode, data::PaneViewMode::Chat);
    assert!(!ws.show_agent_activity);

    let mut app = make_demo_app();
    assert_eq!(app.default_pane_mode, data::PaneViewMode::Chat);
    assert!(!app.show_agent_activity);
    app.open_single_pane("claude:demo-auth", true);
    assert!(app.panes[0].is_chat_view());

    let mut term = Terminal::new(TestBackend::new(120, 34)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert!(app.panes[0].chat_tool_groups.is_empty());
    assert!(app.hits.chat_tool_capsule_rects.is_empty());

    // Shell panes remain pure terminals even when Chat is the default view.
    app.is_demo = false;
    app.update(Action::HostedCreated {
        key: "shell:ftue".into(),
        pending_key: None,
        tmux_name: "corral-shell-ftue".into(),
        runtime: "shell".into(),
        cwd: "/tmp".into(),
        as_split: true,
    });
    let shell = app
        .panes
        .iter()
        .find(|p| p.session_key == "shell:ftue")
        .expect("shell pane mounted");
    assert!(shell.is_terminal_view());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn saved_layout_settings_override_ftue_defaults() {
    let dir = std::env::temp_dir().join(format!("corral-tui-saved-layout-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = SidebarLayoutDb::new(dir.join("sidebar-layout.sqlite3"));

    db.set_default_pane_mode(data::PaneViewMode::Terminal);
    db.set_show_agent_activity(true);

    let mut ws = data::WorkspaceData::default();
    db.load_into(&mut ws);
    assert_eq!(ws.default_pane_mode, data::PaneViewMode::Terminal);
    assert!(ws.show_agent_activity);

    let (mut fixture_ws, convs, ansi) = data::build_demo_workspace();
    db.load_into(&mut fixture_ws);
    let mut installed = HashMap::new();
    for rt in ACTIVE_RUNTIMES {
        installed.insert((*rt).to_string(), true);
    }
    let app = AppState::new(
        fixture_ws,
        Palette::dark(),
        convs,
        Some(ansi),
        1.0,
        installed,
        true,
        true,
    );
    assert_eq!(app.default_pane_mode, data::PaneViewMode::Terminal);
    assert!(app.show_agent_activity);

    // Saved off/chat values also override stale in-memory values.
    db.set_default_pane_mode(data::PaneViewMode::Chat);
    db.set_show_agent_activity(false);
    let mut ws_off = data::WorkspaceData {
        default_pane_mode: data::PaneViewMode::Terminal,
        show_agent_activity: true,
        ..Default::default()
    };
    db.load_into(&mut ws_off);
    assert_eq!(ws_off.default_pane_mode, data::PaneViewMode::Chat);
    assert!(!ws_off.show_agent_activity);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn chat_hud_stays_single_row_and_resets_across_tui_roundtrip_and_wraps_inline_code() {
    let mut app = make_demo_app();
    let first_key = app.panes[0].session_key.clone();
    app.conversations
        .entry(first_key.clone())
        .or_default()
        .push(data::ConversationMessage {
            role: "assistant".into(),
            text: "Demo chat reply received: `请帮我检查一下跨行代码样式`".into(),
            timestamp: None,
            ..Default::default()
        });

    // 1. Default Chat view starts with HUD collapsed as a compact 1-row pill (no First/Latest rows)
    assert!(app.panes[0].is_chat_view());
    assert!(!app.panes[0].hud_expanded);
    let backend = TestBackend::new(120, 36);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let wide_txt: String = term
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(wide_txt.contains("prompts"));
    assert!(
        !wide_txt.contains("Your prompts ("),
        "Chat mode must not auto-expand Your prompts HUD"
    );
    assert!(
        !wide_txt.contains("First "),
        "Collapsed Chat HUD must render as a compact 1-row pill without First/Latest rows"
    );

    // 2. Roundtrip Chat -> TUI -> Chat resets hud_expanded back to false (unless pinned)
    let mut eff = Vec::new();
    app.set_pane_view_mode(0, data::PaneViewMode::Terminal, &mut eff);
    assert!(app.panes[0].hud_expanded);
    app.set_pane_view_mode(0, data::PaneViewMode::Chat, &mut eff);
    assert!(!app.panes[0].hud_expanded);

    // 3. Narrow 64x22 pane forces collapsed HUD even if overridden AND wraps inline CJK code without leaking backticks
    app.hud_overrides.insert(first_key, true);
    let narrow_backend = TestBackend::new(64, 22);
    let mut narrow_term = Terminal::new(narrow_backend).unwrap();
    narrow_term
        .draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
    let narrow_txt: String = narrow_term
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        !narrow_txt.contains("Your prompts ("),
        "Ultra-narrow pane must never render expanded HUD overlay"
    );
    assert!(
        !narrow_txt.contains('`'),
        "Wrapped inline code spans must not leak raw backticks: {narrow_txt}"
    );
}

#[test]
fn chat_user_bubble_restores_half_padding_and_selection_stays_on_text() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let keys: Vec<String> = app
        .data
        .sessions
        .iter()
        .take(3)
        .map(|(k, _)| k.clone())
        .collect();
    assert!(keys.len() >= 3, "demo app should have at least 3 sessions");
    let (k1, k2, k3) = (keys[0].clone(), keys[1].clone(), keys[2].clone());
    app.conversations.insert(
        k3.clone(),
        vec![
            crate::infra::data::ConversationMessage {
                role: "user".into(),
                text: "帮我设计和实现".into(),
                timestamp: None,
                ..Default::default()
            },
            crate::infra::data::ConversationMessage {
                role: "assistant".into(),
                text: "好的，我先梳理架构方案。".into(),
                timestamp: None,
                ..Default::default()
            },
        ],
    );
    // 3-pane split on 120 cols -> each pane col_w <= 40 (previously fell back to left-align!)
    app.open_group_panes_focus(&[k1, k2, k3], None, false);
    let mut term = Terminal::new(TestBackend::new(120, 26)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    let pane_lines = &app.panes[2].rendered_plain_lines;
    let body_idx = pane_lines
        .iter()
        .position(|l| l.contains("帮我设计和实现"))
        .expect("user message should be visible");
    let response_idx = pane_lines
        .iter()
        .position(|l| l.contains("好的，我先梳理架构方案。"))
        .expect("assistant message should be visible");
    assert!(pane_lines[body_idx - 1].trim().starts_with('▗'));
    assert!(pane_lines[body_idx - 1].trim().ends_with('▖'));
    assert!(pane_lines[body_idx + 1].trim().starts_with('▝'));
    assert!(pane_lines[body_idx + 1].trim().ends_with('▘'));
    assert!(pane_lines[body_idx + 2].trim().is_empty());
    assert_eq!(response_idx, body_idx + 3, "bubble padding plus gap");

    let leading_spaces = pane_lines[body_idx]
        .chars()
        .take_while(|&c| c == ' ')
        .count();
    let area = app.hits.pane_rects[2];
    let line_w = unicode_width::UnicodeWidthStr::width(pane_lines[body_idx].as_str());
    assert!(leading_spaces > 3 && line_w >= (area.width as usize).saturating_sub(2));
    app.selection = Some(TextSelection {
        pane_idx: 2,
        start: (0, (body_idx - 1) as u16),
        end: (area.width - 1, response_idx as u16),
    });
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let buf = term.backend().buffer();
    let body_y = area.y + body_idx as u16;
    let left = area.x + leading_spaces as u16;
    assert_eq!(buf[(left, body_y)].symbol(), "帮");
    assert_eq!(buf[(left, body_y)].bg, app.palette.selection_bg);
    assert_ne!(buf[(left - 1, body_y)].bg, app.palette.selection_bg);
    assert_ne!(buf[(area.x, body_y)].bg, app.palette.selection_bg);
    let bubble_width = 4 + unicode_width::UnicodeWidthStr::width("帮我设计和实现");
    for (y, glyph) in [(body_y - 1, "▄"), (body_y + 1, "▀")] {
        for x in (left - 1)..(left - 2 + bubble_width as u16 - 1) {
            let cell = &buf[(x, y)];
            assert_eq!(cell.symbol(), glyph, "padding cell {x},{y}");
            assert_eq!(cell.fg, app.palette.chat_user_bg, "padding {x},{y}");
            assert_eq!(cell.bg, app.palette.background, "outside padding {x},{y}");
        }
    }
    assert_eq!(buf[(left, body_y + 2)].symbol(), " ");
    assert_eq!(buf[(left, body_y + 2)].bg, app.palette.background);

    // Start on the second terminal cell of the first CJK glyph.
    app.selection = Some(TextSelection {
        pane_idx: 2,
        start: (left - area.x + 1, body_idx as u16),
        end: (left - area.x + 1, body_idx as u16),
    });
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert_eq!(
        term.backend().buffer()[(left, body_y)].bg,
        app.palette.selection_bg
    );
}

#[test]
fn chat_messages_keep_body_gaps_without_stacking_user_caps() {
    let mut app = make_demo_app();
    let key = "pi:demo-bench";
    app.open_single_pane(key, false);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    let messages = [
        ("user", "User one"),
        ("assistant", "```\n```"),
        ("user", "User two"),
        ("assistant", "```\n```\n  \nAgent one"),
        ("assistant", "Agent two"),
        ("user", "User three"),
    ];
    app.conversations.insert(
        key.into(),
        messages
            .iter()
            .map(|&(role, t)| data::ConversationMessage::text_only(role, t, None))
            .collect(),
    );
    let mut term = Terminal::new(TestBackend::new(144, 32)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let lines = &app.panes[0].rendered_plain_lines;
    let pane = app.hits.pane_rects[0];
    let buf = term.backend().buffer();
    let blocks: Vec<_> = [
        ("User one", true),
        ("User two", true),
        ("Agent one", false),
        ("Agent two", false),
        ("User three", true),
    ]
    .into_iter()
    .map(|(marker, is_user)| {
        let row = lines
            .iter()
            .position(|line| line.contains(marker))
            .expect(marker);
        let pad = usize::from(is_user);
        (row - pad, row + pad)
    })
    .collect();
    for (pair, external_rows) in blocks.windows(2).zip([0, 1, 1, 1]) {
        let gap = pair[0].1 + 1;
        assert_eq!(pair[1].0, gap + external_rows, "{lines:?}");
        if external_rows == 0 {
            assert!(lines[gap - 1].trim().starts_with('▝'));
            assert!(lines[gap].trim().starts_with('▗'));
        } else {
            assert!(lines[gap].trim().is_empty(), "{lines:?}");
            let y = pane.y + gap as u16;
            for x in (pane.x + 1)..(pane.right() - 1) {
                assert_eq!(buf[(x, y)].symbol(), " ", "gap cell {x},{y}");
                assert_eq!(buf[(x, y)].bg, app.palette.background, "gap {x},{y}");
            }
        }
    }
}

#[test]
fn chat_active_composer_height_and_bottom_stop_share_cjk_layout() {
    let mut app = make_demo_app();
    app.lang = crate::core::i18n::UiLang::En;
    let key = "pi:demo-bench";
    app.open_single_pane(key, false);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.panes[0].chat_sending = true;
    app.base_focus = crate::app::state::BaseFocus::Pane(0);
    let mut term = Terminal::new(TestBackend::new(110, 24)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let rect = app.hits.chat_composer_rects[0].0;
    let single = app.hits.chat_stop_rects[0].0;
    assert_eq!(rect.height, 3);
    assert_eq!(single.y, rect.bottom() - 2);
    let reduced = (single.x - rect.x - 2) as usize;
    let full = (rect.width - 2) as usize;
    let draw = |term: &mut Terminal<TestBackend>, app: &mut AppState, value: String| {
        app.chat_drafts
            .entry(key.into())
            .or_default()
            .set_text_end(value);
        term.draw(|f| {
            ui::render(f, app);
        })
        .unwrap();
    };
    let first = "中".repeat(reduced / 2) + &"a".repeat(reduced % 2);
    // Leave a caret cell on the line; the next CJK glyph must force growth.
    let below = first
        .chars()
        .take(first.chars().count() - 1)
        .collect::<String>();
    draw(&mut term, &mut app, below);
    assert_eq!(app.hits.chat_composer_rects[0].0.height, 3);
    draw(&mut term, &mut app, format!("{first}中"));
    let field = app.hits.chat_composer_rects[0].0;
    let stop = app.hits.chat_stop_rects[0].0;
    assert_eq!(field.height, 4);
    assert_eq!((stop.x, stop.y), (single.x, field.bottom() - 2));
    let buf = term.backend().buffer();
    assert_eq!(buf[(stop.x, field.y + 1)].symbol(), "中");
    draw(&mut term, &mut app, format!("{}中", "a".repeat(full)));
    let field = app.hits.chat_composer_rects[0].0;
    assert_eq!(
        app.hits.chat_composer_cursor,
        Some((field.x + 4, field.bottom() - 2))
    );
    if let Ok(dir) = std::env::var("CORRAL_CHAT_TEST_FRAMES") {
        let svg = render_buffer_to_svg(term.backend().buffer(), 110, 24, &app.palette);
        std::fs::write(format!("{dir}/composer-stop.svg"), svg).unwrap();
    }
}

#[test]
fn chat_pi_model_badge_stays_neutral_until_active_model_is_known() {
    let mut app = make_demo_app();
    app.lang = crate::core::i18n::UiLang::En;
    let key = "pi:demo-bench";
    app.open_single_pane(key, false);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.session_models.insert(key.into(), Default::default());
    let mut term = Terminal::new(TestBackend::new(128, 28)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let (badge, _) = app.hits.pane_model_rects[0];
    let label_at = |term: &Terminal<TestBackend>, badge: ratatui::layout::Rect| {
        (badge.x..badge.right())
            .map(|x| term.backend().buffer()[(x, badge.y)].symbol())
            .collect::<String>()
    };
    assert!(label_at(&term, badge).contains("Model"));
    app.panes[0].tmux_name = Some("pi-cold".into());
    app.update(Action::LiveSnapshot {
        tmux_name: "pi-cold".into(),
        raw_ansi: format!("{}\n\n0.0%/272k (auto)   gpt-5.4 • low", "─".repeat(30)),
        state: crate::infra::tmux::PaneState::default(),
        history_offset: 0,
        gen: 1,
    });
    assert!(app.session_models[key].model.is_none());
    app.update(Action::SessionModelLoaded {
        started: std::time::Instant::now(),
        key: key.into(),
        model: None,
        effort: None,
        catalog: None,
    });
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let (badge, _) = app.hits.pane_model_rects[0];
    assert!(label_at(&term, badge).contains("Model"));

    app.update(Action::SessionModelLoaded {
        started: std::time::Instant::now(),
        key: key.into(),
        model: Some("subswap-codex/gpt-6.3-astra".into()),
        effort: None,
        catalog: None,
    });
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let (badge, _) = app.hits.pane_model_rects[0];
    assert!(label_at(&term, badge).contains("GPT-6.3-astra"));
}

#[test]
fn chat_markdown_table_renders_box_on_wide_and_falls_back_to_list_on_narrow() {
    let mut app = make_demo_app();
    app.lang = crate::core::i18n::UiLang::En;
    let key = "cursor:demo-csv".to_string();
    app.open_single_pane(&key, false);
    app.conversations.insert(
        key,
        vec![crate::infra::data::ConversationMessage {
            role: "assistant".into(),
            text: concat!(
                "| Engine | Format | Notes |
",
                "| :--- | :---: | ---: |
",
                "| **foliate-js** | `EPUB / AZW3` | Best pagination |
",
                "| **pdf.js** | `PDF` | Native canvas |
",
            )
            .into(),
            timestamp: None,
            ..Default::default()
        }],
    );

    // Wide viewport -> rounded box-drawing table
    let mut wide = Terminal::new(TestBackend::new(120, 26)).unwrap();
    wide.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let wide_text = app.panes[0].rendered_plain_lines.join("\n");
    assert!(wide_text.contains('╭') && wide_text.contains('┬') && wide_text.contains('╮'));
    assert!(wide_text.contains('├') && wide_text.contains('┼') && wide_text.contains('┤'));
    assert!(wide_text.contains('╰') && wide_text.contains('┴') && wide_text.contains('╯'));
    assert!(wide_text.contains("foliate-js") && wide_text.contains("EPUB / AZW3"));
    assert!(
        !wide_text.contains("`EPUB"),
        "inline code backticks should be stripped inside cells"
    );

    // Narrow viewport -> automatic vertical key-value list fallback
    let mut narrow = Terminal::new(TestBackend::new(40, 26)).unwrap();
    narrow
        .draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
    let narrow_text = app.panes[0].rendered_plain_lines.join("\n");
    assert!(
        !narrow_text.contains('┬'),
        "narrow pane should fall back from box table to vertical list: {narrow_text}"
    );
    assert!(
        narrow_text.contains("▸ foliate-js") && narrow_text.contains("Format: EPUB / AZW3"),
        "narrow list fallback should show item title and Header: value pairs: {narrow_text}"
    );
}
#[test]
fn chat_bottom_row_displays_model_effort_and_model_picker_switches_it() {
    let mut app = make_demo_app();
    app.lang = crate::core::i18n::UiLang::En;
    let key = app.panes[0].session_key.clone();
    app.base_focus = crate::app::state::BaseFocus::Pane(0);

    let mut term = Terminal::new(TestBackend::new(110, 28)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    let buf = term.backend().buffer();
    let comp = app.hits.chat_composer_rects[0].0;
    let model_row_y = comp.y - 1;
    let model_row_text: String = (0..110).map(|x| buf[(x, model_row_y)].symbol()).collect();
    let pane_bar_text: String = (0..110).map(|x| buf[(x, 26)].symbol()).collect();
    assert!(
        model_row_text.contains("◇")
            && model_row_text.contains("Opus 4.6")
            && model_row_text.contains("High"),
        "composer top-right row should render model & reasoning effort badge (found: {:?}, footer: {:?})",
        model_row_text,
        pane_bar_text
    );
    assert!(
        !pane_bar_text.contains('◇'),
        "pane footer bar must no longer contain the model chip: {:?}",
        pane_bar_text
    );
    assert!(
        !app.hits.pane_model_rects.is_empty(),
        "model badge should register a clickable hit region"
    );
    let (model_hit, _) = app.hits.pane_model_rects[0];
    assert_eq!(model_hit.y, model_row_y);
    assert_eq!(model_hit.right(), comp.right());

    // Press Ctrl+O to open ModelPicker
    let _ = app.update(Action::Key(KeyEvent::new(
        KeyCode::Char('o'),
        KeyModifiers::CONTROL,
    )));
    assert!(
        matches!(
            app.modals.last(),
            Some(crate::app::modal::Modal::ModelPicker { .. })
        ),
        "Ctrl+O in chat mode should open Modal::ModelPicker"
    );

    // Render ModelPicker modal cleanly
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let modal_buf = term.backend().buffer();
    let mut all_text = String::new();
    for y in 0..28 {
        for x in 0..110 {
            all_text.push_str(modal_buf[(x, y)].symbol());
        }
        all_text.push('\n');
    }
    assert!(
        all_text.contains("Model & Reasoning Effort") && all_text.contains("Reasoning"),
        "ModelPicker modal should render title and reasoning effort column"
    );

    // Move down to next model, press Right to focus Reasoning column, Down to change effort, Enter to apply
    let _ = app.update(Action::Key(KeyEvent::new(
        KeyCode::Down,
        KeyModifiers::NONE,
    )));
    let _ = app.update(Action::Key(KeyEvent::new(
        KeyCode::Right,
        KeyModifiers::NONE,
    )));
    let _ = app.update(Action::Key(KeyEvent::new(
        KeyCode::Down,
        KeyModifiers::NONE,
    )));
    let _ = app.update(Action::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert!(app.modals.is_empty(), "Enter should close ModelPicker");
    let updated = app.session_models.get(&key).expect("updated demo model");
    assert!(
        updated.model.as_deref() != Some("claude-opus-4-6")
            || updated.effort.as_deref() != Some("high"),
        "applying ModelPicker should update demo session model/effort"
    );
}

#[test]
fn chat_turn_fold_collapses_completed_turn_and_toggles_inline_via_mouse_and_keyboard() {
    let mut app = make_demo_app();
    app.show_agent_activity = true;
    app.auto_collapse_completed_turns = true;
    app.open_single_pane("claude:demo-auth", true);
    let key_id = app.panes[0].session_key.clone();

    app.conversations.insert(
        key_id.clone(),
        vec![
            data::ConversationMessage {
                role: "user".into(),
                text: "Check auth bug".into(),
                ts_epoch: Some(1_760_000_000.0),
                turn_id: Some(1),
                ..Default::default()
            },
            data::ConversationMessage {
                role: "assistant".into(),
                text: "Reading auth module.".into(),
                ts_epoch: Some(1_760_000_002.0),
                tools: vec![data::ToolCallItem {
                    id: "t1".into(),
                    name: "Read".into(),
                    kind: "read".into(),
                    summary: "Read auth.rs".into(),
                    detail: "auth.rs".into(),
                    status: "ok".into(),
                    output: "ok".into(),
                }],
                turn_id: Some(1),
                phase: Some("commentary".into()),
                ..Default::default()
            },
            data::ConversationMessage {
                role: "assistant".into(),
                text: "Root cause fixed.".into(),
                ts_epoch: Some(1_760_000_018.0),
                turn_id: Some(1),
                phase: Some("final".into()),
                turn_duration_s: Some(18.0),
                ..Default::default()
            },
        ],
    );
    *app.conv_generations.entry(key_id).or_insert(0) += 1;

    let render_text = |app: &mut AppState| -> String {
        let mut term = Terminal::new(TestBackend::new(110, 32)).unwrap();
        term.draw(|f| {
            ui::render(f, app);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let mut s = String::new();
        for y in 0..32 {
            for x in 0..110 {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        s
    };

    // 1. Collapsed by default: centered duration-only hairline divider + final answer visible; commentary hidden.
    let collapsed = render_text(&mut app);
    assert!(collapsed.contains("Root cause fixed."), "{collapsed}");
    assert!(collapsed.contains("Worked for 18s ▸"), "{collapsed}");
    let fold_line = collapsed
        .lines()
        .find(|l| l.contains("Worked for 18s ▸"))
        .expect("collapsed Worked for divider line");
    let (fold_left, fold_right) = fold_line.split_once("Worked for 18s ▸").unwrap();
    assert!(
        fold_left.contains('─') && fold_right.contains('─'),
        "Worked for divider must have flanking hairline rules: {fold_line:?}"
    );
    let left_rules = fold_left.chars().filter(|&c| c == '─').count();
    let right_rules = fold_right.chars().filter(|&c| c == '─').count();
    assert!(
        left_rules.abs_diff(right_rules) <= 1,
        "Worked for divider rules should be centered: {fold_line:?}"
    );
    assert!(!collapsed.contains("update"), "{collapsed}");
    assert!(!collapsed.contains("step"), "{collapsed}");
    assert!(!collapsed.contains("Reading auth module."), "{collapsed}");
    assert_eq!(app.panes[0].chat_turn_folds.len(), 1);
    assert!(!app.panes[0].chat_turn_folds[0].expanded);
    assert!(!app.panes[0].chat_turn_folds[0].is_bottom);
    assert!(!app.hits.chat_turn_fold_rects.is_empty());

    // 2. Clicking fold header expands inline without any left rail, exposing minimal tool capsule and bottom collapse divider.
    let (fold_rect, _, _) = app.hits.chat_turn_fold_rects[0];
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: fold_rect.x + 1,
        row: fold_rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    let expanded = render_text(&mut app);
    assert!(expanded.contains("Reading auth module."), "{expanded}");
    assert!(expanded.contains("Worked for 18s ▾"), "{expanded}");
    let exp_fold_line = expanded
        .lines()
        .find(|l| l.contains("Worked for 18s ▾"))
        .expect("expanded Worked for divider line");
    let (el, er) = exp_fold_line.split_once("Worked for 18s ▾").unwrap();
    assert!(
        el.contains('─') && er.contains('─'),
        "expanded Worked for divider must have flanking hairline rules: {exp_fold_line:?}"
    );
    let collapse_line = expanded
        .lines()
        .find(|l| l.contains("Collapse ▴"))
        .expect("bottom Collapse divider line");
    let (cl, cr) = collapse_line.split_once("Collapse ▴").unwrap();
    assert!(
        cl.contains('─') && cr.contains('─'),
        "bottom Collapse divider must have flanking hairline rules: {collapse_line:?}"
    );
    let step_line = expanded
        .lines()
        .find(|l| l.contains("1 step ▸"))
        .expect("minimal 1 step capsule line");
    assert!(
        !step_line.contains('·') && !step_line.contains("read"),
        "tool capsule must show only '1 step ▸' without tool breakdown: {step_line:?}"
    );
    let pane_text: String = expanded
        .lines()
        .take(25)
        .map(|l| l.chars().skip(40).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!pane_text.contains('│'), "{pane_text}");
    assert_eq!(app.panes[0].chat_turn_folds.len(), 2);
    assert!(app.panes[0].chat_turn_folds[0].expanded);
    assert!(!app.panes[0].chat_turn_folds[0].is_bottom);
    assert!(app.panes[0].chat_turn_folds[1].expanded);
    assert!(app.panes[0].chat_turn_folds[1].is_bottom);
    assert!(!app.panes[0].chat_tool_groups.is_empty());

    // 3. Clicking the bottom collapse control collapses the turn back to the single header row.
    let (bottom_rect, _, _) = app
        .hits
        .chat_turn_fold_rects
        .iter()
        .copied()
        .find(|&(_, _, fi)| fi == 1)
        .expect("bottom collapse hit rect");
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: bottom_rect.x + 1,
        row: bottom_rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    let recollapsed = render_text(&mut app);
    assert!(
        !recollapsed.contains("Reading auth module."),
        "{recollapsed}"
    );
    assert_eq!(app.panes[0].chat_turn_folds.len(), 1);
    assert!(!app.panes[0].chat_turn_folds[0].expanded);

    // 4. Keyboard Tab/Enter reaches the bottom collapse control and collapses it cleanly.
    app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    let reexpanded = render_text(&mut app);
    assert!(reexpanded.contains("Reading auth module."), "{reexpanded}");
    // Tab advances past the header and tool capsule to reach the bottom collapse row.
    let mut reached_bottom = false;
    for _ in 0..4 {
        app.update(key(KeyCode::Tab, KeyModifiers::NONE));
        if let Some(fi) = app.panes[0].chat_selected_turn_fold {
            if app.panes[0].chat_turn_folds[fi].is_bottom {
                reached_bottom = true;
                break;
            }
        }
    }
    assert!(reached_bottom, "Tab should focus bottom collapse button");
    app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    let kb_collapsed = render_text(&mut app);
    assert!(
        !kb_collapsed.contains("Reading auth module."),
        "{kb_collapsed}"
    );
    assert_eq!(app.panes[0].chat_turn_folds.len(), 1);

    // 5. Dual toggle: show_agent_activity = false still folds commentary with duration-only header.
    app.show_agent_activity = false;
    let no_tools = render_text(&mut app);
    assert!(no_tools.contains("Worked for 18s"), "{no_tools}");
    assert!(!no_tools.contains("1 update"), "{no_tools}");
    assert!(!no_tools.contains("1 step"), "{no_tools}");
    assert!(no_tools.contains("Root cause fixed."), "{no_tools}");

    // 6. Dual toggle: auto_collapse = false expands commentary directly without fold header.
    app.auto_collapse_completed_turns = false;
    let always_open = render_text(&mut app);
    assert!(
        always_open.contains("Reading auth module."),
        "{always_open}"
    );
    assert!(always_open.contains("Root cause fixed."), "{always_open}");
    assert!(app.panes[0].chat_turn_folds.is_empty());
}

#[test]
fn sidebar_layout_db_persists_auto_collapse_completed_turns() {
    let dir = std::env::temp_dir().join(format!("corral-tui-autocollapse-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = SidebarLayoutDb::new(dir.join("sidebar-layout.sqlite3"));

    let mut ws = data::WorkspaceData::default();
    db.load_into(&mut ws);
    assert!(ws.auto_collapse_completed_turns);

    db.set_auto_collapse_completed_turns(false);
    db.load_into(&mut ws);
    assert!(!ws.auto_collapse_completed_turns);

    db.set_auto_collapse_completed_turns(true);
    db.load_into(&mut ws);
    assert!(ws.auto_collapse_completed_turns);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn chat_composer_mouse_click_moves_cursor_across_layouts_and_preserves_priorities() {
    use crate::app::state::{BaseFocus, ChatFocus, DraftImage};

    let click_at = |app: &mut AppState, x: u16, y: u16| {
        app.update(Action::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }))
    };

    // 1. Single-line ASCII: start, middle, end, past-end, prompt, border, and insert-at-click
    let mut app = make_demo_app();
    app.lang = crate::core::i18n::UiLang::En;
    let key = "pi:demo-bench";
    app.open_single_pane(key, false);
    app.panes[0].view_mode = data::PaneViewMode::Chat;
    app.panes[0].chat_focus = ChatFocus::Transcript;
    app.base_focus = BaseFocus::Sidebar;
    app.chat_drafts
        .entry(key.into())
        .or_default()
        .set_text_end("hello".into());
    let mut term = Terminal::new(TestBackend::new(110, 24)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let hit = app.hits.chat_composer_hits[0].clone();
    // Clicking 'l' (index 2) from Sidebar/Transcript focuses composer AND moves cursor to byte 2.
    click_at(&mut app, hit.text_x + 2, hit.inner.y);
    assert_eq!(app.base_focus, BaseFocus::Pane(0));
    assert_eq!(app.panes[0].chat_focus, ChatFocus::Composer);
    assert_eq!(app.chat_drafts[key].cursor_byte, 2);
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert_eq!(
        app.hits.chat_composer_cursor,
        Some((hit.text_x + 2, hit.inner.y))
    );
    app.update(Action::Key(KeyEvent::new(
        KeyCode::Char('X'),
        KeyModifiers::NONE,
    )));
    assert_eq!(app.chat_drafts[key].text, "heXllo");
    assert_eq!(app.chat_drafts[key].cursor_byte, 3);
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let hit = app.hits.chat_composer_hits[0].clone();
    // Click on prompt "› " -> byte 0; past-end -> len; top/bottom border -> clamped row
    click_at(&mut app, hit.field.x, hit.inner.y);
    assert_eq!(app.chat_drafts[key].cursor_byte, 0);
    click_at(&mut app, hit.field.right().saturating_sub(1), hit.field.y);
    assert_eq!(app.chat_drafts[key].cursor_byte, "heXllo".len());
    click_at(&mut app, hit.text_x + 1, hit.field.bottom() - 1);
    assert_eq!(app.chat_drafts[key].cursor_byte, 1);

    // 2. Wide CJK + combining marks
    let cjk = "你好e\u{0301}a";
    app.chat_drafts
        .entry(key.into())
        .or_default()
        .set_text_end(cjk.into());
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let hit = app.hits.chat_composer_hits[0].clone();
    click_at(&mut app, hit.text_x + 1, hit.inner.y); // right cell of "你"
    assert_eq!(app.chat_drafts[key].cursor_byte, 0);
    click_at(&mut app, hit.text_x + 3, hit.inner.y); // right cell of "好"
    assert_eq!(app.chat_drafts[key].cursor_byte, 3);
    click_at(&mut app, hit.text_x + 4, hit.inner.y); // "e\u{0301}"
    assert_eq!(app.chat_drafts[key].cursor_byte, 6);
    click_at(&mut app, hit.text_x + 5, hit.inner.y); // "a"
    assert_eq!(app.chat_drafts[key].cursor_byte, 9);

    // 3. Multi-line hard newlines including blank line
    app.chat_drafts
        .entry(key.into())
        .or_default()
        .set_text_end("ab\n\ncd".into());
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let hit = app.hits.chat_composer_hits[0].clone();
    assert_eq!(hit.inner.height, 3);
    click_at(&mut app, hit.text_x + 1, hit.inner.y);
    assert_eq!(app.chat_drafts[key].cursor_byte, 1);
    click_at(&mut app, hit.text_x, hit.inner.y + 1);
    assert_eq!(app.chat_drafts[key].cursor_byte, 3);
    click_at(&mut app, hit.text_x + 1, hit.inner.y + 2);
    assert_eq!(app.chat_drafts[key].cursor_byte, 5);

    // 4. Pasted image prefix clamps clicks on "[image #1] " to byte 0
    {
        let draft = app.chat_drafts.entry(key.into()).or_default();
        draft.clear();
        draft.images.push(DraftImage::Ready("/tmp/a.png".into()));
        draft.text = "hello".into();
        draft.cursor_byte = 5;
    }
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let hit = app.hits.chat_composer_hits[0].clone();
    let prefix_w = crate::app::state::image_labels(1).len() as u16;
    click_at(&mut app, hit.text_x + 3, hit.inner.y);
    assert_eq!(app.chat_drafts[key].cursor_byte, 0);
    click_at(&mut app, hit.text_x + prefix_w + 2, hit.inner.y);
    assert_eq!(app.chat_drafts[key].cursor_byte, 2);

    // 5. Long scrolled draft (>5 visual lines, scroll_top > 0)
    let long_draft = (0..8)
        .map(|i| format!("line{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.chat_drafts
        .entry(key.into())
        .or_default()
        .set_text_end(long_draft.clone());
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let hit = app.hits.chat_composer_hits[0].clone();
    assert_eq!(hit.inner.height, 5);
    // Visible rows should be line3..=line7; clicking col 2 of top visible row lands in "line3"
    let expected_byte = long_draft.find("line3").unwrap() + 2;
    click_at(&mut app, hit.text_x + 2, hit.inner.y);
    assert_eq!(app.chat_drafts[key].cursor_byte, expected_byte);

    // 6. Active [ Stop ] button keeps hit priority; clicking to its left moves cursor
    app.panes[0].chat_sending = true;
    app.chat_drafts
        .entry(key.into())
        .or_default()
        .set_text_end("abc".into());
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let hit = app.hits.chat_composer_hits[0].clone();
    let stop = app.hits.chat_stop_rects[0].0;
    click_at(&mut app, hit.text_x + 1, hit.inner.y);
    assert_eq!(app.chat_drafts[key].cursor_byte, 1);
    assert!(app.panes[0].chat_sending);
    click_at(&mut app, stop.x + 1, stop.y);
    assert_eq!(app.chat_drafts[key].cursor_byte, 1);
    app.panes[0].chat_sending = false;

    // 7. Completion popup: clicking elsewhere in composer moves cursor and closes stale popup
    app.chat_drafts
        .entry(key.into())
        .or_default()
        .set_text_end("hello /ux".into());
    app.refresh_composer_completion(0, &mut Vec::new());
    assert!(app.composer_completion.is_some());
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let hit = app.hits.chat_composer_hits[0].clone();
    click_at(&mut app, hit.text_x + 2, hit.inner.y);
    assert_eq!(app.chat_drafts[key].cursor_byte, 2);
    assert!(
        app.composer_completion.is_none(),
        "clicking away from completion token should dismiss stale popup"
    );

    // Clicking popup item still accepts it instead of moving cursor behind popup
    app.chat_drafts
        .entry(key.into())
        .or_default()
        .set_text_end("/ux".into());
    app.refresh_composer_completion(0, &mut Vec::new());
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let popup_item = app.hits.chat_completion_rects[0].0;
    click_at(&mut app, popup_item.x + 2, popup_item.y);
    assert!(app.composer_completion.is_none());
    assert!(app.chat_drafts[key].text.starts_with('/'));

    // 8. Split panes: clicking pane 1 updates pane 1 cursor without mutating pane 0
    let mut split_app = make_demo_app();
    split_app.lang = crate::core::i18n::UiLang::En;
    let key0 = split_app.panes[0].session_key.clone();
    let key1 = split_app
        .data
        .order
        .iter()
        .find(|k| {
            *k != &key0
                && split_app
                    .data
                    .sessions
                    .get(*k)
                    .is_some_and(|s| !(s.live && s.hosted_tmux_name.is_none()))
        })
        .unwrap()
        .clone();
    split_app.open_group_panes(&[key0.clone(), key1.clone()]);
    for p in &mut split_app.panes {
        p.view_mode = data::PaneViewMode::Chat;
    }
    split_app
        .chat_drafts
        .entry(key0.clone())
        .or_default()
        .set_text_end("first".into());
    split_app
        .chat_drafts
        .entry(key1.clone())
        .or_default()
        .set_text_end("second".into());
    let mut term = Terminal::new(TestBackend::new(140, 24)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut split_app);
    })
    .unwrap();
    let hit1 = split_app
        .hits
        .chat_composer_hits
        .iter()
        .find(|h| h.pane_idx == 1)
        .unwrap()
        .clone();
    click_at(&mut split_app, hit1.text_x + 3, hit1.inner.y);
    assert_eq!(split_app.active_pane_idx, 1);
    assert_eq!(split_app.chat_drafts[&key1].cursor_byte, 3);
    assert_eq!(split_app.chat_drafts[&key0].cursor_byte, "first".len());
}
