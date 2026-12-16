//! Comprehensive profiling harness for all `corral-tui` operations.
//! Run with:
//!   cargo test --release -p corral-tui --test perf_profile -- --ignored --nocapture

use corral_tui::app::action::Action;
use corral_tui::app::modal::Modal;
use corral_tui::app::state::{AppState, BaseFocus, TextSelection};
use corral_tui::core::fuzzy::fuzzy_match;
use corral_tui::core::theme::Palette;
use corral_tui::core::vt::VtScreen;
use corral_tui::infra::data::{self, ConversationMessage, QuickFilterMode, SidebarLayoutDb};
use corral_tui::infra::tmux;
use corral_tui::ui;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

struct Stats {
    median_us: f64,
    p95_us: f64,
    max_us: f64,
    mean_us: f64,
}

fn bench<F: FnMut()>(warmup: usize, iters: usize, mut f: F) -> Stats {
    for _ in 0..warmup {
        f();
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        f();
        samples.push(t0.elapsed().as_nanos() as f64 / 1000.0);
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let sum: f64 = samples.iter().sum();
    Stats {
        median_us: samples[samples.len() / 2],
        p95_us: samples[(samples.len() * 95) / 100],
        max_us: *samples.last().unwrap_or(&0.0),
        mean_us: sum / samples.len().max(1) as f64,
    }
}

fn print_row(name: &str, s: &Stats) {
    println!(
        "  {:<46} median {:8.1} us | p95 {:8.1} us | max {:8.1} us | mean {:8.1} us",
        name, s.median_us, s.p95_us, s.max_us, s.mean_us
    );
}

fn make_large_conversation(msg_count: usize) -> Vec<ConversationMessage> {
    let mut msgs = Vec::with_capacity(msg_count);
    for i in 0..msg_count {
        if i % 2 == 0 {
            msgs.push(ConversationMessage {
                role: "user".to_string(),
                text: format!(
                    "Prompt #{i}: investigate latency regression in sidebar rendering & tmux control channel under 4-pane split view with CJK 中文标题和长路径 /Users/dev/project/src/ui/sidebar.rs"
                ),
                timestamp: Some(format!("{:02}:{:02}", (9 + i / 60) % 24, i % 60)),
                    ..Default::default()
            });
        } else {
            let mut body = String::with_capacity(900);
            for line in 0..14 {
                body.push_str(&format!(
                    "Line {line} of response #{i}: profiled render_sidebar(), Buffer::diff(), kasuari Layout::split(), and UnicodeWidthStr across 1000 sessions — 中文性能分析输出示例。\n"
                ));
            }
            msgs.push(ConversationMessage {
                role: "assistant".to_string(),
                text: body,
                timestamp: Some(format!("{:02}:{:02}", (9 + i / 60) % 24, i % 60)),
                ..Default::default()
            });
        }
    }
    msgs
}

fn make_dense_ansi_burst(lines: usize, with_cjk: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(lines * 160);
    out.extend_from_slice(b"\x1b[?2026h\x1b[H");
    for y in 0..lines {
        let r = ((y * 7) % 200 + 30) as u8;
        let g = ((y * 13) % 200 + 30) as u8;
        let b = ((y * 17) % 200 + 30) as u8;
        if with_cjk {
            out.extend_from_slice(
                format!(
                    "\x1b[{};1H\x1b[38;2;{r};{g};{b}m\x1b[1m●\x1b[0m \x1b[38;5;114m步骤 {y:03}\x1b[0m \x1b[2m│\x1b[0m \x1b[38;2;200;210;220m分析 src/ui/pane.rs 第 {y} 行性能热点与内存分配 overhead\x1b[K",
                    y + 1
                )
                .as_bytes(),
            );
        } else {
            out.extend_from_slice(
                format!(
                    "\x1b[{};1H\x1b[38;2;{r};{g};{b}m\x1b[1m*\x1b[0m \x1b[38;5;114mstep_{y:03}\x1b[0m \x1b[2m|\x1b[0m \x1b[38;2;200;210;220mfn render_single_pane(frame, area, app, idx) -> elapsed={y}us\x1b[K",
                    y + 1
                )
                .as_bytes(),
            );
        }
    }
    out.extend_from_slice(b"\x1b[?2026l");
    out
}

fn make_scroll_stream(lines: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(lines * 96);
    for i in 0..lines {
        out.extend_from_slice(
            format!(
                "\x1b[32m[INFO]\x1b[0m \x1b[1mbuild_step_{i:04}\x1b[0m compiling crate corral-tui v1.0.18 (elapsed={i}ms) 中文日志行\r\n"
            )
            .as_bytes(),
        );
    }
    out
}

fn make_real_app() -> AppState {
    data::set_read_only(true);
    let empty = HashSet::new();
    let ws = data::load_real_workspace(&empty);
    let installed = tmux::detect_installed_runtimes();
    AppState::new(
        ws,
        Palette::dark(),
        HashMap::new(),
        None,
        0.0,
        installed,
        true,
        false,
    )
}

#[test]
#[ignore]
fn profile_all_tui_operations() {
    data::set_read_only(true);
    let dir = data::cache_dir();
    let empty = HashSet::new();

    println!("\n======================================================================");
    println!("1. STARTUP & WORKSPACE RELOAD BREAKDOWN (real corpus)");
    println!("======================================================================");

    let s = bench(2, 15, || {
        let _ = data::snapshot_fingerprint();
    });
    print_row("snapshot_fingerprint()", &s);

    let s = bench(1, 10, || {
        let _ = std::fs::read_to_string(dir.join("sidebar-snapshot.json"));
    });
    print_row("fs::read sidebar-snapshot.json", &s);

    let snap_text = std::fs::read_to_string(dir.join("sidebar-snapshot.json")).unwrap_or_default();
    let s = bench(1, 10, || {
        let _: Result<serde_json::Value, _> = serde_json::from_str(&snap_text);
    });
    print_row("serde_json Value parse snapshot.json", &s);

    let s = bench(1, 10, || {
        let _ = std::fs::read_to_string(dir.join("titles.json"));
    });
    print_row("fs::read titles.json", &s);

    let s = bench(1, 10, || {
        let _ = corral_core::attention::load_attention_map(&dir.join("session-attention.sqlite3"));
    });
    print_row("load_attention_map (SQLite)", &s);

    let layout_db = SidebarLayoutDb::new(dir.join("sidebar-layout.sqlite3"));
    let s = bench(2, 20, || {
        let _ = layout_db.read_revision();
    });
    print_row("SidebarLayoutDb::read_revision()", &s);

    let s = bench(2, 20, || {
        let mut ws = data::WorkspaceData::default();
        layout_db.load_into(&mut ws);
    });
    print_row("SidebarLayoutDb::load_into()", &s);

    let s = bench(1, 10, || {
        let _ = tmux::list_hosted_sessions();
    });
    print_row("tmux::list_hosted_sessions() subprocess", &s);

    let s = bench(1, 20, || {
        let _ = tmux::detect_installed_runtimes();
    });
    print_row("tmux::detect_installed_runtimes()", &s);

    let s = bench(1, 10, || {
        let _ = data::load_real_workspace(&empty);
    });
    print_row("load_real_workspace() TOTAL", &s);

    let ws = data::load_real_workspace(&empty);
    let installed = tmux::detect_installed_runtimes();
    println!(
        "  [info] sessions={} groups={} pinned={} order={}",
        ws.sessions.len(),
        ws.groups.len(),
        ws.pinned_sessions.len(),
        ws.order.len()
    );

    let s = bench(2, 20, || {
        let _ = AppState::new(
            ws.clone(),
            Palette::dark(),
            HashMap::new(),
            None,
            0.0,
            installed.clone(),
            true,
            false,
        );
    });
    print_row("AppState::new() (incl. rebuild_rows)", &s);

    println!("\n======================================================================");
    println!("2. SIDEBAR OPERATIONS (rebuild, filter, scroll, nav)");
    println!("======================================================================");

    let mut app = make_real_app();

    let s = bench(5, 50, || {
        app.older_expanded = false;
        app.filter_query.clear();
        app.quick_filter = QuickFilterMode::Off;
        app.rebuild_rows(None);
    });
    print_row("rebuild_rows() default (older collapsed)", &s);

    let s = bench(5, 50, || {
        app.older_expanded = true;
        app.filter_query.clear();
        app.quick_filter = QuickFilterMode::Off;
        app.rebuild_rows(None);
    });
    print_row("rebuild_rows() older expanded (~1000 rows)", &s);
    println!("  [info] expanded rows.len()={}", app.rows.len());

    let s = bench(5, 50, || {
        app.quick_filter = QuickFilterMode::Focus;
        app.rebuild_rows(None);
    });
    print_row("rebuild_rows() QuickFilter::Focus", &s);
    app.quick_filter = QuickFilterMode::Off;

    for q in ["a", "fix", "corral", "corral tui"] {
        let s = bench(5, 40, || {
            app.filter_query = q.to_string();
            app.rebuild_rows(None);
        });
        print_row(&format!("filter_query={q:?} -> rebuild_rows()"), &s);
    }
    app.filter_query.clear();
    app.older_expanded = true;
    app.rebuild_rows(None);

    let s = bench(5, 50, || {
        let _ = app.all_projects();
    });
    print_row("all_projects() (ProjectPicker hot path)", &s);

    let s = bench(5, 50, || {
        let _ = app.all_project_pairs();
    });
    print_row("all_project_pairs() (NewSession open)", &s);

    let s = bench(5, 100, || {
        app.move_selection(1);
        if app.selected_row > 40 {
            app.selected_row = 0;
        }
    });
    print_row("move_selection(+1) (j/k nav)", &s);

    // Fuzzy match microbench
    let titles: Vec<String> = app
        .data
        .sessions
        .values()
        .map(|s| s.title.clone())
        .collect();
    let s = bench(5, 50, || {
        let mut hits = 0usize;
        for t in &titles {
            if fuzzy_match("corral tui", t).is_some() {
                hits += 1;
            }
        }
        std::hint::black_box(hits);
    });
    print_row("fuzzy_match('corral tui') x all titles", &s);

    println!("\n======================================================================");
    println!("3. FRAME RENDERING (140x40 & 220x60 across UI states)");
    println!("======================================================================");

    let large_conv = make_large_conversation(200);
    let burst_60 = make_dense_ansi_burst(55, true);

    for (w, h) in [(140u16, 40u16), (220u16, 60u16)] {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        let mut app_r = make_real_app();

        // A. Live 1-pane VT100 (focused)
        app_r.panes[0].tmux_name = Some("__bench_live__".into());
        app_r.panes[0]
            .vt
            .resize((w - 42) as usize, (h - 3) as usize);
        app_r.panes[0].vt.feed(&burst_60);
        app_r.base_focus = BaseFocus::Pane(0);
        let s = bench(10, 120, || {
            term.draw(|f| {
                ui::render(f, &mut app_r);
            })
            .unwrap();
        });
        print_row(&format!("draw {w}x{h} 1-pane live VT (focused)"), &s);

        // B. Live 1-pane VT100 + HUD expanded (100 prompts)
        let first_key = app_r.panes[0].session_key.clone();
        app_r
            .conversations
            .insert(first_key.clone(), large_conv.clone());
        app_r.panes[0].hud_expanded = true;
        let s = bench(10, 120, || {
            term.draw(|f| {
                ui::render(f, &mut app_r);
            })
            .unwrap();
        });
        print_row(&format!("draw {w}x{h} 1-pane live + HUD(100 prompts)"), &s);
        app_r.panes[0].hud_expanded = false;

        // C. Static preview (large 200-msg conv, warm cache)
        app_r.panes[0].tmux_name = None;
        app_r.base_focus = BaseFocus::Sidebar;
        // Prime cache
        term.draw(|f| {
            ui::render(f, &mut app_r);
        })
        .unwrap();
        let s = bench(10, 120, || {
            term.draw(|f| {
                ui::render(f, &mut app_r);
            })
            .unwrap();
        });
        print_row(&format!("draw {w}x{h} 1-pane static preview (warm)"), &s);

        // D. Static preview scrolling (wheel down + draw)
        let s = bench(10, 100, || {
            app_r.panes[0].detail_stick_bottom = false;
            app_r.panes[0].detail_offset = (app_r.panes[0].detail_offset + 3) % 500;
            term.draw(|f| {
                ui::render(f, &mut app_r);
            })
            .unwrap();
        });
        print_row(&format!("draw {w}x{h} static preview scroll step"), &s);

        // E. Static preview with active selection across 30 lines
        app_r.selection = Some(TextSelection {
            pane_idx: 0,
            start: (2, 2),
            end: (60, 30),
        });
        let s = bench(10, 100, || {
            term.draw(|f| {
                ui::render(f, &mut app_r);
            })
            .unwrap();
        });
        print_row(&format!("draw {w}x{h} static preview w/ 28-row sel"), &s);
        app_r.selection = None;

        // F. Sidebar scrolled deep (Older expanded, scroll=1500)
        app_r.older_expanded = true;
        app_r.rebuild_rows(None);
        app_r.selected_row = app_r.rows.len().saturating_sub(5);
        app_r.list_scroll_lines = 1500;
        let s = bench(10, 100, || {
            term.draw(|f| {
                ui::render(f, &mut app_r);
            })
            .unwrap();
        });
        print_row(&format!("draw {w}x{h} sidebar deep scroll (row ~1000)"), &s);
        app_r.older_expanded = false;
        app_r.rebuild_rows(None);
        app_r.list_scroll_lines = 0;

        // G. 4-pane split live VT100
        let keys: Vec<String> = app_r.data.order.iter().take(4).cloned().collect();
        app_r.open_group_panes_focus(&keys, Some(&keys[0]), false);
        for p in &mut app_r.panes {
            p.tmux_name = Some("__bench_live__".into());
            p.vt.resize(((w - 45) / 4) as usize, (h - 3) as usize);
            p.vt.feed(&burst_60);
        }
        app_r.base_focus = BaseFocus::Pane(0);
        let s = bench(10, 100, || {
            term.draw(|f| {
                ui::render(f, &mut app_r);
            })
            .unwrap();
        });
        print_row(&format!("draw {w}x{h} 4-pane split live VT100"), &s);
    }

    // H. Modal rendering (140x40)
    {
        let mut term = Terminal::new(TestBackend::new(140, 40)).unwrap();
        let mut app_m = make_real_app();

        // ProjectPicker modal
        app_m.push_modal(Modal::ProjectPicker {
            query: String::new(),
            cursor: 2,
        });
        let s = bench(10, 100, || {
            term.draw(|f| {
                ui::render(f, &mut app_m);
            })
            .unwrap();
        });
        print_row("draw 140x40 w/ ProjectPicker modal", &s);
        app_m.pop_modal();

        // NewSession modal (with filter)
        app_m.open_new_session_modal();
        if let Some(Modal::NewSession(ns)) = app_m.modals.last_mut() {
            ns.project_filter = "cor".into();
        }
        let s = bench(10, 100, || {
            term.draw(|f| {
                ui::render(f, &mut app_m);
            })
            .unwrap();
        });
        print_row("draw 140x40 w/ NewSession modal (filtered)", &s);
        app_m.pop_modal();

        // Search modal (50 hits)
        let mut eff = Vec::new();
        app_m.filter_query = "fix".into();
        app_m.open_search_modal(&mut eff);
        let s = bench(10, 100, || {
            term.draw(|f| {
                ui::render(f, &mut app_m);
            })
            .unwrap();
        });
        print_row("draw 140x40 w/ Search modal (50 hits)", &s);
        app_m.pop_modal();
    }

    println!("\n======================================================================");
    println!("4. PREVIEW BUILD & CONVERSATION LOADING");
    println!("======================================================================");
    {
        let mut term = Terminal::new(TestBackend::new(140, 40)).unwrap();
        let mut app_p = make_real_app();
        let first_key = app_p.panes[0].session_key.clone();
        app_p.panes[0].tmux_name = None;
        app_p.conversations.insert(first_key, large_conv.clone());

        // Force preview cache miss each iteration (simulates opening or resizing large conv)
        let s = bench(3, 30, || {
            app_p.panes[0].preview_cache_width = 0;
            term.draw(|f| {
                ui::render(f, &mut app_p);
            })
            .unwrap();
        });
        print_row("build_preview_lines (200 msgs, ~3000 lines)", &s);

        // Real conversation loads (up to 1 per runtime)
        let mut seen_rt = HashSet::new();
        for key in &app_p.data.order {
            let Some(sess) = app_p.data.sessions.get(key) else {
                continue;
            };
            if sess.path.is_empty() || !seen_rt.insert(sess.runtime.clone()) {
                continue;
            }
            let t0 = Instant::now();
            let msgs = data::load_conversation(sess);
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let total_bytes: usize = msgs.iter().map(|m| m.text.len()).sum();
            println!(
                "  load_conversation({:<11}) -> {:5.2} ms | {:4} msgs | {:7} bytes",
                sess.runtime,
                elapsed_ms,
                msgs.len(),
                total_bytes
            );
            if seen_rt.len() >= 6 {
                break;
            }
        }
    }

    println!("\n======================================================================");
    println!("5. VT100 EMULATOR & TMUX OCTAL UNESCAPE");
    println!("======================================================================");
    {
        let burst_cjk = make_dense_ansi_burst(55, true);
        let burst_ascii = make_dense_ansi_burst(55, false);
        let scroll_data = make_scroll_stream(500);
        let full_capture = String::from_utf8_lossy(&burst_cjk).into_owned();

        let mut vt = VtScreen::new(180, 55);
        let s = bench(10, 200, || {
            vt.feed(&burst_ascii);
        });
        println!(
            "  [info] burst_ascii={} B, burst_cjk={} B, scroll_500={} B",
            burst_ascii.len(),
            burst_cjk.len(),
            scroll_data.len()
        );
        print_row("VtScreen::feed() 55-line ASCII SGR frame", &s);

        let s = bench(10, 200, || {
            vt.feed(&burst_cjk);
        });
        print_row("VtScreen::feed() 55-line CJK SGR frame", &s);

        let s = bench(5, 50, || {
            vt.feed(&scroll_data);
        });
        print_row("VtScreen::feed() 500-line scroll burst", &s);

        let s = bench(10, 200, || {
            vt.load_full_capture(&full_capture);
        });
        print_row("VtScreen::load_full_capture() 55-line", &s);

        // render_to_buf isolated
        let mut buf = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 180, 55));
        let pal = Palette::dark();
        let s = bench(20, 300, || {
            vt.render_to_buf(
                ratatui::layout::Rect::new(0, 0, 180, 55),
                &mut buf,
                pal.foreground,
                pal.background,
                false,
                None,
                pal.selection_bg,
            );
        });
        print_row("VtScreen::render_to_buf() 180x55 focused", &s);

        let s = bench(20, 300, || {
            vt.render_to_buf(
                ratatui::layout::Rect::new(0, 0, 180, 55),
                &mut buf,
                pal.foreground,
                pal.background,
                true,
                Some((5, 10, 40, 120)),
                pal.selection_bg,
            );
        });
        print_row("VtScreen::render_to_buf() 180x55 dim+sel", &s);

        // Octal unescape
        let mut escaped = Vec::with_capacity(burst_cjk.len() * 2);
        for &b in &burst_cjk {
            if b < 0x20 || b == b'\\' {
                escaped.extend_from_slice(format!("\\{b:03o}").as_bytes());
            } else {
                escaped.push(b);
            }
        }
        let s = bench(20, 300, || {
            let out = corral_tmux::unescape_tmux_octal_bytes(&escaped);
            std::hint::black_box(out.len());
        });
        print_row("unescape_tmux_octal_bytes() (~9 KiB)", &s);
    }

    println!("\n======================================================================");
    println!("6. SEARCH MODAL & FULLTEXT SEARCH");
    println!("======================================================================");
    {
        let mut app_s = make_real_app();
        let mut eff = Vec::new();
        app_s.open_search_modal(&mut eff);

        let s = bench(5, 40, || {
            if let Some(Modal::Search { query, .. }) = app_s.modals.last_mut() {
                *query = "corral".into();
            }
            eff.clear();
            app_s.refresh_search_modal(&mut eff);
        });
        print_row("refresh_search_modal('corral') 0 cached convs", &s);

        // Now populate 16 cached conversations (~3 MiB total) to simulate real usage after browsing!
        for k in app_s
            .data
            .order
            .iter()
            .take(16)
            .cloned()
            .collect::<Vec<_>>()
        {
            app_s.conversations.insert(k, large_conv.clone());
        }
        let s = bench(3, 20, || {
            if let Some(Modal::Search { query, .. }) = app_s.modals.last_mut() {
                *query = "xyznonexistent".into();
            }
            eff.clear();
            app_s.refresh_search_modal(&mut eff);
        });
        print_row("refresh_search_modal(miss) 16 cached convs", &s);

        // Simulate typing 5 chars into Search modal
        let s = bench(2, 10, || {
            if let Some(Modal::Search { query, .. }) = app_s.modals.last_mut() {
                query.clear();
            }
            for ch in ['c', 'o', 'r', 'r', 'a'] {
                let _ = app_s.update(Action::Key(KeyEvent::new(
                    KeyCode::Char(ch),
                    KeyModifiers::NONE,
                )));
            }
        });
        print_row("Search modal typing 5 chars (in-mem only)", &s);

        // Real disk search_fulltext_candidates (TUI path using already-loaded sessions!)
        let candidates: Vec<corral_core::search::FulltextCandidate> = app_s
            .data
            .order
            .iter()
            .filter_map(|k| app_s.data.sessions.get(k))
            .map(|s| corral_core::search::FulltextCandidate {
                key: s.key.clone(),
                runtime: s.runtime.clone(),
                id: s.id.clone(),
                path: s.path.clone(),
                title: s.title.clone(),
                cwd: s.cwd.clone(),
                mtime: s.mtime,
                live: s.live,
                first_user_msg: s.first_user_msg.clone(),
                last_user_msg: s.last_user_msg.clone(),
                last_agent_msg: s.last_agent_msg.clone(),
            })
            .collect();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        for q in ["corral", "xyznonexistent999"] {
            let t0 = Instant::now();
            let hits =
                corral_core::search::search_fulltext_candidates(&candidates, q, 40, 2, &cancel);
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            println!(
                "  search_fulltext_candidates({q:?}) -> {:.1} ms ({} hits)",
                ms,
                hits.len()
            );
        }

        // Real disk search_fulltext (CLI path)
        for q in ["corral", "xyznonexistent999"] {
            let t0 = Instant::now();
            let hits = corral_core::search::search_fulltext(q, None, 40, 2);
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            println!(
                "  search_fulltext({q:?}) -> {:.1} ms ({} hits)",
                ms,
                hits.len()
            );
        }
    }

    println!("\n======================================================================");
    println!("7. MOUSE MOVE / RESIZER DRAG / POINTER HIT-TESTING");
    println!("======================================================================");
    {
        let mut term = Terminal::new(TestBackend::new(140, 40)).unwrap();
        let mut app_m = make_real_app();
        term.draw(|f| {
            ui::render(f, &mut app_m);
        })
        .unwrap();

        let s = bench(20, 500, || {
            let _ = app_m.update(Action::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column: 20,
                row: 15,
                modifiers: KeyModifiers::NONE,
            }));
        });
        print_row("Action::Mouse(Moved) update()", &s);
    }
}

#[test]
#[ignore]
fn profile_sidebar_drag() {
    use ratatui::backend::CrosstermBackend;
    use ratatui::layout::Rect;
    use ratatui::{TerminalOptions, Viewport};
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct CountingWriter(Arc<AtomicUsize>);
    impl Write for CountingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.fetch_add(buf.len(), Ordering::Relaxed);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    data::set_read_only(true);
    let conv_200 = make_large_conversation(200);
    let conv_600 = make_large_conversation(600);
    let burst_60 = make_dense_ansi_burst(58, true);

    println!("\n======================================================================");
    println!("SIDEBAR RESIZER DRAG PROFILING (CrosstermBackend<CountingWriter>, Viewport::Fixed)");
    println!("======================================================================");

    for (w, h) in [(140u16, 40u16), (220u16, 60u16)] {
        println!("\n--- Terminal {w}x{h} ---");
        let widths: Vec<u16> = (28..=72).chain((28..72).rev()).collect();

        let run_sweep = |label: &str, app: &mut AppState| {
            let counter = Arc::new(AtomicUsize::new(0));
            let mut term = Terminal::with_options(
                CrosstermBackend::new(std::io::BufWriter::with_capacity(
                    64 * 1024,
                    CountingWriter(Arc::clone(&counter)),
                )),
                TerminalOptions {
                    viewport: Viewport::Fixed(Rect::new(0, 0, w, h)),
                },
            )
            .unwrap();
            app.dragging_resizer = false;
            term.draw(|f| {
                ui::render(f, app);
            })
            .unwrap();

            app.dragging_resizer = true;
            let mut total_us = Vec::with_capacity(widths.len());
            let mut render_us = Vec::with_capacity(widths.len());
            let mut diff_us = Vec::with_capacity(widths.len());
            let mut ansi_bytes = Vec::with_capacity(widths.len());

            for &sw in &widths {
                app.sidebar_width = sw;
                counter.store(0, Ordering::Relaxed);
                let t0 = Instant::now();
                let mut r_us = 0.0_f64;
                term.draw(|f| {
                    let rt0 = Instant::now();
                    ui::render(f, app);
                    r_us = rt0.elapsed().as_secs_f64() * 1e6;
                })
                .unwrap();
                let tot = t0.elapsed().as_secs_f64() * 1e6;
                let bytes = counter.load(Ordering::Relaxed);
                total_us.push(tot);
                render_us.push(r_us);
                diff_us.push((tot - r_us).max(0.0));
                ansi_bytes.push(bytes);
            }
            app.dragging_resizer = false;

            total_us.sort_by(|a, b| a.total_cmp(b));
            render_us.sort_by(|a, b| a.total_cmp(b));
            diff_us.sort_by(|a, b| a.total_cmp(b));
            ansi_bytes.sort_unstable();
            let mid = total_us.len() / 2;
            let p95 = ((total_us.len() as f64 * 0.95) as usize).min(total_us.len() - 1);
            println!(
                "  {label:<44} total med={:>8.1}us p95={:>8.1}us | render={:>8.1}us | diff+ansi={:>7.1}us | bytes med={:>6} B",
                total_us[mid], total_us[p95], render_us[mid], diff_us[mid], ansi_bytes[mid]
            );
        };

        // 1. Live 1-pane VT100
        let mut app = make_real_app();
        app.panes[0].tmux_name = Some("__bench_live__".into());
        app.panes[0].vt.resize((w - 40) as usize, (h - 2) as usize);
        app.panes[0].vt.feed(&burst_60);
        app.base_focus = BaseFocus::Pane(0);
        run_sweep("1-pane live VT100", &mut app);

        // 2. Live 2-pane split VT100
        let mut app = make_real_app();
        let keys: Vec<String> = app.data.order.iter().take(2).cloned().collect();
        let proto_pane = app.panes[0].clone();
        app.panes.clear();
        for k in keys {
            let mut p = proto_pane.clone();
            p.session_key = k;
            p.tmux_name = Some("__bench_live__".into());
            p.vt.resize(((w - 40) / 2) as usize, (h - 2) as usize);
            p.vt.feed(&burst_60);
            app.panes.push(p);
        }
        run_sweep("2-pane split live VT100", &mut app);

        // 3. Static preview (200 msgs, 1 pane)
        let mut app = make_real_app();
        let first_key = app.panes[0].session_key.clone();
        app.panes[0].tmux_name = None;
        app.conversations.insert(first_key, conv_200.clone());
        run_sweep("1-pane static preview (200 msgs)", &mut app);

        // 4. Static preview (600 msgs, 1 pane)
        let mut app = make_real_app();
        let first_key = app.panes[0].session_key.clone();
        app.panes[0].tmux_name = None;
        app.conversations.insert(first_key, conv_600.clone());
        run_sweep("1-pane static preview (600 msgs)", &mut app);

        // 5. Static preview (200 msgs, 2-pane split)
        let mut app = make_real_app();
        let keys: Vec<String> = app.data.order.iter().take(2).cloned().collect();
        let proto_pane = app.panes[0].clone();
        app.panes.clear();
        for k in keys {
            app.conversations.insert(k.clone(), conv_200.clone());
            let mut p = proto_pane.clone();
            p.session_key = k;
            p.tmux_name = None;
            app.panes.push(p);
        }
        run_sweep("2-pane split static preview (2x200 msgs)", &mut app);
    }
}
