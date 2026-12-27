use super::*;

#[test]
fn chat_image_paste_renders_plain_numbered_attachments_and_sends_paths_once() {
    let mut app = make_demo_app();
    app.is_demo = false;
    app.open_single_pane("cursor:demo-csv", true);
    app.base_focus = crate::app::state::BaseFocus::Pane(0);
    let sk = app.panes[0].session_key.clone();
    let sentinel = "␞CORRAL_IMG_BEGIN␞iVBORw0KGgo=␞CORRAL_IMG_END␞";
    let effects = app.update(Action::Paste(sentinel.into()));
    let [Effect::SaveChatImage {
        key: target, id, ..
    }] = effects.as_slice()
    else {
        panic!("expected chat image save")
    };
    assert_eq!(target, &sk);
    let path = "/tmp/.corral-pastes/paste-123.png";
    app.update(Action::Paste("/tmp/.corral-pastes/paste-456.jpg ".into()));
    assert!(!app
        .update(key(KeyCode::Enter, KeyModifiers::NONE))
        .iter()
        .any(|e| matches!(e, Effect::SendChatMessage { .. })));
    app.update(Action::ChatImageSaved {
        key: sk.clone(),
        id: *id,
        result: Ok(path.into()),
    });
    let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let screen = term
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect::<String>();
    assert!(screen.contains("[image #1] [image #2]"));
    assert!(!screen.contains(".corral-pastes"));
    app.update(key(KeyCode::Backspace, KeyModifiers::NONE));
    app.update(Action::Paste("/doc-update @src".into()));
    let effects = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.iter().any(|e| matches!(e, Effect::SendChatMessage { text, .. } if text == &format!("{path} /doc-update @src"))));
    assert!(app.chat_drafts[&sk].images.is_empty());
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let buf = term.backend().buffer();
    let msg = "[image #1] /doc-update @src";
    let cells = buf
        .content
        .windows(msg.len())
        .find(|w| w.iter().map(|c| c.symbol()).collect::<String>() == msg)
        .expect("compact user bubble");
    for c in cells {
        assert_eq!(
            (c.fg, c.bg),
            (app.palette.chat_user_fg, app.palette.chat_user_bg)
        );
        assert!(!c.modifier.contains(ratatui::style::Modifier::BOLD));
    }
}

#[test]
fn paste_sentinel_routes_decoded_image_without_dumping_base64() {
    let mut app = make_demo_app();
    app.panes[0].view_mode = data::PaneViewMode::Terminal;
    app.panes[0].tmux_name = Some("corral-claude-test01".into());
    app.base_focus = crate::app::state::BaseFocus::Pane(0);
    // "iVBORw0KGgo=" decodes to the 8-byte PNG magic header "\x89PNG\r\n\x1a\n"
    let sentinel = format!(
        "{}iVBORw0KGgo={}",
        "\u{241e}CORRAL_IMG_BEGIN\u{241e}", "\u{241e}CORRAL_IMG_END\u{241e}"
    );
    let eff = app.update(Action::Paste(sentinel));
    assert!(
        eff.iter().any(|e| matches!(
            e,
            Effect::ForwardPastedImage { image_bytes, .. } if image_bytes == b"\x89PNG\r\n\x1a\n"
        )),
        "image paste sentinel must emit ForwardPastedImage: {eff:?}"
    );
    assert!(
        !eff.iter().any(|e| matches!(e, Effect::ForwardPaste { .. })),
        "base64 sentinel must not be dumped via ForwardPaste"
    );
}

#[test]
fn prompt_locate_failure_shows_inline_status_without_top_toast_and_cancels_on_key() {
    let mut app = make_demo_app();
    app.base_focus = crate::app::state::BaseFocus::Pane(0);
    let cancel = Arc::new(AtomicBool::new(false));
    app.panes[0].hud_locating = Some((0, std::time::Instant::now()));
    app.panes[0].prompt_cancel = Some(Arc::clone(&cancel));

    // Keystroke inside live pane cancels in-flight prompt locate immediately.
    let _ = app.update(key(KeyCode::Char('a'), KeyModifiers::NONE));
    assert!(cancel.load(Ordering::Relaxed));
    assert!(app.panes[0].hud_locating.is_none());

    // PromptLocateFailed populates inline HUD error and NEVER sets status_toast.
    app.status_toast = None;
    app.update(Action::PromptLocateFailed {
        tmux_name: "__demo_live__".into(),
        prompt_idx: 0,
        reason: "Not in terminal".into(),
    });
    assert!(app.status_toast.is_none());
    assert!(app.panes[0]
        .hud_locate_error
        .as_ref()
        .is_some_and(|(pi, r, _)| *pi == 0 && r == "Not in terminal"));

    // Verify inline error renders inside HUD without a top-bar toast.
    app.panes[0].hud_expanded = true;
    let backend = TestBackend::new(120, 32);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let buf = term.backend().buffer();
    let mut full = String::new();
    for y in 0..32 {
        for x in 0..120 {
            full.push_str(buf[(x, y)].symbol());
        }
        full.push('\n');
    }
    assert!(full.contains("✕ Not in terminal"));

    // Verify 0-based occurrence indexing when clicking a HUD prompt row (including duplicates).
    let sk = app.panes[0].session_key.clone();
    app.panes[0].tmux_name = Some("corral-antigravity-testocc".into());
    app.conversations.insert(
        sk,
        vec![
            data::ConversationMessage {
                role: "user".into(),
                text: "继续".into(),
                timestamp: None,
                ..Default::default()
            },
            data::ConversationMessage {
                role: "user".into(),
                text: "唯一提示词".into(),
                timestamp: None,
                ..Default::default()
            },
            data::ConversationMessage {
                role: "user".into(),
                text: "继续".into(),
                timestamp: None,
                ..Default::default()
            },
        ],
    );
    app.panes[0].view_mode = data::PaneViewMode::Terminal;
    app.hits.hud_prompt_rects = vec![
        (ratatui::layout::Rect::new(10, 5, 20, 1), 0, 0),
        (ratatui::layout::Rect::new(10, 6, 20, 1), 0, 1),
        (ratatui::layout::Rect::new(10, 7, 20, 1), 0, 2),
    ];
    let click_at = |row: u16| {
        Action::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 12,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };
    let eff_unique = app.update(click_at(6));
    assert!(eff_unique.iter().any(|e| matches!(
        e,
        Effect::JumpToPrompt {
            occurrence: 0,
            total: 1,
            prompt_idx: 1,
            ..
        }
    )));
    let eff_dup2 = app.update(click_at(7));
    assert!(eff_dup2.iter().any(|e| matches!(
        e,
        Effect::JumpToPrompt {
            occurrence: 1,
            total: 2,
            prompt_idx: 2,
            ..
        }
    )));

    // Verify 25s locating watchdog clears stuck locating state on Tick.
    let stuck_cancel = Arc::new(AtomicBool::new(false));
    app.panes[0].prompt_cancel = Some(Arc::clone(&stuck_cancel));
    app.panes[0].hud_locating = Some((
        2,
        std::time::Instant::now() - std::time::Duration::from_secs(26),
    ));
    let _ = app.update(Action::Tick);
    assert!(stuck_cancel.load(Ordering::Relaxed));
    assert!(app.panes[0].hud_locating.is_none());
    assert!(app.panes[0].hud_locate_error.is_some());
}

#[test]
fn markdown_preview_preserves_tags_renders_italics_and_attention_header() {
    let mut app = make_demo_app();
    // Keep window unfocused so opening an unread session preserves `Unread` in header.
    app.window_focused = false;
    // Switch pane 0 to a static preview session with rich markdown + XML <tags>.
    let key_static = "codex:demo-review";
    app.open_single_pane(key_static, false);
    app.panes[0].detail_stick_bottom = false;
    app.panes[0].detail_offset = 0;
    app.conversations.insert(
        key_static.into(),
        vec![
            data::ConversationMessage {
                role: "user".into(),
                text: "Check <tag> and *italic* + _word_bar_".into(),
                timestamp: Some("10:15".into()),
                ..Default::default()
            },
            data::ConversationMessage {
                role: "assistant".into(),
                text: "1. First **bold** step\n> quoted note\n```rust\nlet x = 1;\n```".into(),
                timestamp: Some("10:16".into()),
                ..Default::default()
            },
        ],
    );
    let backend = TestBackend::new(140, 30);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let buf = term.backend().buffer();
    let mut full = String::new();
    for y in 0..30 {
        for x in 0..140 {
            full.push_str(buf[(x, y)].symbol());
        }
        full.push('\n');
    }
    assert!(
        full.contains("<tag>"),
        "must not strip HTML/XML tags: {full}"
    );
    assert!(full.contains("italic"));
    assert!(full.contains("_word_bar_"));
    assert!(full.contains("1. First bold step"));
    assert!(
        full.contains(" Chat ") && full.contains(" TUI "),
        "footer should display the text-only Chat/TUI view toggle"
    );
}

#[test]
fn update_toast_renders_and_dismiss_triggers_effect_and_svg_renders_valid_xml() {
    let mut app = make_demo_app();
    app.update(Action::UpdateChecked(Some(infra::updater::UpdateOffer {
        latest: "9.9.9".into(),
        channel: "brew".into(),
        ready: false,
    })));
    let backend = TestBackend::new(120, 30);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let svg = render_buffer_to_svg(term.backend().buffer(), 120, 30, &app.palette);
    assert!(svg.starts_with("<svg "));
    assert!(svg.contains("</svg>"));

    let close_r = app.hits.update_toast_close_rect;
    let toast_r = app.hits.update_toast_rect;
    assert!(close_r.width >= 2);
    assert!(toast_r.width > close_r.width);

    // Clicking the toast opens confirmation, without beginning installation.
    let upgrade_eff = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: toast_r.x + 1,
        row: toast_r.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(upgrade_eff.is_empty());
    assert!(app.update_panel_visible);
    assert!(
        matches!(&app.update_panel, Some(app::updates::UpdatePanel::Confirm(offer))
        if offer.latest == "9.9.9" && offer.channel == "brew")
    );
    app.update(Action::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();

    // Clicking the close button dismisses the toast.
    let eff = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: close_r.x,
        row: close_r.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.update_dismissed);
    assert!(eff
        .iter()
        .any(|e| matches!(e, Effect::DismissUpdate(v) if v == "9.9.9")));

    // Background staging finishing for the same dismissed version must NOT pop toast back up.
    app.update(Action::UpdateChecked(Some(infra::updater::UpdateOffer {
        latest: "9.9.9".into(),
        channel: "brew".into(),
        ready: true,
    })));
    assert!(app.update_dismissed);

    // Discovering a newer version later MUST reset dismiss state and show the new toast.
    app.update(Action::UpdateChecked(Some(infra::updater::UpdateOffer {
        latest: "9.9.10".into(),
        channel: "script".into(),
        ready: true,
    })));
    assert!(!app.update_dismissed);
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let new_toast_r = app.hits.update_toast_rect;
    assert!(new_toast_r.width > 0);
    let upgrade_eff2 = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: new_toast_r.x + 1,
        row: new_toast_r.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(upgrade_eff2.is_empty());
    assert!(app.update_panel_visible);

    // Rendering while update_panel_visible must draw the confirmation panel and register
    // clickable Primary/Secondary button hit regions (regression: missing panel froze mouse UI).
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let mut panel_text = String::new();
    let buf = term.backend().buffer();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            panel_text.push_str(buf[(x, y)].symbol());
        }
        panel_text.push('\n');
    }
    assert!(
        panel_text.contains("Update Corral v9.9.10"),
        "expected update confirmation panel in rendered frame:\n{panel_text}"
    );
    assert!(
        app.hits.update_panel_primary_rect.width > 0,
        "expected clickable primary button rect on update panel"
    );
    assert!(
        app.hits.update_panel_secondary_rect.width > 0,
        "expected clickable secondary button rect on update panel"
    );
    let primary_r = app.hits.update_panel_primary_rect;
    let start = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: primary_r.x,
        row: primary_r.y,
        modifiers: KeyModifiers::NONE,
    }));
    let gate = start
        .into_iter()
        .find_map(|effect| match effect {
            Effect::StartUpdate { offer, gate }
                if offer.latest == "9.9.10" && offer.channel == "script" =>
            {
                Some(gate)
            }
            _ => None,
        })
        .expect("confirmation starts one worker");
    assert!(app
        .update(Action::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE
        )))
        .is_empty());
    app.update(Action::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(gate.cancelled());
    app.update(Action::UpgradeFinished {
        job: gate,
        result: infra::interactive_update::UpdateResult::Cancelled,
    });
    assert!(!app.update_panel_visible);
    assert!(app.update_toast_visible());
}

#[test]
fn startup_failure_banner_renders_and_enter_retries_launch() {
    let mut app = make_demo_app();
    app.is_demo = false;
    let pk = "__pending__:claude:1";
    app.open_pending_pane(pk, "claude", false);
    app.update(Action::HostedFailed {
        pending_key: pk.into(),
        runtime: "claude".into(),
        error: "claude binary exited 1".into(),
    });
    assert!(app.panes[0].startup_failure.is_some());

    let backend = TestBackend::new(100, 26);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let buf = term.backend().buffer();
    let mut full = String::new();
    for y in 0..26 {
        for x in 0..100 {
            full.push_str(buf[(x, y)].symbol());
        }
        full.push('\n');
    }
    assert!(full.contains("claude exited during startup"));
    assert!(full.contains("claude binary exited 1"));

    app.base_focus = crate::app::state::BaseFocus::Pane(0);
    let eff = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        eff.iter()
            .any(|e| matches!(e, Effect::SpawnHosted { runtime, .. } if runtime == "claude")),
        "Enter on startup failure banner should retry SpawnHosted: {eff:?}"
    );
}

#[test]
fn ctrl_t_x_suppressed_in_filter_input_and_sidebar_clear_chip_works() {
    let mut app = make_demo_app();
    app.base_focus = crate::app::state::BaseFocus::FilterInput;
    let eff_t = app.update(key(KeyCode::Char('t'), KeyModifiers::CONTROL));
    assert!(app.modals.is_empty());
    assert!(eff_t.is_empty());
    let eff_x = app.update(key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    assert!(app.modals.is_empty());
    assert!(eff_x.is_empty());

    app.runtime_filters.insert("claude".into());
    let backend = TestBackend::new(120, 30);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let cr = app.hits.agent_clear_rect;
    assert!(cr.width >= 2);
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: cr.x,
        row: cr.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.runtime_filters.is_empty());
}

#[test]
fn sidebar_drag_defers_preview_reflow_preserves_vt_and_skips_noop_drag() {
    let mut app = make_demo_app();
    app.sidebar_width = 39;
    let sk = app.panes[0].session_key.clone();
    app.panes[0].tmux_name = None;
    app.conversations.insert(
        sk,
        vec![crate::infra::data::ConversationMessage {
            role: "assistant".into(),
            text: "A long preview paragraph without inline markdown markers that wraps across lines when resized.".repeat(6),
            timestamp: Some("12:00".into()),
                ..Default::default()
        }],
    );

    let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let initial_cache_w = app.panes[0].preview_cache_width;
    assert!(initial_cache_w > 0);

    let rx = app.hits.resizer_rect.x;
    let ry = app.hits.resizer_rect.y + 2;
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rx,
        row: ry,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.dragging_resizer);

    // Vertical drag with unchanged column should not mark dirty
    app.dirty = false;
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        column: rx,
        row: ry + 3,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(!app.dirty);

    // Horizontal drag changes sidebar_width but defers static preview reflow while dragging
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        column: rx + 10,
        row: ry + 3,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.dirty);
    assert_eq!(app.sidebar_width, 49);
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert_eq!(
        app.panes[0].preview_cache_width, initial_cache_w,
        "preview reflow must be deferred while dragging_resizer is active"
    );

    // Release mouse: next render reflows once to the final pane width
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: rx + 10,
        row: ry + 3,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(!app.dragging_resizer);
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert_eq!(
        app.panes[0].preview_cache_width,
        app.hits.pane_rects[0].width as usize
    );

    // Live VT100: dragging narrower then wider preserves original grid content until release
    app.panes[0].tmux_name = Some("__demo_live__".into());
    app.panes[0].vt.resize(70, 28);
    app.panes[0].vt.clear_all();
    app.panes[0]
        .vt
        .feed(b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ012345");
    app.dragging_resizer = true;
    app.sidebar_width = 65;
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    app.sidebar_width = 30;
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let line0 = app.panes[0].vt.plain_lines()[0].clone();
    assert!(
        line0.contains("ABCDEFGHIJKLMNOPQRSTUVWXYZ012345"),
        "live VT content must not be truncated mid-drag: {line0:?}"
    );
}

#[test]
fn smartlist_toggle_renders_sections_collapse_show_more_and_refresh() {
    use crate::app::modal::PluginRowKind;
    use crate::app::state::{BaseFocus, SidebarRow};
    use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};

    let mut app = make_demo_app();
    app.lang = crate::core::i18n::UiLang::En;
    app.is_demo = false;
    app.read_only = false;
    app.smart_available = true;
    let mut term = Terminal::new(TestBackend::new(110, 32)).unwrap();

    // When smartlist plugin is available, the right chip shows `✦ Smart`
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let chip_row: String = (0..39)
        .map(|x| {
            term.backend()
                .buffer()
                .cell((x, app.hits.focus_chip_rect.y))
                .unwrap()
                .symbol()
                .to_string()
        })
        .collect();
    assert!(
        chip_row.contains("Smart"),
        "expected Smart chip when plugin is available, got: {chip_row:?}"
    );

    // Left-click Smart chip activates smart mode and emits ActivateSmartList
    let fx = app.hits.focus_chip_rect.x + 1;
    let fy = app.hits.focus_chip_rect.y;
    let effects = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: fx,
        row: fy,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.is_smart_mode_active());
    assert!(app.smart_loading);
    assert!(effects
        .iter()
        .any(|e| matches!(e, Effect::ActivateSmartList)));
    assert!(effects
        .iter()
        .any(|e| matches!(e, Effect::SetSmartListEnabled(true))));

    // Deliver a snapshot with 5 members in one group (triggers Show 2 more),
    // 1 absent staging member (must NOT synthesize ghost), and 1 fallback member.
    let now = data::now_epoch();
    let keys: Vec<String> = app.data.order.iter().take(6).cloned().collect();
    assert!(keys.len() >= 6);
    let mk_member = |k: &str, mtime: f64| SmartListMember {
        key: k.to_string(),
        ref_id: k.to_string(),
        title: format!("Title {k}"),
        runtime: "codex".to_string(),
        mtime,
        effective_active_at: mtime,
        live: false,
        attention_kind: "none".to_string(),
        project: "Corral".to_string(),
    };
    let snapshot = SmartListSnapshot {
        schema_version: 1,
        revision: 12,
        generated_at: now,
        session_ttl_seconds: 129600.0,
        staging_new: vec![mk_member("codex:deleted-ghost-session", now)],
        pinned_active: vec![],
        groups: vec![SmartListGroup {
            id: "grp_corral".to_string(),
            name: "Corral Smart".to_string(),
            desc: "Smart list integration".to_string(),
            last_active_at: now - 10.0,
            session_count: 5,
            sessions: vec![
                mk_member(&keys[0], now - 10.0),
                mk_member(&keys[1], now - 20.0),
                mk_member(&keys[2], now - 30.0),
                mk_member(&keys[3], now - 40.0),
                mk_member(&keys[4], now - 50.0),
            ],
            ..Default::default()
        }],
        fallback_recent: vec![mk_member(&keys[5], now - 5.0)],
        sections: None,
        failure_state: None,
    };
    for k in [&keys[3], &keys[4]] {
        if let Some(s) = app.data.sessions.get_mut(k) {
            s.dot = data::AttentionDot::None;
        }
    }
    app.update(Action::SmartListSnapshot {
        snapshot,
        refreshing: false,
    });
    assert!(!app.smart_loading);

    // Ghost staging member must NOT appear; all 5 grp_corral members must render directly
    // without any Show more / SmartShowMore truncation row.
    assert!(
        !app.rows.iter().any(
            |r| matches!(r, SidebarRow::SessionCard { session_key, .. } if session_key == "codex:deleted-ghost-session")
        ),
        "staging_new must never synthesize absent fallback sessions"
    );
    for k in &keys[..5] {
        assert!(
            app.rows.iter().any(
                |r| matches!(r, SidebarRow::SessionCard { session_key, .. } if session_key == k)
            ),
            "all members of an expanded smart group must render directly: missing {k}"
        );
    }

    // Render and verify breathing spacers exist,
    // and every smart group header renders with calm Design A foreground
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert!(
        app.rows.iter().any(|r| matches!(r, SidebarRow::Spacer)),
        "smart list must include breathing spacer rows between headers and cards"
    );
    assert!(
        app.rows.iter().any(|r| matches!(r, SidebarRow::Divider)),
        "smart list must insert full-width horizontal divider rows between smart groups"
    );
    for &(rect, row_idx) in &app.hits.list_row_rects {
        match app.rows.get(row_idx) {
            Some(SidebarRow::SmartSectionHeader { .. }) => {
                let is_sel = row_idx == app.selected_row;
                let title_cell = term.backend().buffer().cell((rect.x + 4, rect.y)).unwrap();
                let expected_fg = if is_sel {
                    app.palette.foreground
                } else {
                    app.palette.muted
                };
                assert_eq!(
                    title_cell.fg, expected_fg,
                    "smart section header title must use calm Design A foreground"
                );
                let expected_rule_fg = if is_sel {
                    app.palette.accent_dim
                } else {
                    app.palette.rule
                };
                let mut found_rule = false;
                for x in rect.x..rect.x + rect.width {
                    let cell = term.backend().buffer().cell((x, rect.y)).unwrap();
                    if cell.symbol() == "─" {
                        assert_eq!(cell.fg, expected_rule_fg);
                        found_rule = true;
                    }
                }
                assert!(
                    found_rule,
                    "smart section header row must render subtle inline leader rule"
                );
            }
            Some(SidebarRow::Divider) => {
                for x in rect.x..rect.x + rect.width {
                    let cell = term.backend().buffer().cell((x, rect.y)).unwrap();
                    assert_eq!(
                        cell.symbol(),
                        " ",
                        "smart group divider row must render clean breathing space on canvas"
                    );
                    assert_eq!(cell.bg, app.palette.background);
                }
            }
            _ => {}
        }
    }
    app.base_focus = BaseFocus::Sidebar;

    // Collapse grp_corral header hides its cards
    let hdr_idx = app
        .rows
        .iter()
        .position(|r| {
            matches!(
                r,
                SidebarRow::SmartSectionHeader { section_id, .. } if section_id == "smart.group.grp_corral"
            )
        })
        .expect("expected grp_corral header");
    app.selected_row = hdr_idx;
    app.update(Action::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert!(app.rows.iter().any(|r| matches!(
        r,
        SidebarRow::SmartSectionHeader { section_id, collapsed: true, .. } if section_id == "smart.group.grp_corral"
    )));

    // Deleting a session immediately removes it from smart sections
    app.delete_session_optimistic(&keys[5]);
    assert!(!app.rows.iter().any(
        |r| matches!(r, SidebarRow::SessionCard { session_key, .. } if session_key == &keys[5])
    ));

    // Right-click Smart chip does NOT trigger manual refresh
    let ref_effects = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Right),
        column: fx,
        row: fy,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(!app.smart_refreshing);
    assert!(!ref_effects
        .iter()
        .any(|e| matches!(e, Effect::RefreshSmartList { .. })));

    // Transient smartlist errors never render an error banner and preserve existing groups
    app.smart_loading = true;
    app.smart_refreshing = true;
    app.update(Action::SmartListError("gateway timeout".into()));
    assert!(!app.smart_loading);
    assert!(!app.smart_refreshing);
    assert!(app.smart_snapshot.is_some());
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    assert_eq!(app.hits.smart_banner_rect.width, 0);

    // Typing a filter query falls back out of smart mode; clearing restores it
    app.filter_query = "corral".to_string();
    assert!(!app.is_smart_mode_active());
    app.filter_query.clear();
    assert!(app.is_smart_mode_active());

    // Disabling smartlist plugin in Settings deactivates smart mode
    let disable_effects = app.update(Action::PluginsLoaded {
        rows: vec![crate::app::modal::PluginRow {
            kind: PluginRowKind::Installed,
            name: "smartlist".to_string(),
            version: "0.1.0".to_string(),
            description: "Smart list".to_string(),
            enabled: false,
            commands: vec!["smartlist".to_string()],
            status: "disabled".to_string(),
            entrypoint: String::new(),
        }],
        status: "Disabled smartlist".to_string(),
    });
    assert!(!app.smart_available);
    assert!(!app.is_smart_mode_active());
    assert!(disable_effects
        .iter()
        .any(|e| matches!(e, Effect::DeactivateSmartList)));
}

#[test]
fn smartlist_optimistic_staging_and_default_four_groups_expanded() {
    use crate::app::state::SidebarRow;
    use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};

    let mut app = make_demo_app();
    app.is_demo = false;
    app.smart_available = true;
    app.smart_enabled = true;
    let now = data::now_epoch();
    // Mark the first demo session as brand-new live so 0ms optimistic staging surfaces it
    let fresh_key = app.data.order[0].clone();
    if let Some(s) = app.data.sessions.get_mut(&fresh_key) {
        s.live = true;
        s.mtime = now - 30.0;
    }
    // Build 5 groups using keys[1..6]
    let mut groups = Vec::new();
    for i in 0..5 {
        let k = app.data.order[i + 1].clone();
        groups.push(SmartListGroup {
            id: format!("g{i}"),
            name: format!("Domain {i}"),
            last_active_at: now - (i as f64 * 100.0),
            session_count: 1,
            sessions: vec![SmartListMember {
                key: k.clone(),
                ref_id: k,
                title: format!("Item {i}"),
                runtime: "codex".to_string(),
                mtime: now - (i as f64 * 100.0),
                effective_active_at: now - (i as f64 * 100.0),
                live: false,
                attention_kind: "none".to_string(),
                project: "Corral".to_string(),
            }],
            ..Default::default()
        });
    }
    app.update(Action::SmartListSnapshot {
        snapshot: SmartListSnapshot {
            schema_version: 1,
            revision: 2,
            generated_at: now,
            session_ttl_seconds: 129600.0,
            groups,
            ..Default::default()
        },
        refreshing: false,
    });

    // Optimistic new row overlays the unified Other section (no legacy staging header).
    assert!(app.rows.iter().any(|r| match r {
        SidebarRow::SmartSectionHeader {
            section_id,
            is_staging: false,
            collapsed: false,
            ..
        } => section_id == "smart.fallback",
        _ => false,
    }));
    assert!(app.rows.iter().any(
        |r| matches!(r, SidebarRow::SessionCard { session_key, .. } if session_key == &fresh_key)
    ));
    // Among all 5 domain groups, every section expands by default.
    let domain_headers: Vec<bool> = app
        .rows
        .iter()
        .filter_map(|r| match r {
            SidebarRow::SmartSectionHeader {
                section_id,
                collapsed,
                ..
            } if section_id.starts_with("smart.group.") => Some(*collapsed),
            _ => None,
        })
        .collect();
    assert_eq!(domain_headers, vec![false, false, false, false, false]);
}

#[test]
fn smartlist_layout_db_persists_enabled_flag() {
    let dir = std::env::temp_dir().join(format!("corral-tui-smartlist-db-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = SidebarLayoutDb::new(dir.join("sidebar-layout.sqlite3"));

    // Brand-new empty DB defaults Smart List to enabled.
    let mut ws = data::WorkspaceData::default();
    db.load_into(&mut ws);
    assert!(ws.smart_list_enabled);

    db.set_smart_list_enabled(false);
    db.load_into(&mut ws);
    assert!(!ws.smart_list_enabled);

    db.set_smart_list_enabled(true);
    db.load_into(&mut ws);
    assert!(ws.smart_list_enabled);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn smartlist_zero_sessions_hides_organizing_banner_and_skips_catchup_refresh() {
    let mut ws = data::WorkspaceData {
        sidebar_width: 39,
        sidebar_visible: true,
        smart_list_enabled: true,
        ..Default::default()
    };
    let mut app = AppState::new(
        ws.clone(),
        Palette::for_mode(ThemeMode::Dark),
        HashMap::new(),
        None,
        0.0,
        HashMap::new(),
        false,
        false,
    );
    app.smart_available = true;
    app.smart_enabled = true;
    app.smart_loading = true;
    app.rebuild_rows(None);

    let backend = TestBackend::new(120, 32);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let rendered: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(rendered.contains("✦ Smart") || rendered.contains("✦ 智能"));
    assert!(!rendered.contains("Organizing") && !rendered.contains("正在整理"));
    assert_eq!(app.hits.smart_banner_rect, ratatui::layout::Rect::default());

    // Empty initial snapshot must not trigger a redundant refresh.
    let effects = app.update(Action::SmartListSnapshot {
        snapshot: crate::infra::smartlist::SmartListSnapshot::default(),
        refreshing: false,
    });
    assert!(!app.smart_loading);
    assert!(!app.smart_refreshing);
    assert!(!effects
        .iter()
        .any(|e| matches!(e, Effect::RefreshSmartList { .. })));

    // Non-empty ungrouped initial snapshot triggers one catch-up refresh.
    ws.smart_list_enabled = true;
    let mut app2 = AppState::new(
        ws,
        Palette::for_mode(ThemeMode::Dark),
        HashMap::new(),
        None,
        0.0,
        HashMap::new(),
        false,
        false,
    );
    app2.smart_available = true;
    app2.smart_enabled = true;
    let effects2 = app2.update(Action::SmartListSnapshot {
        snapshot: crate::infra::smartlist::SmartListSnapshot {
            fallback_recent: vec![crate::infra::smartlist::SmartListMember {
                key: "claude:abc".into(),
                title: "Fix bug".into(),
                runtime: "claude".into(),
                mtime: 1_700_000_000.0,
                ..Default::default()
            }],
            ..Default::default()
        },
        refreshing: false,
    });
    assert!(app2.smart_refreshing);
    assert!(effects2
        .iter()
        .any(|e| matches!(e, Effect::RefreshSmartList { force: false })));
}

#[test]
fn smartlist_new_session_survives_promotion_lag_and_auto_expands_collapsed_group() {
    use crate::app::state::SidebarRow;
    use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};

    let mut app = make_demo_app();
    app.lang = crate::core::i18n::UiLang::En;
    app.is_demo = false;
    app.read_only = false;
    app.smart_available = true;
    app.smart_enabled = true;

    let now = data::now_epoch();
    let mk_member = |k: &str, mtime: f64| SmartListMember {
        key: k.to_string(),
        ref_id: k.to_string(),
        title: format!("Title {k}"),
        runtime: "antigravity".to_string(),
        mtime,
        effective_active_at: mtime,
        live: false,
        attention_kind: "none".to_string(),
        project: "Corral".to_string(),
    };
    // Hydrate 5 groups; collapse grp_5 (and give it 4 existing members so index 4 needs Show more).
    let mut groups = Vec::new();
    for gi in 0..5 {
        groups.push(SmartListGroup {
            id: format!("grp_{gi}"),
            name: format!("Group {gi}"),
            last_active_at: now - (gi as f64 * 100.0) - 500.0,
            session_count: 4,
            sessions: (0..4)
                .map(|mi| mk_member(&format!("pi:g{gi}-m{mi}"), now - 600.0 - (mi as f64)))
                .collect(),
            ..Default::default()
        });
    }
    app.update(Action::SmartListSnapshot {
        snapshot: SmartListSnapshot {
            schema_version: 1,
            revision: 1,
            generated_at: now - 500.0,
            session_ttl_seconds: 129600.0,
            groups,
            ..Default::default()
        },
        refreshing: false,
    });
    app.smart_section_collapsed
        .insert("smart.group.grp_4".into(), true);
    app.list_scroll_lines = 12;
    app.scroll_to_selected = false;

    // Step 1: User opens a new Antigravity session (provisional key).
    let prov_key = "antigravity:7770a59b".to_string();
    let canon_key = "antigravity:4de6e32d-0414-422d-ba70-70d383282c01".to_string();
    let eff_create = app.update(Action::HostedCreated {
        key: prov_key.clone(),
        pending_key: None,
        tmux_name: "corral-antigravity-7770a59b".into(),
        runtime: "antigravity".into(),
        cwd: "/Users/me/Codes".into(),
        as_split: false,
    });
    assert!(app.scroll_to_selected);
    assert!(eff_create
        .iter()
        .any(|e| matches!(e, Effect::RefreshSmartList { force: false })));
    assert!(
        app.rows.iter().any(
            |r| matches!(r, SidebarRow::SessionCard { session_key, .. } if session_key == &prov_key)
        ),
        "newly created provisional session must appear in SmartList staging"
    );

    // Step 2: WorkspaceReloaded promotes provisional -> canonical with transient `live = false`.
    let mut reloaded = app.data.clone();
    reloaded.sessions.remove(&prov_key);
    reloaded.order.retain(|k| k != &prov_key);
    reloaded.sessions.insert(
        canon_key.clone(),
        data::SessionItem {
            key: canon_key.clone(),
            runtime: "antigravity".into(),
            id: "4de6e32d-0414-422d-ba70-70d383282c01".into(),
            path: String::new(),
            cwd: "/Users/me/Codes".into(),
            project_label: "Codes".into(),
            title: "Check Corral releases".into(),
            mtime: now,
            live: false,
            hosted_tmux_name: Some("corral-antigravity-7770a59b".into()),
            loop_count: None,
            first_user_msg: "我的corral这两天没有发布新版本？".into(),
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
        },
    );
    reloaded.order.insert(0, canon_key.clone());
    app.smart_refreshing = false;
    let eff_reload = app.update(Action::WorkspaceReloaded(reloaded));
    assert!(eff_reload
        .iter()
        .any(|e| matches!(e, Effect::RefreshSmartList { force: false })));
    assert_eq!(
        app.selected_session_key().as_deref(),
        Some(canon_key.as_str())
    );
    assert!(
        app.rows
            .iter()
            .any(|r| matches!(r, SidebarRow::SessionCard { session_key, .. } if session_key == &canon_key)),
        "promoted session must remain visible even when liveness briefly reads false"
    );

    // Step 3: SmartList assigns the canonical session as the 5th member of previously collapsed grp_4.
    let mut next_snap = app.smart_snapshot.clone().unwrap();
    next_snap.revision = 2;
    next_snap.groups[4]
        .sessions
        .push(mk_member(&canon_key, now));
    app.list_scroll_lines = 0;
    app.scroll_to_selected = false;
    app.update(Action::SmartListSnapshot {
        snapshot: next_snap,
        refreshing: false,
    });
    assert_eq!(
        app.smart_section_collapsed.get("smart.group.grp_4"),
        Some(&false),
        "group receiving newly created session must auto-expand"
    );
    assert!(
        app.rows
            .iter()
            .any(|r| matches!(r, SidebarRow::SessionCard { session_key, .. } if session_key == &canon_key)),
        "newly assigned session must remain visible in sidebar rows"
    );
    assert!(app.scroll_to_selected);

    // Also verify preview auto-expands when a newly created session lands past index 2.
    let late_key = "antigravity:late-preview-member".to_string();
    app.recent_created_keys.insert(late_key.clone());
    app.smart_member_order.push((late_key.clone(), now - 900.0));
    let mut late_snap = app.smart_snapshot.clone().unwrap();
    late_snap.revision = 3;
    late_snap.groups[4]
        .sessions
        .push(mk_member(&late_key, now - 900.0));
    app.update(Action::SmartListSnapshot {
        snapshot: late_snap,
        refreshing: false,
    });
    assert!(
        app.rows.iter().any(
            |r| matches!(r, SidebarRow::SessionCard { session_key, .. } if session_key == &late_key)
        ),
        "late newly created session must be visible directly with no preview truncation"
    );
}

#[test]
fn smart_fallback_hides_uninstalled_runtime_and_matches_canonical_project_filter() {
    use crate::app::state::SidebarRow;
    use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};
    let mut app = make_demo_app();
    app.data.sessions.clear();
    app.data.order.clear();
    app.smart_available = true;
    app.smart_enabled = true;
    app.installed_runtimes.insert("cursor".into(), false);
    app.installed_runtimes.insert("codex".into(), true);
    let now = data::now_epoch();
    app.smart_snapshot = Some(SmartListSnapshot {
        revision: 1,
        groups: vec![SmartListGroup {
            id: "grp_filter".into(),
            name: "Filter".into(),
            last_active_at: now - 10.0,
            sessions: vec![
                SmartListMember {
                    key: "cursor:uninstalled".into(),
                    ref_id: "cursor:uninstalled".into(),
                    title: "Hidden Cursor".into(),
                    runtime: "cursor".into(),
                    mtime: now - 5.0,
                    effective_active_at: now - 5.0,
                    project: "/tmp/demo/".into(),
                    ..Default::default()
                },
                SmartListMember {
                    key: "codex:trailing-slash".into(),
                    ref_id: "codex:trailing-slash".into(),
                    title: "Visible Codex".into(),
                    runtime: "codex".into(),
                    mtime: now - 10.0,
                    effective_active_at: now - 10.0,
                    project: "/tmp/demo/".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }],
        ..Default::default()
    });
    app.project_filters.insert("/tmp/demo".into());
    app.rebuild_rows(None);

    let visible_keys: Vec<&str> = app
        .rows
        .iter()
        .filter_map(|r| match r {
            SidebarRow::SessionCard { session_key, .. } => Some(session_key.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(visible_keys, vec!["codex:trailing-slash"]);
}

#[test]
fn smartlist_silent_refresh_never_surfaces_classifier_progress() {
    use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};

    let mut app = make_demo_app();
    app.is_demo = false;
    app.smart_available = true;
    app.smart_enabled = true;
    app.lang = crate::core::i18n::UiLang::En;
    let now = data::now_epoch();
    let key = app.data.order[0].clone();
    let snapshot = SmartListSnapshot {
        revision: 1,
        groups: vec![SmartListGroup {
            id: "grp_silent".into(),
            name: "Silent".into(),
            last_active_at: now,
            sessions: vec![SmartListMember {
                key: key.clone(),
                ref_id: key,
                title: "Silent Session".into(),
                runtime: "codex".into(),
                mtime: now,
                effective_active_at: now,
                live: true,
                attention_kind: "none".into(),
                project: "Corral".into(),
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    app.smart_loading = true;
    app.smart_refreshing = true;
    app.rebuild_rows(None);
    let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let rendered: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    for forbidden in ["Organizing", "正在整理", "整理中", "Refreshing Smart", "◌"] {
        assert!(
            !rendered.contains(forbidden),
            "silent refresh must never render classifier progress ({forbidden})"
        );
    }
    assert_eq!(app.hits.smart_banner_rect, ratatui::layout::Rect::default());
    assert_eq!(app.hits.list_rect.y, 5);
    let chip_row: String = (app.hits.focus_chip_rect.x
        ..app.hits.focus_chip_rect.x + app.hits.focus_chip_rect.width)
        .filter_map(|x| {
            term.backend()
                .buffer()
                .cell((x, app.hits.focus_chip_rect.y))
                .map(|c| c.symbol().to_string())
        })
        .collect();
    assert!(
        chip_row.contains("✦"),
        "busy chip must stay calm: {chip_row:?}"
    );

    // Refreshing progress event updates silent state only.
    app.update(Action::SmartListSnapshot {
        snapshot: snapshot.clone(),
        refreshing: true,
    });
    assert!(!app.smart_loading);
    assert!(app.smart_refreshing);
    term.draw(|f| {
        ui::render(f, &mut app);
    })
    .unwrap();
    let rendered: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(!rendered.contains("Organizing") && !rendered.contains("整理中"));
    assert_eq!(app.hits.smart_banner_rect, ratatui::layout::Rect::default());

    // Final completion snapshot clears refreshing silently.
    app.update(Action::SmartListSnapshot {
        snapshot,
        refreshing: false,
    });
    assert!(!app.smart_refreshing);
    assert!(!app.smart_loading);
}

#[test]
fn smartlist_unified_other_merges_sole_flat_and_localizes_title() {
    use crate::app::state::SidebarRow;
    use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};

    let mut app = make_demo_app();
    app.is_demo = false;
    app.smart_available = true;
    app.smart_enabled = true;
    app.lang = crate::core::i18n::UiLang::Zh;
    app.data.sessions.clear();
    app.data.order.clear();
    app.installed_runtimes.insert("codex".into(), true);
    let now = data::now_epoch();
    let a = test_insert_empty_session(&mut app, "codex", "other-a");
    let b = test_insert_empty_session(&mut app, "codex", "other-b");
    let c = test_insert_empty_session(&mut app, "codex", "topic-c");
    for (key, mtime, live) in [
        (&a, now - 30.0, true),
        (&b, now - 10.0, true),
        (&c, now - 200.0, false),
    ] {
        let s = app.data.sessions.get_mut(key).unwrap();
        s.mtime = mtime;
        s.live = live;
    }
    let mk = |key: &str, mtime: f64| SmartListMember {
        key: key.to_string(),
        ref_id: key.to_string(),
        title: format!("Title {key}"),
        runtime: "codex".into(),
        mtime,
        effective_active_at: mtime,
        live: true,
        attention_kind: "none".into(),
        project: "Corral".into(),
    };
    app.smart_section_collapsed
        .insert("smart.fallback".into(), true);
    app.update(Action::SmartListSnapshot {
        snapshot: SmartListSnapshot {
            staging_new: vec![mk(&a, now - 30.0)],
            fallback_recent: vec![mk(&a, now - 10.0), mk(&b, now - 10.0)],
            ..Default::default()
        },
        refreshing: false,
    });
    assert!(app
        .rows
        .iter()
        .all(|r| !matches!(r, SidebarRow::SmartSectionHeader { .. })));
    let keys: Vec<String> = app
        .rows
        .iter()
        .filter_map(|r| match r {
            SidebarRow::SessionCard { session_key, .. } => Some(session_key.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(keys, vec![b.clone(), a.clone()]);
    assert!(!app
        .rows
        .iter()
        .any(|r| matches!(r, SidebarRow::Divider | SidebarRow::Spacer)));

    app.update(Action::SmartListSnapshot {
        snapshot: SmartListSnapshot {
            groups: vec![SmartListGroup {
                id: "grp_topic".into(),
                name: "Topic".into(),
                last_active_at: now - 200.0,
                sessions: vec![mk(&c, now - 200.0)],
                ..Default::default()
            }],
            fallback_recent: vec![mk(&a, now - 30.0), mk(&b, now - 10.0)],
            ..Default::default()
        },
        refreshing: false,
    });
    let headers: Vec<(String, String, bool)> = app
        .rows
        .iter()
        .filter_map(|r| match r {
            SidebarRow::SmartSectionHeader {
                section_id,
                title,
                collapsed,
                ..
            } => Some((section_id.clone(), title.clone(), *collapsed)),
            _ => None,
        })
        .collect();
    assert_eq!(
        headers,
        vec![
            ("smart.fallback".into(), "其他".into(), true),
            ("smart.group.grp_topic".into(), "Topic".into(), false),
        ]
    );
}

#[test]
fn smartlist_server_sections_respect_order_member_order_and_empty_array() {
    use crate::app::state::SidebarRow;
    use crate::infra::smartlist::{
        SmartListGroup, SmartListMember, SmartListSection, SmartListSnapshot,
    };

    let mut app = make_demo_app();
    app.is_demo = false;
    app.smart_available = true;
    app.smart_enabled = true;
    app.lang = crate::core::i18n::UiLang::En;
    app.data.sessions.clear();
    app.data.order.clear();
    app.panes.clear();
    app.installed_runtimes.insert("codex".into(), true);
    let now = data::now_epoch();
    let o1 = test_insert_empty_session(&mut app, "codex", "srv-o1");
    let o2 = test_insert_empty_session(&mut app, "codex", "srv-o2");
    let t1 = test_insert_empty_session(&mut app, "codex", "srv-t1");
    let p1 = test_insert_empty_session(&mut app, "codex", "srv-p1");
    for key in [&o1, &o2, &t1, &p1] {
        app.data.sessions.get_mut(key).unwrap().mtime = now - 500.0;
    }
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
    let snapshot = SmartListSnapshot {
        revision: 4,
        sections: Some(vec![
            SmartListSection {
                id: "other".into(),
                name: "Other".into(),
                kind: "other".into(),
                last_active_at: now - 100.0,
                sessions: vec![mk(&o2, now - 50.0), mk(&o1, now - 200.0)],
            },
            SmartListSection {
                id: "grp_personal".into(),
                name: "Personal".into(),
                kind: "topic".into(),
                last_active_at: now - 300.0,
                sessions: vec![mk(&t1, now - 300.0)],
            },
            SmartListSection {
                id: "pinned_active".into(),
                name: "Active".into(),
                kind: "pinned_active".into(),
                last_active_at: now - 400.0,
                sessions: vec![mk(&p1, now - 400.0)],
            },
        ]),
        groups: vec![SmartListGroup {
            id: "legacy".into(),
            name: "Legacy".into(),
            sessions: vec![mk("codex:legacy", now)],
            ..Default::default()
        }],
        ..Default::default()
    };
    app.update(Action::SmartListSnapshot {
        snapshot,
        refreshing: false,
    });
    let headers: Vec<(String, String)> = app
        .rows
        .iter()
        .filter_map(|r| match r {
            SidebarRow::SmartSectionHeader {
                section_id, title, ..
            } => Some((section_id.clone(), title.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        headers,
        vec![
            ("smart.fallback".into(), "Other".into()),
            ("smart.group.grp_personal".into(), "Personal".into()),
            ("smart.pinned_active".into(), "Active".into()),
        ]
    );
    let cards: Vec<String> = app
        .rows
        .iter()
        .filter_map(|r| match r {
            SidebarRow::SessionCard { session_key, .. } => Some(session_key.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(cards, vec![o2.clone(), o1.clone(), t1.clone(), p1.clone()]);

    // Explicit empty sections array must be respected, never reconstructing legacy buckets
    // or resurrecting omitted recent live sessions merely active within 5 minutes.
    {
        let s = app.data.sessions.get_mut(&o1).unwrap();
        s.mtime = now - 30.0;
        s.live = true;
    }
    app.update(Action::SmartListSnapshot {
        snapshot: SmartListSnapshot {
            generated_at: now - 10.0,
            sections: Some(vec![]),
            groups: vec![SmartListGroup {
                id: "legacy".into(),
                name: "Legacy".into(),
                sessions: vec![mk(&o1, now)],
                ..Default::default()
            }],
            fallback_recent: vec![mk(&o1, now)],
            ..Default::default()
        },
        refreshing: false,
    });
    let non_coco_rows: Vec<_> = app
        .rows
        .iter()
        .filter(|r| !matches!(r, SidebarRow::CocoPinned))
        .collect();
    assert!(
        non_coco_rows.is_empty(),
        "empty sections array must produce no coding rows (got {})",
        non_coco_rows.len()
    );
    assert!(
        matches!(app.rows.first(), Some(SidebarRow::CocoPinned)),
        "pinned Coco row remains fixed at index 0"
    );

    // Pending local creation overlays Other until acknowledged by server sections.
    let pending = test_insert_empty_session(&mut app, "codex", "srv-pending");
    {
        let s = app.data.sessions.get_mut(&pending).unwrap();
        s.mtime = now - 5.0;
        s.live = true;
    }
    app.update(Action::SmartListSnapshot {
        snapshot: SmartListSnapshot {
            generated_at: now - 10.0,
            sections: Some(vec![]),
            ..Default::default()
        },
        refreshing: false,
    });
    let pending_cards: Vec<String> = app
        .rows
        .iter()
        .filter_map(|r| match r {
            SidebarRow::SessionCard { session_key, .. } => Some(session_key.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(pending_cards, vec![pending.clone()]);
    assert!(!app
        .rows
        .iter()
        .any(|r| matches!(r, SidebarRow::SmartSectionHeader { .. })));
    app.update(Action::SmartListSnapshot {
        snapshot: SmartListSnapshot {
            sections: Some(vec![SmartListSection {
                id: "grp_pending".into(),
                name: "Pending Topic".into(),
                kind: "topic".into(),
                last_active_at: now - 5.0,
                sessions: vec![mk(&pending, now - 5.0)],
            }]),
            ..Default::default()
        },
        refreshing: false,
    });
    assert!(app.rows.iter().any(|r| matches!(
        r,
        SidebarRow::SmartSectionHeader { section_id, .. } if section_id == "smart.group.grp_pending"
    )));
    assert!(app.rows.iter().any(|r| matches!(
        r,
        SidebarRow::SessionCard { session_key, .. } if session_key == &pending
    )));
    assert!(!app.rows.iter().any(|r| matches!(
        r,
        SidebarRow::SmartSectionHeader { section_id, .. } if section_id == "smart.fallback"
    )));
}

#[test]
fn smartlist_reclassified_selection_preserves_selection_focus_and_reveals_row() {
    use crate::app::state::{BaseFocus, SidebarRow};
    use crate::infra::smartlist::{SmartListMember, SmartListSection, SmartListSnapshot};

    let mut app = make_demo_app();
    app.is_demo = false;
    app.smart_available = true;
    app.smart_enabled = true;
    app.lang = crate::core::i18n::UiLang::En;
    app.data.sessions.clear();
    app.data.order.clear();
    app.panes.clear();
    app.installed_runtimes.insert("codex".into(), true);
    let now = data::now_epoch();
    let mover = test_insert_empty_session(&mut app, "codex", "mover");
    let s1 = test_insert_empty_session(&mut app, "codex", "stay-1");
    let s2 = test_insert_empty_session(&mut app, "codex", "stay-2");
    let s3 = test_insert_empty_session(&mut app, "codex", "stay-3");
    for key in [&mover, &s1, &s2, &s3] {
        app.data.sessions.get_mut(key).unwrap().mtime = now - 500.0;
    }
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
    app.update(Action::SmartListSnapshot {
        snapshot: SmartListSnapshot {
            sections: Some(vec![
                SmartListSection {
                    id: "other".into(),
                    name: "Other".into(),
                    kind: "other".into(),
                    last_active_at: now - 100.0,
                    sessions: vec![mk(&mover, now - 100.0)],
                },
                SmartListSection {
                    id: "grp_topic".into(),
                    name: "Topic".into(),
                    kind: "topic".into(),
                    last_active_at: now - 200.0,
                    sessions: vec![
                        mk(&s1, now - 200.0),
                        mk(&s2, now - 210.0),
                        mk(&s3, now - 220.0),
                    ],
                },
            ]),
            ..Default::default()
        },
        refreshing: false,
    });
    let mover_row = app
        .rows
        .iter()
        .position(
            |r| matches!(r, SidebarRow::SessionCard { session_key, .. } if session_key == &mover),
        )
        .expect("mover row visible in Other");
    app.selected_row = mover_row;
    app.base_focus = BaseFocus::Sidebar;
    app.smart_section_collapsed
        .insert("smart.group.grp_topic".into(), true);
    app.update(Action::SmartListSnapshot {
        snapshot: SmartListSnapshot {
            sections: Some(vec![SmartListSection {
                id: "grp_topic".into(),
                name: "Topic".into(),
                kind: "topic".into(),
                last_active_at: now - 50.0,
                sessions: vec![
                    mk(&s1, now - 200.0),
                    mk(&s2, now - 210.0),
                    mk(&s3, now - 220.0),
                    mk(&mover, now - 50.0),
                ],
            }]),
            ..Default::default()
        },
        refreshing: false,
    });
    assert_eq!(app.selected_session_key().as_deref(), Some(mover.as_str()));
    assert_eq!(app.base_focus, BaseFocus::Sidebar);
    assert!(app.scroll_to_selected);
    assert_eq!(
        app.smart_section_collapsed.get("smart.group.grp_topic"),
        Some(&false)
    );
    assert!(
        app.rows.iter().any(
            |r| matches!(r, SidebarRow::SessionCard { session_key, .. } if session_key == &mover)
        ),
        "moved selected row must be revealed even when it lands past the collapsed preview"
    );
}

#[test]
fn tier0_update_panel_full_lifecycle_renders_handles_mouse_and_fails_open() {
    let mut app = make_demo_app();
    app.lang = core::i18n::UiLang::En;
    let backend = TestBackend::new(120, 30);
    let mut term = Terminal::new(backend).unwrap();

    let render_text = |term: &mut Terminal<TestBackend>, app: &mut AppState| -> String {
        term.draw(|f| {
            ui::render(f, app);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    };

    // 1. Toast visible -> click toast -> Confirm panel renders with clickable primary/secondary buttons.
    app.update(Action::UpdateChecked(Some(infra::updater::UpdateOffer {
        latest: "9.9.10".into(),
        channel: "script".into(),
        ready: false,
    })));
    let _ = render_text(&mut term, &mut app);
    let toast_r = app.hits.update_toast_rect;
    assert!(toast_r.width > 0);
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: toast_r.x + 1,
        row: toast_r.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.update_panel_visible);

    let confirm_screen = render_text(&mut term, &mut app);
    assert!(confirm_screen.contains("Update Corral v9.9.10"));
    assert!(confirm_screen.contains("Enter Install"));
    assert!(confirm_screen.contains("Esc Later"));
    assert!(app.hits.update_panel_rect.width > 0 && app.hits.update_panel_rect.height > 0);
    assert!(app.hits.update_panel_primary_rect.width > 0);
    assert!(app.hits.update_panel_secondary_rect.width > 0);

    // Clicking outside the panel dismisses Confirm cleanly.
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(!app.update_panel_visible);

    // Reopen and click rendered Primary button to start update.
    let _ = render_text(&mut term, &mut app);
    let toast_r = app.hits.update_toast_rect;
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: toast_r.x + 1,
        row: toast_r.y,
        modifiers: KeyModifiers::NONE,
    }));
    let _ = render_text(&mut term, &mut app);
    let primary_r = app.hits.update_panel_primary_rect;
    let start = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: primary_r.x,
        row: primary_r.y,
        modifiers: KeyModifiers::NONE,
    }));
    let gate = start
        .into_iter()
        .find_map(|e| match e {
            Effect::StartUpdate { gate, .. } => Some(gate),
            _ => None,
        })
        .expect("clicking rendered primary button starts update");

    // 2. Running state renders progress phase and clickable Cancel button.
    app.update(Action::UpgradePhase {
        job: gate.clone(),
        phase: infra::interactive_update::UpdatePhase::Download,
    });
    let running_screen = render_text(&mut term, &mut app);
    assert!(running_screen.contains("Downloading update… v9.9.10"));
    assert!(running_screen.contains("Esc Cancel"));
    assert!(app.hits.update_panel_secondary_rect.width > 0);

    // 3. Failed state renders actionable error and Retry/Close buttons; Retry restarts worker.
    app.update(Action::UpgradeFinished {
        job: gate,
        result: infra::interactive_update::UpdateResult::Failed("SHA-256 mismatch".into()),
    });
    let failed_screen = render_text(&mut term, &mut app);
    assert!(failed_screen.contains("Update failed v9.9.10"));
    assert!(failed_screen.contains("Checksum failed"));
    assert!(failed_screen.contains("Enter Retry"));
    let retry_r = app.hits.update_panel_primary_rect;
    assert!(retry_r.width > 0);
    let retry_effs = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: retry_r.x,
        row: retry_r.y,
        modifiers: KeyModifiers::NONE,
    }));
    let retry_gate = retry_effs
        .into_iter()
        .find_map(|e| match e {
            Effect::StartUpdate { gate, .. } => Some(gate),
            _ => None,
        })
        .expect("clicking rendered Retry button starts a new worker");

    // 4. Ready state renders Restart button and clicking it emits RestartUpdated.
    let ready = infra::interactive_update::ReadyToRestart {
        exe: std::path::PathBuf::from("corral-tui-rs.exe"),
        version: "9.9.10".into(),
    };
    app.update(Action::UpgradeFinished {
        job: retry_gate,
        result: infra::interactive_update::UpdateResult::Installed(ready.clone()),
    });
    let ready_screen = render_text(&mut term, &mut app);
    assert!(ready_screen.contains("Installed v9.9.10"));
    assert!(ready_screen.contains("Enter Restart"));
    let restart_r = app.hits.update_panel_primary_rect;
    assert!(restart_r.width > 0);
    let restart_effs = app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: restart_r.x,
        row: restart_r.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(restart_effs
        .iter()
        .any(|e| matches!(e, Effect::RestartUpdated(r) if r == &ready)));

    // 5. Anti-ghost-modal invariant: if update_panel_visible is true without a rendered panel rect,
    // a mouse click must fail open instead of freezing the UI.
    app.update_panel_visible = true;
    app.hits.update_panel_rect = ratatui::layout::Rect::default();
    app.hits.update_panel_primary_rect = ratatui::layout::Rect::default();
    app.hits.update_panel_secondary_rect = ratatui::layout::Rect::default();
    app.update(Action::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 5,
        row: 5,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(
        !app.update_panel_visible,
        "unrendered update panel must fail open on input instead of freezing the UI"
    );
}
