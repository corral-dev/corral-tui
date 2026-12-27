use corral_tui::{app, core, infra, terminal, ui};

use crate::capture::*;
use crate::effects::*;
use crate::helpers::*;
use crate::install_termination_signal_channel;
#[allow(unused_imports)]
use anyhow::Result;
#[allow(unused_imports)]
use app::action::{Action, Effect, SessionConvStamp};
#[allow(unused_imports)]
use app::state::{hit, AppState};
#[allow(unused_imports)]
use core::theme::{Palette, ThemeMode};
#[allow(unused_imports)]
use crossterm::event::{Event, EventStream, MouseEventKind};
#[allow(unused_imports)]
use futures::StreamExt;
#[allow(unused_imports)]
use infra::data::{self, SidebarLayoutDb};
#[allow(unused_imports)]
use infra::tmux::{self, TmuxStreamEvent};
#[allow(unused_imports)]
use infra::watcher::{CacheWatcher, WatchEvent};
#[allow(unused_imports)]
use ratatui::backend::TestBackend;
#[allow(unused_imports)]
use ratatui::Terminal;
#[allow(unused_imports)]
use std::collections::{HashMap, HashSet};
#[allow(unused_imports)]
use std::sync::atomic::{AtomicBool, Ordering};
#[allow(unused_imports)]
use std::sync::Arc;
#[allow(unused_imports)]
use std::time::{Duration, Instant};
#[allow(unused_imports)]
use terminal::proto::{self, PointerShape, PointerTracker};
#[allow(unused_imports)]
use terminal::TerminalSession;
#[allow(unused_imports)]
use tokio::sync::mpsc::{self, UnboundedSender};

pub(crate) struct EffectExecCtx<'a> {
    pub(crate) pending_search_query: &'a mut Option<String>,
    pub(crate) search_debounce_deadline: &'a mut Option<tokio::time::Instant>,
    pub(crate) active_search_cancel: &'a mut Arc<AtomicBool>,
    pub(crate) upgrade_plan: &'a mut Option<infra::interactive_update::ReadyToRestart>,
    pub(crate) launch_cooldown_until: &'a mut Option<Instant>,
    pub(crate) outer_colors: &'a Option<proto::TerminalColors>,
    pub(crate) capture_sched: &'a mut PaneCaptureScheduler,
    pub(crate) smartlist_client: &'a Arc<infra::smartlist::SmartListClient>,
}

pub(crate) async fn run_event_loop(
    session: &mut TerminalSession,
    app: &mut AppState,
    mut outer_colors: Option<proto::TerminalColors>,
    theme_overridden: bool,
    initial_direct_spawn: Option<(String, String, String)>,
    upgrade_plan: &mut Option<infra::interactive_update::ReadyToRestart>,
) -> Result<()> {
    let (action_tx, mut action_rx) = mpsc::unbounded_channel::<Action>();
    let (watch_tx, mut watch_rx) = mpsc::unbounded_channel::<WatchEvent>();
    let (stream_tx, mut stream_rx) = mpsc::unbounded_channel::<TmuxStreamEvent>();
    let mut term_rx = install_termination_signal_channel();

    tmux::register_stream_sink(stream_tx);

    let watch_tx_focus = watch_tx.clone();
    let _watcher = if !app.is_demo {
        Some(CacheWatcher::start(data::cache_dir(), watch_tx))
    } else {
        None
    };

    let mut ptr_tracker = PointerTracker::from_env();
    ptr_tracker.set(PointerShape::Default);
    let mut last_mouse_pos: Option<(u16, u16)> = None;
    let mut reply_filter = proto::TerminalReplyFilter::new();

    // Draw first frame immediately so `app.hits.pane_rects` has exact real dimensions
    // before syncing any live tmux pane size!
    let frame_start = Instant::now();
    session.draw_synchronized(|f| ui::render(f, app))?;
    app.last_frame_us = frame_start.elapsed().as_micros();
    app.dirty = false;

    if !app.is_demo {
        let tx_u = action_tx.clone();
        tokio::spawn(async move {
            let run_once = |tx: UnboundedSender<Action>| async move {
                let _ = tokio::task::spawn_blocking(move || {
                    // Notification and download are separate; only the user-confirmed
                    // worker prepares or installs this version.
                    let offer = infra::updater::check_for_update_blocking();
                    let _ = tx.send(Action::UpdateChecked(offer));
                })
                .await;
            };
            run_once(tx_u.clone()).await;
            let mut interval = tokio::time::interval(Duration::from_secs(30 * 60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await; // consume immediate first tick
            loop {
                interval.tick().await;
                if tx_u.is_closed() {
                    break;
                }
                run_once(tx_u.clone()).await;
            }
        });
    }

    // Defer SearchService startup until the user actually invokes Ctrl+F or catalog search,
    // saving the entire full-text index footprint in ordinary TUI sessions that never search.
    struct SearchStopGuard(Arc<AtomicBool>);
    impl Drop for SearchStopGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let search_stop_flag = Arc::new(AtomicBool::new(false));
    let _search_stop_guard = if !app.is_demo {
        Some(SearchStopGuard(Arc::clone(&search_stop_flag)))
    } else {
        None
    };

    // Shared Option A live-stream broker (OpenCode SSE observer only; socket stays owned by `corral serve`).
    struct LiveStreamStopGuard(Option<Arc<corral_core::live_stream::LiveStreamBroker>>);
    impl Drop for LiveStreamStopGuard {
        fn drop(&mut self) {
            if let Some(ref broker) = self.0 {
                broker.stop();
            }
        }
    }
    let live_stream_broker: Option<Arc<corral_core::live_stream::LiveStreamBroker>> =
        if !app.is_demo {
            let tx_ev = action_tx.clone();
            let tx_act = action_tx.clone();
            let broker = corral_core::live_stream::LiveStreamBroker::new(
                corral_core::live_stream::LiveStreamBrokerConfig {
                    emit_event: Arc::new(move |canonical_key, payload| {
                        let _ = tx_ev.send(Action::LiveStreamEvent {
                            key: canonical_key.to_string(),
                            payload,
                        });
                    }),
                    on_turn_activity: Some(Arc::new(move |canonical_key| {
                        let _ = tx_act.send(Action::LiveStreamTurnActivity {
                            key: canonical_key.to_string(),
                        });
                    })),
                    after_seq_provider: None,
                    opencode_resolver: None,
                    socket_path: None,
                    enable_socket: false,
                    enable_opencode_sse: true,
                    flush_interval: corral_core::live_stream::FLUSH_INTERVAL,
                    complete_grace: corral_core::live_stream::COMPLETE_GRACE,
                    idle_draft: corral_core::live_stream::IDLE_DRAFT_TIMEOUT,
                    max_draft_bytes: corral_core::live_stream::MAX_DRAFT_BYTES,
                },
            );
            broker.start();
            Some(broker)
        } else {
            None
        };
    let _live_stream_guard = LiveStreamStopGuard(live_stream_broker.clone());
    let mut last_watched_opencode: HashSet<String> = HashSet::new();

    let mut startup_effects = app.initial_effects();
    startup_effects.extend(app.collect_pending_chat_image_effects());
    let initial_live_tmux: Vec<String> = app
        .panes
        .iter()
        .filter_map(|p| p.tmux_name.clone())
        .filter(|n| n != "__demo_live__")
        .collect();
    if !initial_live_tmux.is_empty() {
        startup_effects.push(Effect::InjectAllPaneThemes {
            is_dark: app.palette.is_dark,
            tmux_names: initial_live_tmux,
        });
    }
    if let Some((pk, rt, cwd)) = initial_direct_spawn {
        let (pw, ph) = app.default_pane_size();
        startup_effects.push(Effect::SpawnHosted {
            pending_key: Some(pk),
            runtime: rt,
            cwd,
            width: pw,
            height: ph,
            as_split: false,
        });
    }
    startup_effects.extend(app.collect_pane_size_sync_effects());
    let mut pending_search_query: Option<String> = None;
    let mut search_debounce_deadline: Option<tokio::time::Instant> = None;
    let mut active_search_cancel = Arc::new(AtomicBool::new(false));
    let mut launch_cooldown_until: Option<Instant> = None;
    let mut capture_sched = PaneCaptureScheduler::default();
    let smartlist_client = Arc::new(infra::smartlist::SmartListClient::new());
    {
        let mut ctx = EffectExecCtx {
            pending_search_query: &mut pending_search_query,
            search_debounce_deadline: &mut search_debounce_deadline,
            active_search_cancel: &mut active_search_cancel,
            upgrade_plan,
            launch_cooldown_until: &mut launch_cooldown_until,
            outer_colors: &outer_colors,
            capture_sched: &mut capture_sched,
            smartlist_client: &smartlist_client,
        };
        if execute_effects(startup_effects, app, &action_tx, &mut ctx) {
            return Ok(());
        }
    }

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<Event>();
    let ev_task = tokio::spawn(async move {
        let mut stream = EventStream::new();
        while let Some(Ok(ev)) = stream.next().await {
            if ev_tx.send(ev).is_err() {
                break;
            }
        }
    });
    let mut clock_tick = tokio::time::interval(Duration::from_secs(15));
    clock_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut viewer_tick = tokio::time::interval(Duration::from_secs(3));
    viewer_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut liveness_tick = tokio::time::interval(Duration::from_secs(1));
    liveness_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut idle_capture_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(2),
        Duration::from_secs(2),
    );
    idle_capture_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut liveness_counter: u64 = 0;
    let mut rescan_backoff_secs: u64 = 3;
    let mut next_rescan_at = tokio::time::Instant::now() + Duration::from_secs(3);

    // Adaptive pacing for resize/drag redraws + authoritative `%output`-driven captures
    let mut stream_dirty = false;
    let mut last_draw = Instant::now();
    let mut last_input_at = Instant::now() - Duration::from_secs(5);
    let mut stream_flush_deadline: Option<tokio::time::Instant> = None;
    let mut capture_flush_deadline: Option<tokio::time::Instant> = None;

    // 90ms pure-async debounce for outer terminal window resize -> tmux pane resize
    let mut resize_sync_deadline: Option<tokio::time::Instant> = None;
    let reload_in_flight = Arc::new(AtomicBool::new(false));
    let mut last_snap_fp = if !app.is_demo {
        data::snapshot_fingerprint()
    } else {
        (0, 0, 0)
    };
    let mut last_hosted_sig = if !app.is_demo {
        data::hosted_sessions_sig()
    } else {
        0
    };

    loop {
        if let Some(ref broker) = live_stream_broker {
            let watched_oc: HashSet<String> = app
                .panes
                .iter()
                .filter(|p| p.is_chat_view())
                .filter_map(|p| p.session_key.strip_prefix("opencode:").map(str::to_string))
                .collect();
            if watched_oc != last_watched_opencode {
                broker.set_watched_opencode(watched_oc.clone());
                last_watched_opencode = watched_oc;
            }
        }
        if app.dirty {
            let frame_start = Instant::now();
            session.draw_synchronized(|f| ui::render(f, app))?;
            app.last_frame_us = frame_start.elapsed().as_micros();
            app.dirty = false;
            stream_dirty = false;
            stream_flush_deadline = None;
            last_draw = Instant::now();
            if let Some((mx, my)) = last_mouse_pos {
                update_pointer_shape(app, mx, my, &mut ptr_tracker);
            }

            {
                let mut post_effects = app.collect_missing_model_effects();
                post_effects.extend(app.collect_pending_chat_image_effects());
                if !post_effects.is_empty() {
                    let mut ctx = EffectExecCtx {
                        pending_search_query: &mut pending_search_query,
                        search_debounce_deadline: &mut search_debounce_deadline,
                        active_search_cancel: &mut active_search_cancel,
                        upgrade_plan,
                        launch_cooldown_until: &mut launch_cooldown_until,
                        outer_colors: &outer_colors,
                        capture_sched: &mut capture_sched,
                        smartlist_client: &smartlist_client,
                    };
                    let _ = execute_effects(post_effects, app, &action_tx, &mut ctx);
                }
            }
            if resize_sync_deadline.is_none() && !app.dragging_resizer {
                let sync_effects = app.collect_pane_size_sync_effects();
                let mut ctx = EffectExecCtx {
                    pending_search_query: &mut pending_search_query,
                    search_debounce_deadline: &mut search_debounce_deadline,
                    active_search_cancel: &mut active_search_cancel,
                    upgrade_plan,
                    launch_cooldown_until: &mut launch_cooldown_until,
                    outer_colors: &outer_colors,
                    capture_sched: &mut capture_sched,
                    smartlist_client: &smartlist_client,
                };
                if execute_effects(sync_effects, app, &action_tx, &mut ctx) {
                    break;
                }
            }
        }

        let stream_sleep = async {
            match stream_flush_deadline {
                Some(dl) => tokio::time::sleep_until(dl).await,
                None => std::future::pending::<()>().await,
            }
        };
        let capture_sleep = async {
            match capture_flush_deadline {
                Some(dl) => tokio::time::sleep_until(dl).await,
                None => std::future::pending::<()>().await,
            }
        };
        let resize_sleep = async {
            match resize_sync_deadline {
                Some(dl) => tokio::time::sleep_until(dl).await,
                None => std::future::pending::<()>().await,
            }
        };
        let search_sleep = async {
            match search_debounce_deadline {
                Some(dl) => tokio::time::sleep_until(dl).await,
                None => std::future::pending::<()>().await,
            }
        };
        let has_hud_anim = app
            .panes
            .iter()
            .any(|p| p.hud_locating.is_some() || p.hud_locate_error.is_some());
        let has_sidebar_anim = app.has_sidebar_animation();
        let has_notif_anim = app.notifications.has_animation();
        let has_chat_stream_anim = !app.is_demo
            && app.window_focused
            && (app
                .chat_fast_poll_until
                .is_some_and(|dl| Instant::now() < dl)
                || app.panes.iter().any(|p| {
                    p.is_chat_view()
                        && (p.chat_sending
                            || !p.chat_streaming_text.is_empty()
                            || p.chat_stream_anchor_prompt.is_some()
                            || p.chat_working_status.is_some()
                            || app
                                .lookup_session(&p.session_key)
                                .is_some_and(|s| s.live && s.dot == data::AttentionDot::Working))
                }));
        let has_tool_spinner_anim = app.window_focused
            && (app.panes.iter().any(|p| {
                p.is_chat_view() && p.chat_tool_groups.iter().any(|g| g.spinner_col.is_some())
            }) || matches!(
                app.top_modal(),
                Some(app::modal::Modal::ToolActivity { tools, .. })
                    if tools.iter().any(|t| t.status == "running")
            ));
        // Use elapsed wall/monotonic seconds, not a relative sleep reset by
        // every terminal event. Only run this timer while the panel is active.
        let next_update_second = match (&app.update_panel, app.update_panel_visible) {
            (Some(app::updates::UpdatePanel::Running { started, .. }), true) => {
                Some(tokio::time::Instant::from_std(
                    *started + Duration::from_secs(started.elapsed().as_secs() + 1),
                ))
            }
            _ => None,
        };
        let update_elapsed_sleep = async {
            match next_update_second {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };
        let hud_anim_sleep = async {
            if has_sidebar_anim || has_notif_anim {
                tokio::time::sleep(app::state::SIDEBAR_ANIM_TICK).await;
            } else if has_hud_anim {
                tokio::time::sleep(Duration::from_millis(80)).await;
            } else if has_chat_stream_anim || has_tool_spinner_anim {
                tokio::time::sleep(Duration::from_millis(120)).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let notif_deadline_sleep = async {
            match app
                .notifications
                .next_deadline(data::now_epoch(), Instant::now())
            {
                Some(dl) => {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(dl)).await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        let reply_filter_sleep = async {
            match reply_filter.pending_deadline() {
                Some(dl) => {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(dl)).await;
                }
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            biased;
            Some(()) = term_rx.recv() => {
                if app.may_quit_for_update() {
                    break;
                }
            }
            _ = update_elapsed_sleep => {
                app.dirty = true;
            }
            maybe_ev = ev_rx.recv() => {
                let Some(first_ev) = maybe_ev else {
                    break;
                };
                // Coalesce burst Resize / Mouse(Drag) / Mouse(Moved) events already queued in channel
                // without ever polling EventStream with a noop waker.
                let mut batch = vec![first_ev];
                while batch.len() < 128 {
                    match ev_rx.try_recv() {
                        Ok(ev) => {
                            let coalesce = matches!(
                                (batch.last(), &ev),
                                (Some(Event::Resize(_, _)), Event::Resize(_, _))
                                    | (
                                        Some(Event::Mouse(crossterm::event::MouseEvent {
                                            kind: MouseEventKind::Drag(_),
                                            ..
                                        })),
                                        Event::Mouse(crossterm::event::MouseEvent {
                                            kind: MouseEventKind::Drag(_),
                                            ..
                                        })
                                    )
                                    | (
                                        Some(Event::Mouse(crossterm::event::MouseEvent {
                                            kind: MouseEventKind::Moved,
                                            ..
                                        })),
                                        Event::Mouse(crossterm::event::MouseEvent {
                                            kind: MouseEventKind::Moved,
                                            ..
                                        })
                                    )
                            );
                            if coalesce {
                                *batch.last_mut().unwrap() = ev;
                            } else {
                                batch.push(ev);
                            }
                        }
                        Err(_) => break,
                    }
                }
                let was_dragging = app.dragging_resizer;
                let mut saw_resize_or_drag = false;
                let mut quit_now = false;
                let filter_now = Instant::now();
                let mut filtered_batch: Vec<Event> = Vec::with_capacity(batch.len());
                let mut late_theme_mode: Option<ThemeMode> = None;
                for raw_ev in batch {
                    let out = reply_filter.push(raw_ev, filter_now);
                    if let Some(fg) = out.fg_report {
                        match outer_colors.as_mut() {
                            Some(c) => c.fg = Some(fg),
                            None => {
                                let current_mode = if app.palette.is_dark {
                                    ThemeMode::Dark
                                } else {
                                    ThemeMode::Light
                                };
                                outer_colors = Some(proto::TerminalColors {
                                    mode: current_mode,
                                    fg: Some(fg),
                                    bg: None,
                                });
                            }
                        }
                    }
                    if let Some(bg) = out.bg_report {
                        let current_mode = if app.palette.is_dark {
                            ThemeMode::Dark
                        } else {
                            ThemeMode::Light
                        };
                        let next_mode = out.theme_mode.unwrap_or(current_mode);
                        match outer_colors.as_mut() {
                            Some(c) => {
                                c.bg = Some(bg);
                                if let Some(m) = out.theme_mode {
                                    c.mode = m;
                                }
                            }
                            None => {
                                outer_colors = Some(proto::TerminalColors {
                                    mode: next_mode,
                                    fg: None,
                                    bg: Some(bg),
                                });
                            }
                        }
                    }
                    if let Some(mode) = out.theme_mode {
                        if !theme_overridden {
                            late_theme_mode = Some(mode);
                        }
                    }
                    filtered_batch.extend(out.events);
                }
                if let Some(mode) = late_theme_mode {
                    let effects = app.update(Action::ThemeChanged(mode));
                    let mut ctx = EffectExecCtx {
                        pending_search_query: &mut pending_search_query,
                        search_debounce_deadline: &mut search_debounce_deadline,
                        active_search_cancel: &mut active_search_cancel,
                        upgrade_plan,
                        launch_cooldown_until: &mut launch_cooldown_until,
                        outer_colors: &outer_colors,
                        capture_sched: &mut capture_sched,
                        smartlist_client: &smartlist_client,
                    };
                    if execute_effects(effects, app, &action_tx, &mut ctx) {
                        quit_now = true;
                    }
                }
                for ev in filtered_batch {
                    if quit_now {
                        break;
                    }
                    let is_resize = matches!(ev, Event::Resize(_, _));
                    let is_drag = matches!(
                        ev,
                        Event::Mouse(crossterm::event::MouseEvent {
                            kind: MouseEventKind::Drag(_),
                            ..
                        })
                    );
                    if matches!(
                        ev,
                        Event::Key(_)
                            | Event::Paste(_)
                            | Event::Mouse(crossterm::event::MouseEvent {
                                kind: MouseEventKind::Down(_)
                                    | MouseEventKind::ScrollUp
                                    | MouseEventKind::ScrollDown,
                                ..
                            })
                    ) {
                        last_input_at = Instant::now();
                    }
                    if is_resize {
                        resize_sync_deadline =
                            Some(tokio::time::Instant::now() + Duration::from_millis(90));
                    }
                    if is_resize || is_drag {
                        saw_resize_or_drag = true;
                    }
                    let mut mouse_pos_this_event: Option<(u16, u16)> = None;
                    let action = match ev {
                        Event::Key(k) => Some(Action::Key(k)),
                        Event::Mouse(m) => {
                            last_mouse_pos = Some((m.column, m.row));
                            mouse_pos_this_event = Some((m.column, m.row));
                            Some(Action::Mouse(m))
                        }
                        Event::Paste(text) => {
                            if let Some(mode) = proto::parse_dec2031_theme_report(&text) {
                                Some(Action::ThemeChanged(mode))
                            } else {
                                Some(Action::Paste(text))
                            }
                        }
                        Event::Resize(w, h) => {
                            let _ = session.handle_resize(w, h);
                            Some(Action::Resize)
                        }
                        Event::FocusGained => {
                            let _ = session.sync_size();
                            ptr_tracker.reassert();
                            capture_sched.mark_all_open_dirty(app, Instant::now());
                            if !app.is_demo {
                                let _ = watch_tx_focus.send(WatchEvent::CacheChanged);
                            }
                            Some(Action::FocusChanged(true))
                        }
                        Event::FocusLost => Some(Action::FocusChanged(false)),
                    };
                    if let Some(act) = action {
                        let effects = app.update(act);
                        if let Some((mx, my)) = mouse_pos_this_event {
                            update_pointer_shape(app, mx, my, &mut ptr_tracker);
                        }
                        let mut ctx = EffectExecCtx {
                            pending_search_query: &mut pending_search_query,
                            search_debounce_deadline: &mut search_debounce_deadline,
                            active_search_cancel: &mut active_search_cancel,
                            upgrade_plan,
                            launch_cooldown_until: &mut launch_cooldown_until,
                            outer_colors: &outer_colors,
                            capture_sched: &mut capture_sched,
            smartlist_client: &smartlist_client,
                        };
                        if execute_effects(effects, app, &action_tx, &mut ctx) {
                            quit_now = true;
                            break;
                        }
                    }
                }
                if quit_now {
                    break;
                }
                capture_sched.flush_due(
                    app,
                    last_input_at,
                    &action_tx,
                    &mut capture_flush_deadline,
                );
                // Cancel any pending debounced disk search if user dismissed the Search modal
                if !matches!(app.top_modal(), Some(app::modal::Modal::Search { .. })) {
                    if pending_search_query.is_some() || search_debounce_deadline.is_some() {
                        pending_search_query = None;
                        search_debounce_deadline = None;
                    }
                    active_search_cancel.store(true, Ordering::Relaxed);
                }
                // When sidebar drag finishes, trigger one clean unified resize sync
                let drag_just_finished = was_dragging && !app.dragging_resizer;
                if drag_just_finished {
                    resize_sync_deadline =
                        Some(tokio::time::Instant::now() + Duration::from_millis(25));
                }
                // Pace high-frequency resize/drag redraws: 120Hz (8ms) for lightweight
                // sidebar ghost-rail drag, 60Hz (16ms) for outer window resizes.
                let drag_budget = if app.dragging_resizer {
                    Duration::from_millis(8)
                } else {
                    Duration::from_millis(16)
                };
                if saw_resize_or_drag
                    && !drag_just_finished
                    && app.dirty
                    && last_draw.elapsed() < drag_budget
                {
                    app.dirty = false;
                    stream_dirty = true;
                    if stream_flush_deadline.is_none() {
                        let rem = drag_budget.saturating_sub(last_draw.elapsed());
                        stream_flush_deadline = Some(tokio::time::Instant::now() + rem);
                    }
                }
            }
            Some(TmuxStreamEvent::OutputBytes { tmux_name, bytes }) = stream_rx.recv() => {
                let now = Instant::now();
                if app
                    .panes
                    .iter()
                    .any(|p| p.is_chat_view() && p.tmux_name.as_deref() == Some(tmux_name.as_str()))
                {
                    spawn_open_pane_freshness_check(app, &action_tx);
                }
                capture_sched.observe_output(app, &tmux_name, &bytes, now);
                let mut drained = 0usize;
                while drained < 512 {
                    match stream_rx.try_recv() {
                        Ok(TmuxStreamEvent::OutputBytes { tmux_name, bytes }) => {
                            capture_sched.observe_output(app, &tmux_name, &bytes, now);
                            drained += 1;
                        }
                        Err(_) => break,
                    }
                }
                capture_sched.flush_due(
                    app,
                    last_input_at,
                    &action_tx,
                    &mut capture_flush_deadline,
                );
            }
            _ = capture_sleep => {
                capture_flush_deadline = None;
                capture_sched.flush_due(
                    app,
                    last_input_at,
                    &action_tx,
                    &mut capture_flush_deadline,
                );
            }
            _ = stream_sleep => {
                stream_flush_deadline = None;
                if stream_dirty {
                    app.dirty = true;
                    stream_dirty = false;
                }
            }
            _ = search_sleep => {
                search_debounce_deadline = None;
                if let Some(query) = pending_search_query.take() {
                    active_search_cancel.store(true, Ordering::Relaxed);
                    let cancel = Arc::new(AtomicBool::new(false));
                    active_search_cancel = cancel.clone();
                    let candidates: Vec<corral_core::search::FulltextCandidate> = app
                        .data
                        .order
                        .iter()
                        .filter(|k| !app.tombstones.contains(*k))
                        .filter_map(|k| app.lookup_session(k))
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
                    let titles_map: HashMap<String, String> = app
                        .data
                        .sessions
                        .iter()
                        .map(|(k, s)| (k.clone(), s.title.clone()))
                        .collect();
                    let existing_keys: HashSet<String> =
                        app.data.sessions.keys().cloned().collect();
                    let runtimes: Vec<_> = app.installed_runtime_ids().map(str::to_string).collect();
                    let tx_s = action_tx.clone();
                    let lazy_stop = Arc::clone(&search_stop_flag);
                    tokio::task::spawn_blocking(move || {
                        let svc = corral_core::search_index::global_search_service();
                        if !svc.is_started() {
                            svc.start_background(lazy_stop);
                        }
                        if !svc.is_ready() {
                            let deadline = std::time::Instant::now() + Duration::from_millis(220);
                            while !svc.is_ready()
                                && !cancel.load(Ordering::Relaxed)
                                && std::time::Instant::now() < deadline
                            {
                                std::thread::sleep(Duration::from_millis(15));
                            }
                        }
                        if svc.is_ready() {
                            let snap = svc.snapshot();
                            let progress = if snap.entries.len() < snap.catalog.len() {
                                Some((snap.entries.len(), snap.catalog.len()))
                            } else {
                                None
                            };
                            let outcome = snap.search_page(
                                &snap.catalog,
                                &query,
                                Some(&runtimes),
                                0,
                                50,
                                3,
                                &titles_map,
                            );
                            if cancel.load(Ordering::Relaxed) {
                                return;
                            }
                            let mut extra_sessions = Vec::new();
                            let mut hits = Vec::with_capacity(outcome.matches.len());
                            for (snap_s, m) in outcome.matches {
                                if !existing_keys.contains(&snap_s.key()) {
                                    extra_sessions.push(session_item_from_snapshot(&snap_s));
                                }
                                let snippet =
                                    m.lines.first().map(|l| l.text.clone()).unwrap_or_default();
                                let lines = m
                                    .lines
                                    .into_iter()
                                    .map(|l| app::modal::SearchMatchLine {
                                        role: l.role,
                                        text: l.text,
                                        spans: l.spans,
                                    })
                                    .collect();
                                hits.push(app::modal::SearchHit {
                                    key: m.key,
                                    score: m.score,
                                    title_indices: Vec::new(),
                                    snippet,
                                    lines,
                                    total_hits: m.total_hits,
                                });
                            }
                            let _ = tx_s.send(Action::FulltextResults {
                                query,
                                hits,
                                extra_sessions,
                                total_matched: outcome.total,
                                index_progress: progress,
                                append: false,
                            });
                        } else {
                            let matches = corral_core::search::search_fulltext_candidates(
                                &candidates,
                                &query,
                                50,
                                3,
                                &cancel,
                            );
                            if cancel.load(Ordering::Relaxed) {
                                return;
                            }
                            let total_matched = matches.len();
                            let hits: Vec<app::modal::SearchHit> = matches
                                .into_iter()
                                .map(|m| {
                                    let snippet =
                                        m.lines.first().map(|l| l.text.clone()).unwrap_or_default();
                                    let lines = m
                                        .lines
                                        .into_iter()
                                        .map(|l| app::modal::SearchMatchLine {
                                            role: l.role,
                                            text: l.text,
                                            spans: l.spans,
                                        })
                                        .collect();
                                    app::modal::SearchHit {
                                        key: m.key,
                                        score: m.score,
                                        title_indices: Vec::new(),
                                        snippet,
                                        lines,
                                        total_hits: m.total_hits,
                                    }
                                })
                                .collect();
                            let _ = tx_s.send(Action::FulltextResults {
                                query,
                                hits,
                                extra_sessions: Vec::new(),
                                total_matched,
                                index_progress: None,
                                append: false,
                            });
                        }
                    });
                }
            }
            _ = resize_sleep => {
                resize_sync_deadline = None;
                app.invalidate_pane_sizes();
                let sync_effects = app.collect_pane_size_sync_effects();
                let mut ctx = EffectExecCtx {
                    pending_search_query: &mut pending_search_query,
                    search_debounce_deadline: &mut search_debounce_deadline,
                    active_search_cancel: &mut active_search_cancel,
                    upgrade_plan,
                    launch_cooldown_until: &mut launch_cooldown_until,
                    outer_colors: &outer_colors,
                    capture_sched: &mut capture_sched,
            smartlist_client: &smartlist_client,
                };
                if execute_effects(sync_effects, app, &action_tx, &mut ctx) {
                    break;
                }
                app.dirty = true;
            }
            Some(bg_action) = action_rx.recv() => {
                let finished_capture = match &bg_action {
                    Action::LiveSnapshot { tmux_name, .. }
                    | Action::LiveCaptureFailed { tmux_name } => Some(tmux_name.clone()),
                    _ => None,
                };
                if let Some(ref tname) = finished_capture {
                    capture_sched.mark_finished(tname);
                }
                let effects = app.update(bg_action);
                let mut ctx = EffectExecCtx {
                    pending_search_query: &mut pending_search_query,
                    search_debounce_deadline: &mut search_debounce_deadline,
                    active_search_cancel: &mut active_search_cancel,
                    upgrade_plan,
                    launch_cooldown_until: &mut launch_cooldown_until,
                    outer_colors: &outer_colors,
                    capture_sched: &mut capture_sched,
            smartlist_client: &smartlist_client,
                };
                if execute_effects(effects, app, &action_tx, &mut ctx) {
                    break;
                }
                if finished_capture.is_some() {
                    capture_sched.flush_due(
                        app,
                        last_input_at,
                        &action_tx,
                        &mut capture_flush_deadline,
                    );
                }
            }
            _ = reply_filter_sleep => {
                let flushed = reply_filter.flush_expired(Instant::now());
                let mut quit_now = false;
                for ev in flushed {
                    if let Event::Key(k) = ev {
                        last_input_at = Instant::now();
                        let effects = app.update(Action::Key(k));
                        let mut ctx = EffectExecCtx {
                            pending_search_query: &mut pending_search_query,
                            search_debounce_deadline: &mut search_debounce_deadline,
                            active_search_cancel: &mut active_search_cancel,
                            upgrade_plan,
                            launch_cooldown_until: &mut launch_cooldown_until,
                            outer_colors: &outer_colors,
                            capture_sched: &mut capture_sched,
                            smartlist_client: &smartlist_client,
                        };
                        if execute_effects(effects, app, &action_tx, &mut ctx) {
                            quit_now = true;
                            break;
                        }
                    }
                }
                if quit_now {
                    break;
                }
            }
            _ = notif_deadline_sleep => {
                let effects = app.update(Action::Tick);
                let mut ctx = EffectExecCtx {
                    pending_search_query: &mut pending_search_query,
                    search_debounce_deadline: &mut search_debounce_deadline,
                    active_search_cancel: &mut active_search_cancel,
                    upgrade_plan,
                    launch_cooldown_until: &mut launch_cooldown_until,
                    outer_colors: &outer_colors,
                    capture_sched: &mut capture_sched,
                    smartlist_client: &smartlist_client,
                };
                if execute_effects(effects, app, &action_tx, &mut ctx) {
                    break;
                }
            }
            _ = hud_anim_sleep => {
                if has_chat_stream_anim {
                    app.dirty = true;
                    spawn_open_pane_freshness_check(app, &action_tx);
                } else if has_tool_spinner_anim {
                    app.dirty = true;
                }
                if has_sidebar_anim || has_notif_anim {
                    app.dirty = true;
                }
                let effects = app.update(Action::Tick);
                let mut ctx = EffectExecCtx {
                    pending_search_query: &mut pending_search_query,
                    search_debounce_deadline: &mut search_debounce_deadline,
                    active_search_cancel: &mut active_search_cancel,
                    upgrade_plan,
                    launch_cooldown_until: &mut launch_cooldown_until,
                    outer_colors: &outer_colors,
                    capture_sched: &mut capture_sched,
            smartlist_client: &smartlist_client,
                };
                if execute_effects(effects, app, &action_tx, &mut ctx) {
                    break;
                }
            }
            _ = liveness_tick.tick() => {
                liveness_counter = liveness_counter.wrapping_add(1);
                if !app.is_demo && app.window_focused && !app.dragging_resizer {
                    let fp = data::snapshot_fingerprint();
                    let snap_changed = fp != last_snap_fp;
                    let hosted_changed = if liveness_counter.is_multiple_of(4) {
                        let sig = data::hosted_sessions_sig();
                        let ch = sig != last_hosted_sig;
                        last_hosted_sig = sig;
                        ch
                    } else {
                        false
                    };
                    if snap_changed {
                        last_snap_fp = fp;
                        rescan_backoff_secs = 3;
                    }
                    let in_cooldown = launch_cooldown_until.is_some_and(|dl| Instant::now() < dl);
                    let any_locating = app.panes.iter().any(|p| p.hud_locating.is_some());
                    let due_rescan = !in_cooldown
                        && !any_locating
                        && tokio::time::Instant::now() >= next_rescan_at;
                    if (snap_changed || hosted_changed || due_rescan)
                        && !reload_in_flight.swap(true, Ordering::AcqRel)
                    {
                        if due_rescan {
                            rescan_backoff_secs = (rescan_backoff_secs + 2).min(10);
                            next_rescan_at = tokio::time::Instant::now()
                                + Duration::from_secs(rescan_backoff_secs);
                        }
                        let cur_rev = app.data.layout_revision;
                        let tombs = app.tombstones.clone();
                        let tx = action_tx.clone();
                        let inflight = reload_in_flight.clone();
                        let ro = app.read_only;
                        tokio::task::spawn_blocking(move || {
                            let db = SidebarLayoutDb::default_db();
                            let rev = db.read_revision();
                            if rev > cur_rev {
                                let mut ws = data::WorkspaceData::default();
                                db.load_into(&mut ws);
                                let _ = tx.send(Action::LayoutReloaded(ws));
                            }
                            if snap_changed || hosted_changed {
                                let fresh = data::load_real_workspace(&tombs);
                                let _ = tx.send(Action::WorkspaceReloaded(fresh));
                            } else if due_rescan && !ro {
                                let rescan_ws = data::rescan_snapshot_and_load(&tombs);
                                let _ = tx.send(Action::WorkspaceReloaded(rescan_ws));
                            }
                            inflight.store(false, Ordering::Release);
                        });
                    }
                    let chat_active = app
                        .chat_fast_poll_until
                        .is_some_and(|dl| Instant::now() < dl)
                        || app.panes.iter().any(|p| {
                            p.is_chat_view()
                                && (p.chat_sending
                                    || !app.optimistic_msgs_for(&p.session_key).is_empty()
                                    || !p.chat_streaming_text.is_empty()
                                    || p.chat_stream_anchor_prompt.is_some()
                                    || p.chat_working_status.is_some()
                                    || app.lookup_session(&p.session_key).is_some_and(|s| {
                                        s.live && s.dot == data::AttentionDot::Working
                                    }))
                        });
                    if chat_active {
                        spawn_open_pane_freshness_check(app, &action_tx);
                    }
                }
            }
            Some(WatchEvent::CacheChanged) = watch_rx.recv() => {
                if !app.is_demo
                    && app.window_focused
                    && !reload_in_flight.swap(true, Ordering::AcqRel)
                {
                    let fp = data::snapshot_fingerprint();
                    let snap_changed = fp != last_snap_fp;
                    last_snap_fp = fp;
                    let cur_rev = app.data.layout_revision;
                    let tombs = app.tombstones.clone();
                    let tx = action_tx.clone();
                    let inflight = reload_in_flight.clone();
                    tokio::task::spawn_blocking(move || {
                        let db = SidebarLayoutDb::default_db();
                        let rev = db.read_revision();
                        if rev > cur_rev {
                            let mut ws = data::WorkspaceData::default();
                            db.load_into(&mut ws);
                            let _ = tx.send(Action::LayoutReloaded(ws));
                        }
                        if snap_changed {
                            let fresh = data::load_real_workspace(&tombs);
                            let _ = tx.send(Action::WorkspaceReloaded(fresh));
                        }
                        inflight.store(false, Ordering::Release);
                    });
                }
            }
            _ = viewer_tick.tick() => {
                if !app.is_demo && app.window_focused {
                    spawn_open_pane_freshness_check(app, &action_tx);
                }
                if !app.is_demo {
                    let mut periodic_effects = app.collect_unresolved_model_effects();
                    periodic_effects.push(Effect::LoadCocoState);
                    if !periodic_effects.is_empty() {
                        let mut ctx = EffectExecCtx {
                            pending_search_query: &mut pending_search_query,
                            search_debounce_deadline: &mut search_debounce_deadline,
                            active_search_cancel: &mut active_search_cancel,
                            upgrade_plan,
                            launch_cooldown_until: &mut launch_cooldown_until,
                            outer_colors: &outer_colors,
                            capture_sched: &mut capture_sched,
                            smartlist_client: &smartlist_client,
                        };
                        if execute_effects(periodic_effects, app, &action_tx, &mut ctx) {
                            break;
                        }
                    }
                }
                if !app.is_demo && !app.read_only {
                    if corral_core::model_switch::has_any_pending_switches() {
                        struct IdleSwitchCandidate {
                            key: String,
                            runtime: String,
                            id: String,
                            path: String,
                            cwd: String,
                            tmux_name: String,
                            width: u16,
                            height: u16,
                        }
                        let idle_candidates: Vec<IdleSwitchCandidate> = app
                            .data
                            .sessions
                            .values()
                            .filter_map(|s| {
                                if s.dot == data::AttentionDot::Working {
                                    return None;
                                }
                                let tname = s.hosted_tmux_name.as_ref()?;
                                if tname == "__demo_live__" {
                                    return None;
                                }
                                corral_core::model_switch::find_pending_switch_id(
                                    &s.runtime,
                                    &s.id,
                                    Some(tname),
                                )?;
                                let (width, height) = app
                                    .panes
                                    .iter()
                                    .enumerate()
                                    .find(|(_, p)| p.session_key == s.key)
                                    .and_then(|(i, _)| app.hits.pane_rects.get(i))
                                    .filter(|r| r.width >= 40 && r.height >= 12)
                                    .map(|r| (r.width, r.height))
                                    .unwrap_or((120, 36));
                                Some(IdleSwitchCandidate {
                                    key: s.key.clone(),
                                    runtime: s.runtime.clone(),
                                    id: s.id.clone(),
                                    path: s.path.clone(),
                                    cwd: s.cwd.clone(),
                                    tmux_name: tname.clone(),
                                    width,
                                    height,
                                })
                            })
                            .collect();
                        if !idle_candidates.is_empty() {
                            let tx_flush = action_tx.clone();
                            tokio::task::spawn_blocking(move || {
                                for c in idle_candidates {
                                    if let Some((m, e, cat)) =
                                        tmux::flush_pending_model_switch_for_session(
                                            &c.runtime,
                                            &c.id,
                                            &c.path,
                                            &c.cwd,
                                            &c.tmux_name,
                                            false,
                                            c.width,
                                            c.height,
                                        )
                                    {
                                        let _ = tx_flush.send(Action::SessionModelLoaded {
                                            started: Instant::now(),
                                            key: c.key,
                                            model: m,
                                            effort: e,
                                            catalog: Some(cat),
                                        });
                                    }
                                }
                            });
                        }
                    }
                    let claims: Vec<(String, u16, u16)> = app
                        .panes
                        .iter()
                        .enumerate()
                        .filter_map(|(i, p)| {
                            let tname = p.tmux_name.as_ref()?;
                            if tname == "__demo_live__" {
                                return None;
                            }
                            let r = app.hits.pane_rects.get(i)?;
                            if r.width < 10 || r.height < 4 {
                                return None;
                            }
                            Some((tname.clone(), r.width, r.height))
                        })
                        .collect();
                    if !claims.is_empty() {
                        tokio::task::spawn_blocking(move || {
                            for (tname, w, h) in claims {
                                // Background lease renewal must NEVER steal pane size (`bump_used_at = false`).
                                data::claim_host_view(&tname, w, h, false);
                            }
                        });
                    }
                }
            }
            _ = idle_capture_tick.tick() => {
                if !app.is_demo && !app.dragging_resizer {
                    capture_sched.mark_all_open_dirty(app, Instant::now());
                    capture_sched.flush_due(
                        app,
                        last_input_at,
                        &action_tx,
                        &mut capture_flush_deadline,
                    );
                }
            }
            _ = clock_tick.tick() => {
                if app.window_focused {
                    app.dirty = true;
                }
            }
        }
    }

    ev_task.abort();
    ptr_tracker.reset();
    Ok(())
}
