//! `corral-tui-rs` — Modern Event-Driven Rust TUI for Corral.
//!
//! Architecture:
//! - Pure TEA state machine (`app::state::AppState::update(Action) -> Vec<Effect>`)
//! - `tokio::select!` async event loop (`EventStream` + macOS `kqueue` watcher + `tmux -C` `%output` wakeups)
//! - Authoritative `tmux capture-pane -p -e` rendering paced by `%output` + DEC 2026 VSync (zero VT drift)
//! - 90ms pure-async resize debounce (zero stdin race, zero line-by-line flicker)
//! - Dirty-flag rendering wrapped in DEC Mode 2026 Synchronized Output (0% idle CPU, zero tearing)
//! - Embedded in-process `seshkit-core` conversation loader (zero subprocess fork)

use corral_tui::{app, core, infra, terminal, ui};

use anyhow::Result;
use app::action::{Action, Effect, SessionConvStamp};
use app::state::{hit, AppState};
use core::theme::{Palette, ThemeMode};
use crossterm::event::{Event, EventStream, MouseEventKind};
use futures::StreamExt;
use infra::data::{self, SidebarLayoutDb};
use infra::tmux::{self, TmuxStreamEvent};
use infra::watcher::{CacheWatcher, WatchEvent};
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use terminal::proto::{self, PointerShape, PointerTracker};
use terminal::TerminalSession;
use tokio::sync::mpsc::{self, UnboundedSender};

struct CliArgs {
    demo: bool,
    theme: Option<ThemeMode>,
    read_only: bool,
    bench: bool,
    render_test: Option<(u16, u16)>,
    focus: Option<String>,
    tmux: Option<String>,
    direct_launch: Option<(String, String)>,
}

fn parse_args() -> CliArgs {
    let mut args = CliArgs {
        demo: false,
        theme: None,
        read_only: false,
        bench: false,
        render_test: None,
        focus: std::env::var("CORRAL_DIRECT_FOCUS")
            .ok()
            .filter(|s| !s.is_empty()),
        tmux: std::env::var("CORRAL_DIRECT_TMUX")
            .ok()
            .filter(|s| !s.is_empty()),
        direct_launch: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--demo" => {
                args.demo = true;
                args.read_only = true;
            }
            "--read-only" => args.read_only = true,
            "--bench" => args.bench = true,
            "--focus" => {
                if let Some(v) = it.next() {
                    if !v.trim().is_empty() {
                        args.focus = Some(v);
                    }
                }
            }
            "--tmux" => {
                if let Some(v) = it.next() {
                    if !v.trim().is_empty() {
                        args.tmux = Some(v);
                    }
                }
            }
            "--direct-launch" => {
                if let Some(rt) = it.next() {
                    let cwd = it.next().unwrap_or_else(|| {
                        std::env::current_dir()
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into_owned())
                    });
                    args.direct_launch = Some((rt, cwd));
                }
            }
            "--theme" => {
                if let Some(v) = it.next() {
                    if v.eq_ignore_ascii_case("light") {
                        args.theme = Some(ThemeMode::Light);
                    } else if v.eq_ignore_ascii_case("dark") {
                        args.theme = Some(ThemeMode::Dark);
                    }
                }
            }
            "--render-test" => {
                if let Some(v) = it.next() {
                    if let Some((w, h)) = v.split_once('x') {
                        if let (Ok(wu), Ok(hu)) = (w.parse::<u16>(), h.parse::<u16>()) {
                            args.render_test = Some((wu, hu));
                        }
                    }
                }
            }
            "--version" | "-V" => {
                println!("corral-tui-rs {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--help" | "-h" => {
                println!(concat!(
                    "corral-tui-rs v",
                    env!("CARGO_PKG_VERSION"),
                    " — Modern Event-Driven Rust TUI for Corral\n\n\
                     OPTIONS:\n  \
                       --version, -V           Print version and exit\n  \
                       --demo                  Run with synthetic demo sessions\n  \
                       --theme <dark|light>    Override auto OSC 11 theme (^s Settings toggles live)\n  \
                       --read-only             Do not write back to SQLite layout DB\n  \
                       --focus <key|id>        Focus a session on launch\n  \
                       --tmux <name>           Attach/focus an existing hosted tmux pane\n  \
                       --direct-launch <rt> <cwd>  Launch runtime directly inside TUI right pane\n  \
                       --bench                 Print startup & 200-frame render latency\n  \
                       --render-test <WxH>     Dump one headless frame to stdout and exit"
                ));
                std::process::exit(0);
            }
            _ => {}
        }
    }
    args
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = parse_args();
    data::set_read_only(args.read_only);
    let t0 = Instant::now();

    let is_headless = args.bench || args.render_test.is_some();
    if !is_headless {
        corral_core::schedprio::boost_interactive();
    }
    let detected_colors = if args.theme.is_none() && !is_headless {
        proto::probe_terminal_colors()
    } else {
        None
    };
    let detected_theme = args
        .theme
        .or_else(|| detected_colors.as_ref().map(|c| c.mode))
        .unwrap_or(ThemeMode::Dark);

    if !args.demo && !args.read_only {
        let _ = corral_core::plugins::ensure_default_plugins_installed();
    }

    let empty_tombstones = HashSet::new();
    let (workspace, convs, demo_ansi) = if args.demo {
        let (w, c, a) = data::build_demo_workspace();
        (w, c, Some(a))
    } else {
        (
            data::load_real_workspace(&empty_tombstones),
            HashMap::new(),
            None,
        )
    };
    let installed = if args.demo {
        data::ACTIVE_RUNTIMES
            .iter()
            .map(|&rt| (rt.to_string(), true))
            .collect()
    } else {
        tmux::detect_installed_runtimes()
    };
    let startup_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let palette = Palette::for_mode(detected_theme);
    let mut app = AppState::new(
        workspace,
        palette,
        convs,
        demo_ansi,
        startup_ms,
        installed,
        args.read_only,
        args.demo,
    );
    app.enable_smart_disk_cache();

    let mut initial_direct_spawn: Option<(String, String, String)> = None;
    if let Some(ref tmux_target) = args.tmux {
        app.sidebar_visible = true;
        app.direct_launch_pending = true;
        let matched_key = app
            .data
            .sessions
            .values()
            .find(|s| s.hosted_tmux_name.as_deref() == Some(tmux_target.as_str()))
            .map(|s| s.key.clone());
        if let Some(k) = matched_key {
            app.open_single_pane(&k, true);
        } else {
            let synth_key = format!("hosted:{tmux_target}");
            let (rt, cwd) = args
                .direct_launch
                .as_ref()
                .map(|(r, c)| (r.clone(), c.clone()))
                .unwrap_or_else(|| {
                    (
                        tmux_target
                            .strip_prefix("corral-")
                            .and_then(|s| s.split('-').next())
                            .unwrap_or("claude")
                            .to_string(),
                        std::env::current_dir()
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_else(|_| {
                                std::env::temp_dir().to_string_lossy().into_owned()
                            }),
                    )
                });
            let action = Action::HostedCreated {
                key: synth_key,
                pending_key: None,
                tmux_name: tmux_target.clone(),
                runtime: rt,
                cwd,
                as_split: false,
            };
            let _ = app.update(action);
        }
        app.base_focus = app::state::BaseFocus::Pane(app.active_pane_idx);
    } else if let Some(ref focus_id) = args.focus {
        app.sidebar_visible = true;
        if let Some(k) = app
            .data
            .order
            .iter()
            .find(|k| {
                k.as_str() == focus_id
                    || k.ends_with(&format!(":{focus_id}"))
                    || app
                        .data
                        .sessions
                        .get(k.as_str())
                        .is_some_and(|s| s.id == *focus_id)
            })
            .cloned()
        {
            app.direct_launch_pending = true;
            app.open_single_pane(&k, true);
            app.base_focus = app::state::BaseFocus::Pane(app.active_pane_idx);
        }
    } else if let Some((rt, cwd)) = args.direct_launch.clone() {
        app.sidebar_visible = true;
        app.direct_launch_pending = true;
        let pk = format!("__pending__:{rt}:0");
        app.open_pending_pane(&pk, &rt, false);
        app.base_focus = app::state::BaseFocus::Pane(app.active_pane_idx);
        initial_direct_spawn = Some((pk, rt, cwd));
    }

    if let Some((w, h)) = args.render_test {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend)?;
        let rf = Instant::now();
        terminal.draw(|f| {
            ui::render(f, &mut app);
        })?;
        app.last_frame_us = rf.elapsed().as_micros();
        terminal.draw(|f| {
            ui::render(f, &mut app);
        })?;
        let buf = terminal.backend().buffer();
        for y in 0..h {
            let mut line = String::new();
            let mut x = 0u16;
            while x < w {
                let sym = buf[(x, y)].symbol();
                line.push_str(sym);
                let step = unicode_width::UnicodeWidthStr::width(sym).max(1) as u16;
                x = x.saturating_add(step);
            }
            println!("{}", line.trim_end());
        }
        return Ok(());
    }

    if args.bench {
        let backend = TestBackend::new(140, 40);
        let mut terminal = Terminal::new(backend)?;
        let mut times = Vec::with_capacity(200);
        for _ in 0..200 {
            let s = Instant::now();
            terminal.draw(|f| {
                ui::render(f, &mut app);
            })?;
            let us = s.elapsed().as_micros();
            app.last_frame_us = us;
            times.push(us);
        }
        times.sort_unstable();
        let median = times[times.len() / 2];
        let p95 = times[(times.len() * 95) / 100];
        let max = *times.last().unwrap_or(&0);
        println!(
            "corral-tui-rs v{} headless benchmark (140x40):",
            env!("CARGO_PKG_VERSION")
        );
        println!(
            "  sessions loaded : {} (from {})",
            app.data.sessions.len(),
            app.data.loaded_from
        );
        println!("  cold startup    : {:.2} ms", app.startup_ms);
        println!(
            "  render (200f)   : median {:.3} ms | p95 {:.3} ms | max {:.3} ms",
            median as f64 / 1000.0,
            p95 as f64 / 1000.0,
            max as f64 / 1000.0
        );
        return Ok(());
    }

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        data::release_all_host_views_for_pid();
        tmux::close_all_channels();
        terminal::restore_terminal_raw();
        prev_hook(info);
    }));

    let mut session = TerminalSession::enter()?;
    let mut upgrade_plan: Option<infra::updater::UpgradeRestartPlan> = None;
    let res = run_event_loop(
        &mut session,
        &mut app,
        detected_colors,
        args.theme.is_some(),
        initial_direct_spawn,
        &mut upgrade_plan,
    )
    .await;
    data::release_all_host_views_for_pid();
    tmux::close_all_channels();
    session.leave();
    if let Some(plan) = upgrade_plan {
        infra::updater::execute_upgrade_and_restart(&plan);
    }
    // Exit immediately after all terminal, tmux, and host-view cleanup completes so
    // Tokio's Runtime::drop never blocks Ctrl+Q waiting for background `spawn_blocking`
    // tasks (e.g. async update checks or smartlist RPCs) to time out.
    match res {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            eprintln!("Error: {e:?}");
            std::process::exit(1);
        }
    }
}

#[cfg(unix)]
static TERM_PIPE_WR: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    let fd = TERM_PIPE_WR.load(std::sync::atomic::Ordering::Relaxed);
    if fd >= 0 {
        let byte: u8 = b'q';
        // SAFETY: `write` is async-signal-safe per POSIX.
        unsafe {
            let _ = libc::write(fd, (&byte as *const u8).cast(), 1);
        }
    }
}

#[cfg(unix)]
fn install_termination_signal_channel() -> mpsc::UnboundedReceiver<()> {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut fds = [-1i32; 2];
    // SAFETY: valid 2-element fd array for POSIX pipe.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } == 0 {
        let rd = fds[0];
        let wr = fds[1];
        TERM_PIPE_WR.store(wr, std::sync::atomic::Ordering::SeqCst);
        unsafe {
            let flags = libc::fcntl(wr, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(wr, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
            libc::signal(
                libc::SIGTERM,
                handle_termination_signal as *const () as libc::sighandler_t,
            );
            libc::signal(
                libc::SIGHUP,
                handle_termination_signal as *const () as libc::sighandler_t,
            );
        }
        std::thread::spawn(move || {
            let mut b = [0u8; 1];
            // SAFETY: blocking read on dedicated signal pipe fd.
            let _ = unsafe { libc::read(rd, b.as_mut_ptr().cast(), 1) };
            let _ = tx.send(());
            unsafe {
                libc::close(rd);
            }
        });
    }
    rx
}

#[cfg(not(unix))]
fn install_termination_signal_channel() -> mpsc::UnboundedReceiver<()> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = tx.send(());
        }
    });
    rx
}

const DEC_2026_BEGIN: &[u8] = b"\x1b[?2026h";
const DEC_2026_END: &[u8] = b"\x1b[?2026l";
const DEC_2026_MAX_HOLD: Duration = Duration::from_millis(50);

struct PaneCaptureSlot {
    in_flight: bool,
    dirty: bool,
    last_dispatched: Instant,
    gen: u64,
    sync_open: bool,
    sync_started_at: Option<Instant>,
    sync_tail: [u8; 8],
    sync_tail_len: usize,
}

impl PaneCaptureSlot {
    fn new(now: Instant) -> Self {
        Self {
            in_flight: false,
            dirty: false,
            last_dispatched: now - Duration::from_secs(5),
            gen: 0,
            sync_open: false,
            sync_started_at: None,
            sync_tail: [0; 8],
            sync_tail_len: 0,
        }
    }

    /// Observes raw `%output` bytes ONLY as a wakeup + DEC Mode 2026 frame-boundary signal.
    /// Never feeds raw bytes into a duplicate client-side VT emulator.
    fn observe_output(&mut self, bytes: &[u8], now: Instant) {
        self.dirty = true;
        if bytes.is_empty() {
            return;
        }
        let mut combined = Vec::with_capacity(self.sync_tail_len + bytes.len());
        combined.extend_from_slice(&self.sync_tail[..self.sync_tail_len]);
        combined.extend_from_slice(bytes);

        let last_begin = rfind_subslice(&combined, DEC_2026_BEGIN);
        let last_end = rfind_subslice(&combined, DEC_2026_END);
        match (last_begin, last_end) {
            (Some(b), Some(e)) => {
                if b > e {
                    self.sync_open = true;
                    self.sync_started_at.get_or_insert(now);
                } else {
                    self.sync_open = false;
                    self.sync_started_at = None;
                }
            }
            (Some(_), None) => {
                self.sync_open = true;
                self.sync_started_at.get_or_insert(now);
            }
            (None, Some(_)) => {
                self.sync_open = false;
                self.sync_started_at = None;
            }
            (None, None) => {}
        }

        let keep = combined.len().min(self.sync_tail.len());
        self.sync_tail[..keep].copy_from_slice(&combined[combined.len() - keep..]);
        self.sync_tail_len = keep;
    }
}

fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .rposition(|window| window == needle)
}

#[derive(Default)]
struct PaneCaptureScheduler {
    slots: HashMap<String, PaneCaptureSlot>,
}

impl PaneCaptureScheduler {
    fn observe_output(&mut self, app: &AppState, tmux_name: &str, bytes: &[u8], now: Instant) {
        let is_open_live = app.panes.iter().any(|p| {
            p.tmux_name.as_deref() == Some(tmux_name)
                && tmux_name != "__demo_live__"
                && p.history_offset == 0
        });
        if !is_open_live {
            return;
        }
        let slot = self
            .slots
            .entry(tmux_name.to_string())
            .or_insert_with(|| PaneCaptureSlot::new(now));
        slot.observe_output(bytes, now);
    }

    fn next_gen(&mut self, tmux_name: &str) -> u64 {
        let now = Instant::now();
        let slot = self
            .slots
            .entry(tmux_name.to_string())
            .or_insert_with(|| PaneCaptureSlot::new(now));
        slot.gen = slot.gen.wrapping_add(1).max(1);
        slot.gen
    }

    fn mark_finished(&mut self, tmux_name: &str) {
        if let Some(slot) = self.slots.get_mut(tmux_name) {
            slot.in_flight = false;
        }
    }

    fn mark_all_open_dirty(&mut self, app: &AppState, now: Instant) {
        for p in &app.panes {
            if let Some(ref tname) = p.tmux_name {
                if tname != "__demo_live__" && p.history_offset == 0 {
                    let slot = self
                        .slots
                        .entry(tname.clone())
                        .or_insert_with(|| PaneCaptureSlot::new(now));
                    slot.dirty = true;
                }
            }
        }
    }

    fn flush_due(
        &mut self,
        app: &AppState,
        last_input_at: Instant,
        tx: &UnboundedSender<Action>,
        deadline: &mut Option<tokio::time::Instant>,
    ) {
        if app.is_demo {
            return;
        }
        if self.slots.len() > 8 {
            let live_names: HashSet<&str> = app
                .panes
                .iter()
                .filter_map(|p| p.tmux_name.as_deref())
                .collect();
            self.slots.retain(|k, _| live_names.contains(k.as_str()));
        }

        let now = Instant::now();
        let now_tokio = tokio::time::Instant::now();
        let mut next_wake: Option<Duration> = None;

        for (i, p) in app.panes.iter().enumerate() {
            let Some(ref tname) = p.tmux_name else {
                continue;
            };
            if tname == "__demo_live__" || p.history_offset > 0 {
                continue;
            }
            let Some(slot) = self.slots.get_mut(tname) else {
                continue;
            };
            if !slot.dirty || slot.in_flight {
                continue;
            }
            if slot.sync_open {
                let held = slot
                    .sync_started_at
                    .map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
                if held < DEC_2026_MAX_HOLD {
                    let rem = DEC_2026_MAX_HOLD
                        .saturating_sub(held)
                        .min(Duration::from_millis(12));
                    next_wake = Some(next_wake.map_or(rem, |cur| cur.min(rem)));
                    continue;
                }
                slot.sync_open = false;
                slot.sync_started_at = None;
            }

            let budget = if !app.window_focused {
                Duration::from_millis(1000)
            } else if last_input_at.elapsed() < Duration::from_millis(500) {
                Duration::from_millis(8)
            } else if i == app.active_pane_idx {
                Duration::from_millis(16)
            } else {
                Duration::from_millis(64)
            };

            let since_last = now.saturating_duration_since(slot.last_dispatched);
            if since_last < budget {
                let rem = budget.saturating_sub(since_last);
                next_wake = Some(next_wake.map_or(rem, |cur| cur.min(rem)));
                continue;
            }

            slot.in_flight = true;
            slot.dirty = false;
            slot.last_dispatched = now;
            slot.gen = slot.gen.wrapping_add(1).max(1);
            let gen = slot.gen;
            let name = tname.clone();
            let height = app.hits.pane_rects.get(i).map(|r| r.height).unwrap_or(28);
            let tx_c = tx.clone();
            tokio::task::spawn_blocking(move || {
                if let Some((raw_ansi, state)) = tmux::capture_pane(&name, 0, height) {
                    let _ = tx_c.send(Action::LiveSnapshot {
                        tmux_name: name,
                        raw_ansi,
                        state,
                        history_offset: 0,
                        gen,
                    });
                } else {
                    let _ = tx_c.send(Action::LiveCaptureFailed { tmux_name: name });
                }
            });
        }

        if let Some(wait) = next_wake {
            let target = now_tokio + wait;
            *deadline = Some(match *deadline {
                Some(existing) if existing < target => existing,
                _ => target,
            });
        }
    }
}

struct EffectExecCtx<'a> {
    pending_search_query: &'a mut Option<String>,
    search_debounce_deadline: &'a mut Option<tokio::time::Instant>,
    active_search_cancel: &'a mut Arc<AtomicBool>,
    upgrade_plan: &'a mut Option<infra::updater::UpgradeRestartPlan>,
    launch_cooldown_until: &'a mut Option<Instant>,
    outer_colors: &'a Option<proto::TerminalColors>,
    capture_sched: &'a mut PaneCaptureScheduler,
    smartlist_client: &'a Arc<infra::smartlist::SmartListClient>,
}

async fn run_event_loop(
    session: &mut TerminalSession,
    app: &mut AppState,
    mut outer_colors: Option<proto::TerminalColors>,
    theme_overridden: bool,
    initial_direct_spawn: Option<(String, String, String)>,
    upgrade_plan: &mut Option<infra::updater::UpgradeRestartPlan>,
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
                    infra::updater::check_and_stage_update(|offer| {
                        let _ = tx.send(Action::UpdateChecked(offer));
                    });
                })
                .await;
            };
            run_once(tx_u.clone()).await;
            let mut interval = tokio::time::interval(Duration::from_secs(6 * 3600));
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

    let mut startup_effects = app.initial_effects();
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
    tokio::spawn(async move {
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
                let model_effects = app.collect_missing_model_effects();
                if !model_effects.is_empty() {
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
                    let _ = execute_effects(model_effects, app, &action_tx, &mut ctx);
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
        let hud_anim_sleep = async {
            if has_hud_anim {
                tokio::time::sleep(Duration::from_millis(80)).await;
            } else if has_chat_stream_anim {
                tokio::time::sleep(Duration::from_millis(140)).await;
            } else {
                std::future::pending::<()>().await;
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
                break;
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
            _ = hud_anim_sleep => {
                if has_chat_stream_anim {
                    app.dirty = true;
                    spawn_open_pane_freshness_check(app, &action_tx);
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
                    // An empty Chat has no animation ticks. Keep watching session data
                    // while the runtime starts, independently of text or input events.
                    if liveness_counter.is_multiple_of(2) && app.panes.iter().any(|p| p.is_chat_view() && p.tmux_name.is_some()) {
                        let _ = action_tx.send(Action::RefreshSessionModels);
                    }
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
                if !app.is_demo && !app.read_only {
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

    ptr_tracker.reset();
    Ok(())
}

fn enqueue_ordered_key(tmux_name: String, key: crossterm::event::KeyEvent) {
    static KEY_TX: std::sync::OnceLock<
        std::sync::mpsc::Sender<(String, crossterm::event::KeyEvent)>,
    > = std::sync::OnceLock::new();
    let tx = KEY_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(String, crossterm::event::KeyEvent)>();
        let _ = std::thread::Builder::new()
            .name("corral-tui-key-worker".into())
            .spawn(move || {
                while let Ok((name, ev)) = rx.recv() {
                    tmux::forward_key_event(&name, ev);
                }
            });
        tx
    });
    let _ = tx.send((tmux_name, key));
}

fn save_pasted_image(cwd: &std::path::Path, bytes: &[u8]) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write;
    let ext = app::state::supported_image_ext(bytes)
        .ok_or_else(|| std::io::Error::other("Unsupported image"))?;
    let dir = cwd.join(".corral-pastes");
    std::fs::create_dir_all(&dir)?;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = dir.join(format!("paste-{ts}.{ext}"));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut file = opts.open(&path)?;
    if let Err(error) = file.write_all(bytes) {
        let _ = std::fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

/// Executes side-effect intents emitted by `AppState::update()`. Returns `true` if quitting.
fn execute_effects(
    effects: Vec<Effect>,
    app: &mut AppState,
    tx: &UnboundedSender<Action>,
    ctx: &mut EffectExecCtx<'_>,
) -> bool {
    let mut should_quit = false;
    for effect in effects {
        match effect {
            Effect::Quit => {
                should_quit = true;
            }
            Effect::UpgradeAndRestart { version, channel } => {
                *ctx.upgrade_plan = Some(infra::updater::UpgradeRestartPlan { version, channel });
                should_quit = true;
            }
            Effect::DismissUpdate(version) => {
                tokio::task::spawn_blocking(move || {
                    infra::updater::mark_dismissed_today(&version);
                });
            }
            Effect::LoadConversation(session) => {
                let tx_c = tx.clone();
                let ro = app.read_only;
                tokio::task::spawn_blocking(move || {
                    let stamp = SessionConvStamp::from_session(&session);
                    // Sample backing-file fingerprint before reading so any write landing
                    // mid-read is still detected on the next freshness check.
                    let file_fp = data::conversation_file_fingerprint(&session);
                    let messages = data::load_conversation(&session);
                    if !ro {
                        data::mark_session_read(&session.runtime, &session.id);
                    }
                    let _ = tx_c.send(Action::ConversationLoaded {
                        key: session.key,
                        messages,
                        stamp,
                        file_fp,
                    });
                });
            }
            Effect::MarkSessionRead {
                runtime,
                session_id,
            } => {
                if !app.read_only {
                    tokio::task::spawn_blocking(move || {
                        data::mark_session_read(&runtime, &session_id);
                    });
                }
            }
            Effect::SetFocusMeta {
                project_cwd,
                focus_key,
            } => {
                if !app.read_only {
                    tokio::task::spawn_blocking(move || {
                        SidebarLayoutDb::default_db().set_focus(&project_cwd, &focus_key);
                    });
                }
            }
            Effect::CaptureSnapshot {
                tmux_name,
                history_offset,
                height,
            } => {
                let tx_c = tx.clone();
                let gen = ctx.capture_sched.next_gen(&tmux_name);
                tokio::task::spawn_blocking(move || {
                    if let Some((raw_ansi, state)) =
                        tmux::capture_pane(&tmux_name, history_offset, height)
                    {
                        let _ = tx_c.send(Action::LiveSnapshot {
                            tmux_name,
                            raw_ansi,
                            state,
                            history_offset,
                            gen,
                        });
                    }
                });
            }
            Effect::JumpToPrompt {
                tmux_name,
                runtime,
                prompt_idx,
                prompt_text,
                occurrence,
                total,
                prompt_texts,
                height,
                cancel,
            } => {
                let tx_c = tx.clone();
                let lang = app.lang;
                tokio::task::spawn_blocking(move || {
                    let req = tmux::PromptJumpRequest {
                        tmux_name: &tmux_name,
                        runtime: &runtime,
                        prompt_text: &prompt_text,
                        pane_height: height,
                        occurrence,
                        total,
                        prompt_ordinal: Some(prompt_idx),
                        prompt_count: Some(prompt_texts.len()),
                        prompt_texts: Some(&prompt_texts),
                        allow_escape: true,
                    };
                    match tmux::jump_to_prompt(&req, &cancel) {
                        tmux::PromptJumpResult::Found {
                            history_offset,
                            raw_ansi,
                            state,
                        } => {
                            let _ = tx_c.send(Action::LivePromptJumped {
                                tmux_name,
                                prompt_idx,
                                history_offset,
                                raw_ansi,
                                state,
                            });
                        }
                        tmux::PromptJumpResult::NotInTerminal => {
                            let reason = if cancel.load(Ordering::Relaxed) {
                                String::new()
                            } else {
                                lang.prompt_not_in_terminal().to_string()
                            };
                            let _ = tx_c.send(Action::PromptLocateFailed {
                                tmux_name,
                                prompt_idx,
                                reason,
                            });
                        }
                        tmux::PromptJumpResult::Failed(err) => {
                            let reason = if cancel.load(Ordering::Relaxed) {
                                String::new()
                            } else if err.is_empty() {
                                lang.prompt_locate_failed().to_string()
                            } else {
                                err
                            };
                            let _ = tx_c.send(Action::PromptLocateFailed {
                                tmux_name,
                                prompt_idx,
                                reason,
                            });
                        }
                    }
                });
            }
            Effect::ReturnToLatest {
                tmux_name,
                runtime,
                height,
            } => {
                let tx_c = tx.clone();
                let gen = ctx.capture_sched.next_gen(&tmux_name);
                tokio::task::spawn_blocking(move || {
                    let cancel = AtomicBool::new(false);
                    if let Some((raw_ansi, state)) =
                        tmux::return_to_latest_cancellable(&tmux_name, &runtime, height, &cancel)
                    {
                        let _ = tx_c.send(Action::LiveSnapshot {
                            tmux_name,
                            raw_ansi,
                            state,
                            history_offset: 0,
                            gen,
                        });
                    }
                });
            }
            Effect::ReleaseHostView(tmux_name) => {
                if !app.read_only {
                    tokio::task::spawn_blocking(move || {
                        data::release_host_view(&tmux_name);
                    });
                }
            }
            Effect::SyncLivePaneSize {
                tmux_name,
                width,
                height,
                history_offset,
            } => {
                let tx_c = tx.clone();
                let gen = ctx.capture_sched.next_gen(&tmux_name);
                tokio::task::spawn_blocking(move || {
                    if let Some((raw_ansi, state)) =
                        tmux::sync_pane_size_and_capture(&tmux_name, width, height, history_offset)
                    {
                        let _ = tx_c.send(Action::LiveSnapshot {
                            tmux_name,
                            raw_ansi,
                            state,
                            history_offset,
                            gen,
                        });
                    }
                });
            }
            Effect::HealLivePaneSize {
                tmux_name,
                width,
                height,
                history_offset,
                actual_width,
                actual_height,
            } => {
                let tx_c = tx.clone();
                let gen = ctx.capture_sched.next_gen(&tmux_name);
                tokio::task::spawn_blocking(move || {
                    if let Some((raw_ansi, state)) = tmux::heal_pane_size_and_capture(
                        &tmux_name,
                        width,
                        height,
                        history_offset,
                        (actual_width, actual_height),
                    ) {
                        let _ = tx_c.send(Action::LiveSnapshot {
                            tmux_name,
                            raw_ansi,
                            state,
                            history_offset,
                            gen,
                        });
                    }
                });
            }
            Effect::EnsureHostViewActive {
                tmux_name,
                width,
                height,
                history_offset,
            } => {
                let tx_c = tx.clone();
                let gen = ctx.capture_sched.next_gen(&tmux_name);
                tokio::task::spawn_blocking(move || {
                    if let Some((raw_ansi, state)) =
                        tmux::ensure_host_view_active(&tmux_name, width, height, history_offset)
                    {
                        let _ = tx_c.send(Action::LiveSnapshot {
                            tmux_name,
                            raw_ansi,
                            state,
                            history_offset,
                            gen,
                        });
                    }
                });
            }
            Effect::ForwardKey { tmux_name, key } => {
                enqueue_ordered_key(tmux_name, key);
            }
            Effect::ForwardPaste { tmux_name, text } => {
                tokio::task::spawn_blocking(move || {
                    tmux::send_paste(&tmux_name, &text);
                });
            }
            Effect::SaveChatImage {
                key,
                id,
                cwd,
                image_bytes,
            } => {
                let tx = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let dir = std::path::Path::new(&cwd);
                    let result = if dir.is_absolute() && dir.is_dir() {
                        save_pasted_image(dir, &image_bytes)
                    } else {
                        save_pasted_image(&std::env::temp_dir(), &image_bytes)
                    };
                    let _ = tx.send(Action::ChatImageSaved {
                        key,
                        id,
                        result: result
                            .map(|p| p.display().to_string())
                            .map_err(|e| e.to_string()),
                    });
                });
            }
            Effect::ForwardPastedImage {
                tmux_name,
                image_bytes,
            } => {
                let tx_i = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let cwd = tmux::query_pane_current_path(&tmux_name)
                        .or_else(|| std::env::current_dir().ok())
                        .unwrap_or_else(std::env::temp_dir);
                    if let Ok(file_path) = save_pasted_image(&cwd, &image_bytes) {
                        tmux::send_paste(&tmux_name, &format!("{} ", file_path.display()));
                        let _ = tx_i.send(Action::Toast(format!(
                            "Pasted image: {}",
                            file_path.display()
                        )));
                    }
                });
            }
            Effect::ForwardMouseButton {
                tmux_name,
                button,
                kind,
                mods,
                col,
                row,
            } => {
                tmux::send_mouse_button(&tmux_name, button, kind, mods, col, row);
            }
            Effect::ForwardMouseWheel {
                tmux_name,
                up,
                col,
                row,
            } => {
                tmux::send_mouse_wheel(&tmux_name, up, col, row);
            }
            Effect::SpawnHosted {
                pending_key,
                runtime,
                cwd,
                width,
                height,
                as_split,
            } => {
                *ctx.launch_cooldown_until = Some(Instant::now() + Duration::from_secs(6));
                let tx_h = tx.clone();
                let ro = app.read_only;
                tokio::task::spawn_blocking(move || {
                    if let Some((key, tmux_name)) =
                        tmux::host_new_session(&runtime, &cwd, width, height)
                    {
                        if !ro && runtime != "shell" {
                            let label = cwd
                                .trim_end_matches('/')
                                .rsplit('/')
                                .next()
                                .unwrap_or("project");
                            data::record_recent_combo(&runtime, &cwd, label);
                        }
                        let _ = tx_h.send(Action::HostedCreated {
                            key: key.clone(),
                            pending_key,
                            tmux_name: tmux_name.clone(),
                            runtime: runtime.clone(),
                            cwd,
                            as_split,
                        });
                        spawn_early_exit_monitor(tx_h, key, runtime, tmux_name);
                    } else if let Some(pk) = pending_key {
                        let _ = tx_h.send(Action::HostedFailed {
                            pending_key: pk,
                            runtime: runtime.clone(),
                            error: format!("Failed to launch {runtime}"),
                        });
                    } else {
                        let _ = tx_h.send(Action::Toast(format!("Failed to launch {runtime}")));
                    }
                });
            }
            Effect::ResumeSession {
                session,
                width,
                height,
            } => {
                *ctx.launch_cooldown_until = Some(Instant::now() + Duration::from_secs(6));
                let tx_h = tx.clone();
                tokio::task::spawn_blocking(move || {
                    if let Some((key, tmux_name)) = tmux::host_resume_session(
                        &session.runtime,
                        &session.id,
                        &session.path,
                        &session.cwd,
                        width,
                        height,
                    ) {
                        let _ = tx_h.send(Action::HostedCreated {
                            key: key.clone(),
                            pending_key: None,
                            tmux_name: tmux_name.clone(),
                            runtime: session.runtime.clone(),
                            cwd: session.cwd,
                            as_split: false,
                        });
                        spawn_early_exit_monitor(tx_h, key, session.runtime, tmux_name);
                    } else {
                        let _ = tx_h.send(Action::Toast(format!(
                            "Failed to resume {}",
                            session.runtime
                        )));
                    }
                });
            }
            Effect::RestartSession {
                session,
                width,
                height,
            } => {
                *ctx.launch_cooldown_until = Some(Instant::now() + Duration::from_secs(6));
                let tx_h = tx.clone();
                tokio::task::spawn_blocking(move || {
                    if let Some(ref tname) = session.hosted_tmux_name {
                        if tname != "__demo_live__" {
                            tmux::kill_session_and_wait(tname, Duration::from_millis(1500));
                        }
                    }
                    if let Some((key, tmux_name)) = tmux::host_resume_session(
                        &session.runtime,
                        &session.id,
                        &session.path,
                        &session.cwd,
                        width,
                        height,
                    ) {
                        let _ = tx_h.send(Action::HostedCreated {
                            key: key.clone(),
                            pending_key: None,
                            tmux_name: tmux_name.clone(),
                            runtime: session.runtime.clone(),
                            cwd: session.cwd,
                            as_split: false,
                        });
                        spawn_early_exit_monitor(tx_h, key, session.runtime, tmux_name);
                    } else {
                        let _ = tx_h.send(Action::RestartFailed {
                            key: session.key,
                            error: format!("Failed to restart {}", session.runtime),
                        });
                    }
                });
            }
            Effect::CopySession {
                source,
                width,
                height,
            } => {
                *ctx.launch_cooldown_until = Some(Instant::now() + Duration::from_secs(6));
                let tx_h = tx.clone();
                tokio::task::spawn_blocking(move || {
                    match tmux::host_copy_session(
                        &source.runtime,
                        &source.id,
                        &source.path,
                        &source.title,
                        &source.cwd,
                        width,
                        height,
                    ) {
                        Ok((key, tmux_name)) => {
                            let _ = tx_h.send(Action::HostedCreated {
                                key,
                                pending_key: None,
                                tmux_name,
                                runtime: source.runtime,
                                cwd: source.cwd,
                                as_split: true,
                            });
                        }
                        Err(err) => {
                            let _ = tx_h.send(Action::Toast(format!("Copy failed: {err}")));
                        }
                    }
                });
            }
            Effect::HandoffSession {
                target_runtime,
                source,
                messages,
                width,
                height,
            } => {
                let tx_h = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let plan_res = corral_core::handoff::prepare_handoff(
                        &source.key,
                        &target_runtime,
                        Some(&source.cwd),
                    );
                    let (package_path, inline_prompt, cwd) = match plan_res {
                        Ok(plan) => (plan.package_path, plan.inline_prompt, plan.cwd),
                        Err(_) => {
                            let msgs = if messages.is_empty() {
                                data::load_conversation(&source)
                            } else {
                                messages
                            };
                            let core_msgs: Vec<seshkit_core::models::ConversationMessage> = msgs
                                .iter()
                                .map(|m| seshkit_core::models::ConversationMessage {
                                    role: if m.role == "user" {
                                        "user"
                                    } else {
                                        "assistant"
                                    },
                                    text: m.text.clone(),
                                    timestamp: None,
                                })
                                .collect();
                            match corral_core::handoff::write_handoff_package_in(
                                &corral_core::handoff::handoff_package_dir(),
                                &source.runtime,
                                &source.id,
                                &source.path,
                                &source.cwd,
                                &core_msgs,
                            ) {
                                Ok(pkg) => {
                                    let prompt = format!(
                                        "Continue the work handed off from {} session `{}`.\nRead the handoff package at `{}` first (authoritative history: `{}`), verify the workspace state in `{}`, and continue seamlessly.",
                                        source.runtime,
                                        source.id,
                                        pkg.display(),
                                        source.path,
                                        source.cwd
                                    );
                                    (pkg, prompt, source.cwd.clone())
                                }
                                Err(e) => {
                                    let _ = tx_h.send(Action::Toast(format!(
                                        "Handoff package failed: {e}"
                                    )));
                                    return;
                                }
                            }
                        }
                    };
                    let source_pane = source.hosted_tmux_name.clone();
                    if let Some((key, tmux_name)) = tmux::host_handoff_session(
                        &target_runtime,
                        &package_path,
                        &inline_prompt,
                        &cwd,
                        width,
                        height,
                    ) {
                        if let Some(ref src_tmux) = source_pane {
                            if src_tmux != "__demo_live__" {
                                let _ = corral_core::handoff::notify_handoff_source(
                                    src_tmux,
                                    &target_runtime,
                                );
                            }
                        }
                        let _ = tx_h.send(Action::HostedCreated {
                            key,
                            pending_key: None,
                            tmux_name,
                            runtime: target_runtime,
                            cwd,
                            as_split: true,
                        });
                    } else {
                        let _ = tx_h.send(Action::Toast(format!(
                            "Failed to hand off to {target_runtime}"
                        )));
                    }
                });
            }
            Effect::DeleteSessions { sessions } => {
                let tx_d = tx.clone();
                let ro = app.read_only;
                tokio::task::spawn_blocking(move || {
                    let db = SidebarLayoutDb::default_db();
                    let mut failed = Vec::new();
                    let mut first_err = String::new();
                    for s in sessions {
                        if let Some(ref tname) = s.hosted_tmux_name {
                            if tname != "__demo_live__" {
                                tmux::kill_session(tname);
                            }
                        }
                        if s.runtime != "shell" {
                            if let Err(e) = corral_core::delete::delete_session_history(
                                &s.runtime, &s.id, &s.path,
                            ) {
                                if first_err.is_empty() {
                                    first_err = format!("{e}");
                                }
                                failed.push(s);
                                continue;
                            }
                        }
                        if !ro {
                            let _ = db.remove_session_from_group(&s.key);
                        }
                    }
                    if !failed.is_empty() {
                        let _ = tx_d.send(Action::DeleteFailed {
                            sessions: failed,
                            error: first_err,
                        });
                    }
                });
            }
            Effect::SyncSplitGroup {
                member_keys,
                project_cwd,
                focus_key,
            } => {
                let tx_l = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let db = SidebarLayoutDb::default_db();
                    if db
                        .sync_split_group(&member_keys, &project_cwd, focus_key.as_deref())
                        .is_some()
                    {
                        let mut ws = data::WorkspaceData::default();
                        db.load_into(&mut ws);
                        let _ = tx_l.send(Action::LayoutReloaded(ws));
                    }
                });
            }
            Effect::RemoveFromSplitGroup(session_key) => {
                let tx_l = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let db = SidebarLayoutDb::default_db();
                    if db.remove_session_from_group(&session_key).is_some() {
                        let mut ws = data::WorkspaceData::default();
                        db.load_into(&mut ws);
                        let _ = tx_l.send(Action::LayoutReloaded(ws));
                    }
                });
            }
            Effect::RunFulltextSearch { query } => {
                // Cancel any previous in-flight disk search immediately and debounce rapid typing
                // (120ms) so typing N characters runs 1 fast parallel search instead of N scans.
                ctx.active_search_cancel.store(true, Ordering::Relaxed);
                *ctx.pending_search_query = Some(query);
                *ctx.search_debounce_deadline =
                    Some(tokio::time::Instant::now() + Duration::from_millis(120));
            }
            Effect::LoadMoreFulltextSearch { query, offset } => {
                let titles_map: HashMap<String, String> = app
                    .data
                    .sessions
                    .iter()
                    .map(|(k, s)| (k.clone(), s.title.clone()))
                    .collect();
                let existing_keys: HashSet<String> = app.data.sessions.keys().cloned().collect();
                let tx_s = tx.clone();
                let cancel = ctx.active_search_cancel.clone();
                let runtimes: Vec<_> = app.installed_runtime_ids().map(str::to_string).collect();
                tokio::task::spawn_blocking(move || {
                    let svc = corral_core::search_index::global_search_service();
                    if !svc.is_ready() || cancel.load(Ordering::Relaxed) {
                        let _ = tx_s.send(Action::FulltextResults {
                            query,
                            hits: Vec::new(),
                            extra_sessions: Vec::new(),
                            total_matched: offset,
                            index_progress: None,
                            append: true,
                        });
                        return;
                    }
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
                        offset,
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
                        let snippet = m.lines.first().map(|l| l.text.clone()).unwrap_or_default();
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
                        append: true,
                    });
                });
            }
            Effect::RunSidebarCatalogSearch { query } => {
                let tx_c = tx.clone();
                let existing: HashSet<String> = app.data.sessions.keys().cloned().collect();
                let tombs = app.tombstones.clone();
                let installed = app.installed_runtimes.clone();
                tokio::task::spawn_blocking(move || {
                    let svc = corral_core::search_index::global_search_service();
                    if !svc.is_started() {
                        svc.start_background(Arc::new(AtomicBool::new(false)));
                    }
                    if !svc.is_ready() {
                        let deadline = std::time::Instant::now() + Duration::from_millis(220);
                        while !svc.is_ready() && std::time::Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(15));
                        }
                    }
                    let Some(catalog) = svc.complete_catalog_with_overlay(&[]) else {
                        return;
                    };
                    let terms: Vec<String> = query
                        .split_whitespace()
                        .map(|t| t.to_lowercase())
                        .filter(|t| !t.is_empty())
                        .collect();
                    if terms.is_empty() {
                        return;
                    }
                    let mut extra_sessions = Vec::new();
                    for s in &catalog {
                        let key = s.key();
                        if installed.get(&s.source) != Some(&true)
                            || existing.contains(&key)
                            || tombs.contains(&key)
                        {
                            continue;
                        }
                        let hay = format!(
                            "{} {} {} {} {} {}",
                            s.native_title.as_deref().unwrap_or(""),
                            s.fallback_title,
                            s.cwd,
                            s.source,
                            s.first_user_msg,
                            s.last_user_msg
                        )
                        .to_lowercase();
                        if terms.iter().all(|t| hay.contains(t.as_str())) {
                            extra_sessions.push(session_item_from_snapshot(s));
                            if extra_sessions.len() >= 80 {
                                break;
                            }
                        }
                    }
                    let _ = tx_c.send(Action::SidebarCatalogResults {
                        query,
                        extra_sessions,
                    });
                });
            }
            Effect::RevealPath(path) => {
                tokio::task::spawn_blocking(move || {
                    #[cfg(target_os = "macos")]
                    {
                        let mut cmd = std::process::Command::new("open");
                        if path.is_file() {
                            cmd.arg("-R").arg(&path);
                        } else {
                            cmd.arg(&path);
                        }
                        let _ = cmd.status();
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        let target = if path.is_file() {
                            path.parent().unwrap_or(&path)
                        } else {
                            path.as_path()
                        };
                        let _ = tmux::open_path(target);
                    }
                });
            }
            Effect::ResolveAndOpenPanePath {
                tmux_name,
                line_text,
                click_col,
                cwd,
            } => {
                let tx_o = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let Some(token) = app::state::extract_token_at_col(&line_text, click_col)
                    else {
                        return;
                    };
                    let resolved = if let Some(ref tn) = tmux_name {
                        tmux::resolve_pane_path(tn, &token)
                    } else {
                        let base = (!cwd.is_empty()).then(|| std::path::Path::new(&cwd));
                        tmux::resolve_token_against_cwd(&token, base)
                    };
                    if let Some(p) = resolved {
                        if tmux::open_path(&p) {
                            let _ = tx_o.send(Action::Toast(format!("Opened {}", p.display())));
                        }
                    }
                });
            }
            Effect::OpenUrl(url) => {
                tokio::task::spawn_blocking(move || {
                    let _ = tmux::open_path(std::path::Path::new(&url));
                });
            }
            Effect::TogglePinSession(key) => {
                let tx_p = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let db = SidebarLayoutDb::default_db();
                    if let Some((pinned, _)) = db.toggle_pin_session(&key) {
                        let mut ws = data::WorkspaceData::default();
                        db.load_into(&mut ws);
                        let _ = tx_p.send(Action::LayoutReloaded(ws));
                        let _ = tx_p.send(Action::Toast(if pinned {
                            "Pinned".into()
                        } else {
                            "Unpinned".into()
                        }));
                    }
                });
            }
            Effect::TogglePinGroup(group_id) => {
                let tx_p = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let db = SidebarLayoutDb::default_db();
                    if let Some((pinned, _)) = db.toggle_pin_group(&group_id) {
                        let mut ws = data::WorkspaceData::default();
                        db.load_into(&mut ws);
                        let _ = tx_p.send(Action::LayoutReloaded(ws));
                        let _ = tx_p.send(Action::Toast(if pinned {
                            "Pinned group".into()
                        } else {
                            "Unpinned group".into()
                        }));
                    }
                });
            }
            Effect::SetGroupCollapsed {
                group_id,
                collapsed,
            } => {
                tokio::task::spawn_blocking(move || {
                    let _ = SidebarLayoutDb::default_db().set_group_collapsed(&group_id, collapsed);
                });
            }
            Effect::SetSidebarWidth(w) => {
                tokio::task::spawn_blocking(move || {
                    SidebarLayoutDb::default_db().set_sidebar_width(w);
                });
            }
            Effect::SetSidebarVisible(v) => {
                tokio::task::spawn_blocking(move || {
                    SidebarLayoutDb::default_db().set_sidebar_visible(v);
                });
            }
            Effect::SetSmartListEnabled(enabled) => {
                tokio::task::spawn_blocking(move || {
                    SidebarLayoutDb::default_db().set_smart_list_enabled(enabled);
                });
            }
            Effect::SetUiLang(pref) => {
                tokio::task::spawn_blocking(move || {
                    SidebarLayoutDb::default_db().set_ui_lang(pref);
                });
            }
            Effect::ActivateSmartList => {
                let client = ctx.smartlist_client.clone();
                let tx_s = tx.clone();
                tokio::task::spawn_blocking(move || {
                    const RETRY_DELAYS_SECS: [u64; 3] = [2, 5, 10];
                    for attempt in 0..=RETRY_DELAYS_SECS.len() {
                        match client.activate(tx_s.clone()) {
                            Ok(()) => return,
                            Err(err) => {
                                let _ = tx_s.send(Action::SmartListError(err));
                                if let Some(&delay) = RETRY_DELAYS_SECS.get(attempt) {
                                    std::thread::sleep(std::time::Duration::from_secs(delay));
                                }
                            }
                        }
                    }
                });
            }
            Effect::DeactivateSmartList => {
                let client = ctx.smartlist_client.clone();
                tokio::task::spawn_blocking(move || {
                    client.deactivate();
                });
            }
            Effect::RefreshSmartList { force } => {
                let client = ctx.smartlist_client.clone();
                let tx_s = tx.clone();
                let ro = app.read_only;
                tokio::task::spawn_blocking(move || {
                    if let Err(err) = client.refresh(tx_s.clone(), force, ro) {
                        let _ = tx_s.send(Action::SmartListError(err));
                    }
                });
            }
            Effect::RemoveQuickStart {
                runtime_id,
                cwd,
                label,
            } => {
                tokio::task::spawn_blocking(move || {
                    let _ = data::update_recent_combo_at(
                        &data::quick_start_path(),
                        &runtime_id,
                        &cwd,
                        &label,
                        true,
                    );
                });
            }
            Effect::ExportJsonl { session, messages } => {
                let tx_e = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let msgs = if messages.is_empty() {
                        data::load_conversation(&session)
                    } else {
                        messages
                    };
                    match data::export_session_jsonl(&session, &msgs) {
                        Ok(p) => {
                            let s = p.display().to_string();
                            proto::copy_to_clipboard(&s);
                            let _ = tx_e.send(Action::Toast(format!("Exported: {s}")));
                        }
                        Err(e) => {
                            let _ = tx_e.send(Action::Toast(format!("Export failed: {e}")));
                        }
                    }
                });
            }
            Effect::CopyClipboard(text) => {
                tokio::task::spawn_blocking(move || {
                    proto::copy_to_clipboard(&text);
                });
            }
            Effect::LoadPlugins => {
                let tx_p = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let rows = collect_plugin_rows();
                    let status = format!("{} installed", rows.len());
                    let _ = tx_p.send(Action::PluginsLoaded { rows, status });
                });
            }
            Effect::TogglePlugin { name, enabled } => {
                let tx_p = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let root = corral_core::paths::plugins_dir();
                    let status =
                        match corral_core::plugins::set_plugin_enabled_in(&root, &name, enabled) {
                            Ok(_) => {
                                if enabled {
                                    format!("Enabled {name}")
                                } else {
                                    format!("Disabled {name}")
                                }
                            }
                            Err(e) => format!("Failed: {e}"),
                        };
                    let rows = collect_plugin_rows();
                    let _ = tx_p.send(Action::PluginsLoaded { rows, status });
                });
            }
            Effect::InstallPlugin(spec) => {
                let tx_p = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let root = corral_core::paths::plugins_dir();
                    let status = match corral_core::plugins::install_plugin_spec(&spec, &root, None)
                    {
                        Ok((name, _)) => format!("Installed {name}"),
                        Err(e) => format!("Install failed: {e}"),
                    };
                    let rows = collect_plugin_rows();
                    let _ = tx_p.send(Action::PluginsLoaded { rows, status });
                });
            }
            Effect::UpgradePlugin(name) => {
                let tx_p = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let root = corral_core::paths::plugins_dir();
                    let status = match corral_core::plugins::upgrade_plugin_in(&root, &name) {
                        Ok((up_name, entry)) => {
                            format!("Upgraded {up_name} (v{})", entry.version)
                        }
                        Err(e) => format!("Upgrade failed: {e}"),
                    };
                    let rows = collect_plugin_rows();
                    let _ = tx_p.send(Action::PluginsLoaded { rows, status });
                });
            }
            Effect::RemovePlugin(name) => {
                let tx_p = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let root = corral_core::paths::plugins_dir();
                    let status = match corral_core::plugins::remove_plugin_in(&root, &name) {
                        Ok(true) => format!("Removed {name}"),
                        Ok(false) => format!("Plugin {name} not found"),
                        Err(e) => format!("Remove failed: {e}"),
                    };
                    let rows = collect_plugin_rows();
                    let _ = tx_p.send(Action::PluginsLoaded { rows, status });
                });
            }
            Effect::DoctorPlugins => {
                let tx_p = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let root = corral_core::paths::plugins_dir();
                    let _pre = corral_core::plugins::doctor_plugins_in(&root);
                    #[allow(unused_mut)]
                    let mut fixed = 0usize;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        for entry in &_pre {
                            if entry.entrypoint_exists && !entry.entrypoint_executable {
                                let p = std::path::Path::new(&entry.entrypoint);
                                if std::fs::set_permissions(
                                    p,
                                    std::fs::Permissions::from_mode(0o755),
                                )
                                .is_ok()
                                {
                                    fixed += 1;
                                }
                            }
                        }
                    }
                    let _ = corral_core::plugins::rebuild_plugin_index();
                    let report = corral_core::plugins::doctor_plugins_in(&root);
                    let bad = report.iter().filter(|e| !e.ok).count();
                    let status = if report.is_empty() {
                        "Doctor: no plugins installed".to_string()
                    } else if bad == 0 && fixed > 0 {
                        format!(
                            "Doctor: fixed {fixed} permission(s); all {} plugins OK",
                            report.len()
                        )
                    } else if bad == 0 {
                        format!("Doctor: all {} plugins OK", report.len())
                    } else {
                        format!(
                            "Doctor: fixed {fixed}, {bad}/{} plugin(s) have issues",
                            report.len()
                        )
                    };
                    let rows = collect_plugin_rows();
                    let _ = tx_p.send(Action::PluginsLoaded { rows, status });
                });
            }
            Effect::RefreshPlugins => {
                let tx_p = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let status = match corral_core::plugins::rebuild_plugin_index() {
                        Ok(idx) => format!("Refreshed ({} installed)", idx.plugins.len()),
                        Err(e) => format!("Refresh failed: {e}"),
                    };
                    let rows = collect_plugin_rows();
                    let _ = tx_p.send(Action::PluginsLoaded { rows, status });
                });
            }
            Effect::LoadQuotas { refresh } => {
                let tx_q = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let res = infra::quotas::fetch_quotas_snapshot(refresh);
                    let _ = tx_q.send(Action::QuotasLoaded(res));
                });
            }
            Effect::InjectAllPaneThemes {
                is_dark,
                tmux_names,
            } => {
                let (fg, bg) = match ctx.outer_colors.as_ref() {
                    Some(c)
                        if c.mode
                            == if is_dark {
                                ThemeMode::Dark
                            } else {
                                ThemeMode::Light
                            } =>
                    {
                        (
                            c.fg.clone().unwrap_or_else(|| {
                                if is_dark { "#D7DCDB" } else { "#252A2B" }.into()
                            }),
                            c.bg.clone().unwrap_or_else(|| {
                                if is_dark { "#171A1B" } else { "#F7F8F8" }.into()
                            }),
                        )
                    }
                    _ => (
                        if is_dark { "#D7DCDB" } else { "#252A2B" }.to_string(),
                        if is_dark { "#171A1B" } else { "#F7F8F8" }.to_string(),
                    ),
                };
                tokio::task::spawn_blocking(move || {
                    for tn in tmux_names {
                        if tn != "__demo_live__" {
                            tmux::inject_pane_colors(&tn, &fg, &bg);
                        }
                    }
                });
            }
            Effect::SaveScreenshot => {
                let tx_s = tx.clone();
                let (w, h) = crossterm::terminal::size().unwrap_or((120, 36));
                let Ok(mut term) = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h));
                let _ = term.draw(|f| {
                    ui::render(f, app);
                });
                let pal = app.palette;
                let svg = render_buffer_to_svg(term.backend().buffer(), w, h, &pal);
                tokio::task::spawn_blocking(move || {
                    let dir = data::cache_dir().join("screenshots");
                    if let Err(e) = std::fs::create_dir_all(&dir) {
                        let _ = tx_s.send(Action::Toast(format!("Screenshot failed: {e}")));
                        return;
                    }
                    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
                    let fname = format!("corral-tui-{ts}.svg");
                    let path = dir.join(&fname);
                    match std::fs::write(&path, svg) {
                        Ok(_) => {
                            let _ = tx_s.send(Action::Toast(format!("Saved {fname}")));
                        }
                        Err(e) => {
                            let _ = tx_s.send(Action::Toast(format!("Screenshot failed: {e}")));
                        }
                    }
                });
            }
            Effect::KillTmuxSession(tname) => {
                tokio::task::spawn_blocking(move || {
                    tmux::kill_session(&tname);
                });
            }
            Effect::ColdScanWorkspace => {
                let tx_c = tx.clone();
                let tombs = app.tombstones.clone();
                let read_only = app.read_only;
                tokio::task::spawn_blocking(move || {
                    let snap = corral_core::scanner::scan_sidebar_snapshot(
                        &corral_core::scanner::ScanConfig::default(),
                    );
                    if !read_only {
                        let snap_path = data::cache_dir().join("sidebar-snapshot.json");
                        let _ = snap.write_atomic(&snap_path);
                    }
                    let ws = data::load_real_workspace(&tombs);
                    if !ws.sessions.is_empty() {
                        let _ = tx_c.send(Action::WorkspaceReloaded(ws));
                    }
                });
            }
            Effect::CheckWorkspaceChanged => {
                let cur_rev = app.data.layout_revision;
                let tx_r = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let db = SidebarLayoutDb::default_db();
                    let rev = db.read_revision();
                    if rev > cur_rev {
                        let mut ws = data::WorkspaceData::default();
                        db.load_into(&mut ws);
                        let _ = tx_r.send(Action::LayoutReloaded(ws));
                    }
                });
                if !app.is_demo {
                    spawn_open_pane_freshness_check(app, tx);
                }
            }
            Effect::CheckConversationFreshness => {
                if !app.is_demo {
                    spawn_open_pane_freshness_check(app, tx);
                }
            }
            Effect::SendChatMessage {
                session,
                tmux_name,
                text,
                width,
                height,
            } => {
                let tx_c = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let target_tmux = tmux_name.or_else(|| session.hosted_tmux_name.clone());
                    if let Some(tname) = target_tmux {
                        match tmux::send_chat_message_to_pane(&tname, &session.runtime, &text) {
                            Ok(()) => {
                                let _ = tx_c.send(Action::ChatMessageSent {
                                    key: session.key,
                                    tmux_name: tname,
                                    text,
                                });
                            }
                            Err(e) => {
                                let _ = tx_c.send(Action::ChatSendFailed {
                                    key: session.key,
                                    text,
                                    error: e,
                                });
                            }
                        }
                    } else {
                        match tmux::resume_and_send_chat_message(
                            &session.runtime,
                            &session.id,
                            &session.path,
                            &session.cwd,
                            &text,
                            width,
                            height,
                        ) {
                            Ok((_k, tname)) => {
                                let _ = tx_c.send(Action::ChatMessageSent {
                                    key: session.key,
                                    tmux_name: tname,
                                    text,
                                });
                            }
                            Err(e) => {
                                let _ = tx_c.send(Action::ChatSendFailed {
                                    key: session.key,
                                    text,
                                    error: e,
                                });
                            }
                        }
                    }
                });
            }
            Effect::InterruptSession {
                key: _,
                tmux_name,
                runtime,
            } => {
                tokio::task::spawn_blocking(move || {
                    let _ = tmux::interrupt_hosted_session(&tmux_name, &runtime);
                });
            }
            Effect::LoadSessionModel {
                key,
                runtime,
                id,
                path,
                allow_blocking,
            } => {
                let started = std::time::Instant::now();
                app.model_reads.insert(key.clone(), started);
                let tx_m = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let (model, effort, catalog) =
                        corral_core::model_switch::resolve_session_model_state(
                            &runtime,
                            &id,
                            &path,
                            allow_blocking,
                        );
                    let _ = tx_m.send(Action::SessionModelLoaded {
                        started,
                        key,
                        model,
                        effort,
                        catalog: Some(catalog),
                    });
                });
            }
            Effect::SwitchSessionModel {
                session,
                tmux_name,
                model,
                effort,
                width,
                height,
            } => {
                let tx_m = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let sw_sess = corral_core::model_switch::SwitchSession {
                        key: session.key.clone(),
                        runtime: session.runtime.clone(),
                        id: session.id.clone(),
                        path: session.path.clone(),
                        pane: tmux_name,
                        attention: if session.dot == data::AttentionDot::Working {
                            "working".into()
                        } else {
                            "idle".into()
                        },
                    };
                    let restart_fn = |extra_argv: &[String]| -> Result<(), String> {
                        let Some(pane_name) = sw_sess.pane.as_deref() else {
                            return Ok(());
                        };
                        let cwd = if session.cwd.is_empty() {
                            "."
                        } else {
                            session.cwd.as_str()
                        };
                        tmux::restart_hosted_session_with_extra_argv(
                            &sw_sess.runtime,
                            &sw_sess.id,
                            &sw_sess.path,
                            cwd,
                            pane_name,
                            width,
                            height,
                            extra_argv,
                        )
                    };
                    match corral_core::model_switch::set_session_model(
                        &sw_sess,
                        model.as_deref(),
                        effort.as_deref(),
                        &restart_fn,
                    ) {
                        Ok(res) => {
                            let (cur_m, cur_e, cat) =
                                corral_core::model_switch::resolve_session_model_state(
                                    &session.runtime,
                                    &session.id,
                                    &session.path,
                                    false,
                                );
                            // A queued request is not the running selection.
                            let (final_m, final_e) = if res["applied"] == "deferred" {
                                (cur_m, cur_e)
                            } else {
                                (
                                    res["model"].as_str().map(String::from).or(cur_m),
                                    res["reasoning_level"].as_str().map(String::from).or(cur_e),
                                )
                            };
                            let _ = tx_m.send(Action::SessionModelSwitched {
                                key: session.key,
                                model: final_m,
                                effort: final_e,
                                catalog: Some(cat),
                                error: None,
                            });
                        }
                        Err((_, err)) => {
                            let _ = tx_m.send(Action::SessionModelSwitched {
                                key: session.key,
                                model: None,
                                effort: None,
                                catalog: None,
                                error: Some(err),
                            });
                        }
                    }
                });
            }
            Effect::LoadComposerCompletions {
                key,
                kind,
                runtime,
                cwd,
                query,
            } => {
                let tx_c = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let raw = match kind {
                        crate::app::chat_features::CompletionKind::Skill => {
                            corral_core::composer_completions::list_session_skills(
                                &runtime, &cwd, &query, 30,
                            )
                        }
                        crate::app::chat_features::CompletionKind::File => {
                            corral_core::composer_completions::list_workspace_files(
                                &cwd, &query, 30,
                            )
                        }
                    };
                    let items = crate::app::chat_features::completions_from_json(kind, &raw);
                    let _ = tx_c.send(Action::ComposerCompletionsLoaded {
                        key,
                        kind,
                        query,
                        items,
                    });
                });
            }
            Effect::SetDefaultPaneMode(mode) => {
                if !app.is_demo && !app.read_only {
                    tokio::task::spawn_blocking(move || {
                        SidebarLayoutDb::default_db().set_default_pane_mode(mode);
                    });
                }
            }
            Effect::SetShowAgentActivity(show) => {
                if !app.is_demo && !app.read_only {
                    tokio::task::spawn_blocking(move || {
                        SidebarLayoutDb::default_db().set_show_agent_activity(show);
                    });
                }
            }
        }
    }
    should_quit
}

fn chat_tail_signature(messages: &[data::ConversationMessage]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    messages.len().hash(&mut h);
    for msg in messages.iter().rev().take(8) {
        msg.role.hash(&mut h);
        msg.text.hash(&mut h);
        msg.ts_epoch.map(f64::to_bits).hash(&mut h);
        msg.tools.hash(&mut h);
    }
    h.finish()
}

fn spawn_open_pane_freshness_check(app: &AppState, tx: &UnboundedSender<Action>) {
    static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    let targets: Vec<_> = app
        .panes
        .iter()
        .filter_map(|p| {
            let key = &p.session_key;
            if key.starts_with("shell:") || app.pending_convs.contains(key) {
                return None;
            }
            let session = app.data.sessions.get(key)?;
            let is_active_chat = p.is_chat_view()
                && (p.chat_sending
                    || !p.chat_streaming_text.is_empty()
                    || p.chat_stream_anchor_prompt.is_some()
                    || p.chat_working_status.is_some()
                    || (session.live && session.dot == data::AttentionDot::Working)
                    || app
                        .chat_fast_poll_until
                        .is_some_and(|dl| Instant::now() < dl));
            if session.path.is_empty() && !is_active_chat {
                return None;
            }
            let cached_sig = app
                .conversations
                .get(key)
                .map(|msgs| chat_tail_signature(msgs));
            Some((
                session.clone(),
                app.conv_file_fps.get(key).copied(),
                is_active_chat,
                cached_sig,
            ))
        })
        .collect();
    if targets.is_empty() || IN_FLIGHT.swap(true, Ordering::AcqRel) {
        return;
    }
    let tx_c = tx.clone();
    tokio::task::spawn_blocking(move || {
        struct ResetGuard;
        impl Drop for ResetGuard {
            fn drop(&mut self) {
                IN_FLIGHT.store(false, Ordering::Release);
            }
        }
        let _guard = ResetGuard;
        for (session, cached_fp, is_active_chat, cached_sig) in targets {
            let cur_fp = data::conversation_file_fingerprint(&session);
            let fp_changed = cur_fp != 0 && cached_fp != Some(cur_fp);
            if fp_changed || (is_active_chat && (cur_fp == 0 || session.runtime == "opencode")) {
                let stamp = SessionConvStamp::from_session(&session);
                let messages = data::load_conversation(&session);
                if fp_changed || cached_sig != Some(chat_tail_signature(&messages)) {
                    let _ = tx_c.send(Action::ConversationLoaded {
                        key: session.key,
                        messages,
                        stamp,
                        file_fp: cur_fp,
                    });
                }
            }
        }
    });
}

fn collect_plugin_rows() -> Vec<app::modal::PluginRow> {
    let idx = corral_core::plugins::load_plugin_index();
    let mut rows = Vec::new();
    let mut installed_cmds: HashSet<String> = HashSet::new();
    for (name, entry) in idx.plugins {
        for c in &entry.commands {
            installed_cmds.insert(format!("corral-{c}"));
        }
        rows.push(app::modal::PluginRow {
            kind: app::modal::PluginRowKind::Installed,
            name,
            version: entry.version,
            description: entry.description,
            enabled: entry.enabled,
            commands: entry.commands,
            status: "installed".to_string(),
            entrypoint: entry.entrypoint,
        });
    }
    for &cat in corral_core::plugins::OFFICIAL_CATALOG_NAMES {
        if !rows.iter().any(|r| r.name == cat) {
            rows.push(app::modal::PluginRow {
                kind: app::modal::PluginRowKind::Catalog,
                name: cat.to_string(),
                version: String::new(),
                description: format!("Official {cat} plugin"),
                enabled: false,
                commands: vec![cat.to_string()],
                status: "official catalog (press i to install)".to_string(),
                entrypoint: String::new(),
            });
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        let mut seen_bin = HashSet::new();
        for dir in std::env::split_paths(&path_var) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for ent in entries.flatten() {
                let fname = ent.file_name().to_string_lossy().into_owned();
                if let Some(cmd_suffix) = fname.strip_prefix("corral-") {
                    if cmd_suffix.is_empty()
                        || matches!(cmd_suffix, "tui" | "tui-rs" | "daemon" | "remote")
                        || installed_cmds.contains(&fname)
                        || !seen_bin.insert(fname.clone())
                    {
                        continue;
                    }
                    let p = ent.path();
                    if p.is_file() {
                        rows.push(app::modal::PluginRow {
                            kind: app::modal::PluginRowKind::Path,
                            name: cmd_suffix.to_string(),
                            version: String::new(),
                            description: p.display().to_string(),
                            enabled: true,
                            commands: vec![cmd_suffix.to_string()],
                            status: "PATH binary".to_string(),
                            entrypoint: p.display().to_string(),
                        });
                    }
                }
            }
        }
    }
    rows
}

fn spawn_early_exit_monitor(
    tx: UnboundedSender<Action>,
    key: String,
    runtime: String,
    tmux_name: String,
) {
    if tmux_name == "__demo_live__" {
        return;
    }
    tokio::task::spawn_blocking(move || {
        for wait_ms in [450u64, 700u64] {
            std::thread::sleep(Duration::from_millis(wait_ms));
            let Ok(out) = tmux::tmux_cmd()
                .args([
                    "list-panes",
                    "-t",
                    &tmux_name,
                    "-F",
                    "#{pane_dead}|#{pane_dead_status}",
                ])
                .output()
            else {
                return;
            };
            if !out.status.success() {
                return;
            }
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(first_line) = text.lines().next() {
                if let Some((dead, code_s)) = first_line.trim().split_once('|') {
                    if dead == "1" {
                        let code = code_s.trim().parse::<i32>().ok();
                        if code != Some(0) {
                            let cap = tmux::tmux_cmd()
                                .args(["capture-pane", "-p", "-t", &tmux_name, "-S", "-40"])
                                .output()
                                .ok()
                                .filter(|o| o.status.success())
                                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                                .unwrap_or_default();
                            let mut tail: Vec<String> = cap
                                .lines()
                                .map(|l| l.trim_end().to_string())
                                .filter(|l| !l.trim().is_empty())
                                .collect();
                            if tail.len() > 12 {
                                tail = tail.split_off(tail.len() - 12);
                            }
                            let _ = tx.send(Action::StartupProcessExited {
                                key,
                                runtime,
                                exit_code: code,
                                output_tail: tail,
                            });
                        }
                        return;
                    }
                }
            }
        }
    });
}

fn session_item_from_snapshot(s: &corral_core::snapshot::SnapshotSession) -> data::SessionItem {
    let title = s
        .native_title
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .map(|t| t.to_string())
        .unwrap_or_else(|| s.fallback_title.clone());
    let project_label = s
        .cwd
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|p| !p.is_empty())
        .unwrap_or("project")
        .to_string();
    data::SessionItem {
        key: s.key(),
        runtime: s.source.clone(),
        id: s.id.clone(),
        path: s.path.clone(),
        cwd: s.cwd.clone(),
        project_label,
        title,
        mtime: s.mtime,
        live: s.live || s.keepalive_name.is_some(),
        hosted_tmux_name: s.keepalive_name.clone(),
        loop_count: s.loop_count,
        first_user_msg: s.first_user_msg.clone(),
        last_user_msg: s.last_user_msg.clone(),
        last_agent_msg: s.last_agent_msg.clone(),
        status_tag: s.status_tag.clone(),
        dot: data::AttentionDot::None,
        needs_attention: false,
        delegated_run: None,
    }
}

fn color_to_hex(c: ratatui::style::Color, fallback: &str) -> String {
    match c {
        ratatui::style::Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        _ => fallback.to_string(),
    }
}

fn svg_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_buffer_to_svg(buf: &ratatui::buffer::Buffer, w: u16, h: u16, pal: &Palette) -> String {
    let cw = 8.4_f64;
    let ch = 18.0_f64;
    let pad = 12.0_f64;
    let svg_w = pad * 2.0 + (w as f64) * cw;
    let svg_h = pad * 2.0 + (h as f64) * ch;
    let bg_default = color_to_hex(pal.background, "#171a1b");
    let fg_default = color_to_hex(pal.foreground, "#d7dcdb");
    let mut out = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{svg_w:.1}\" height=\"{svg_h:.1}\" viewBox=\"0 0 {svg_w:.1} {svg_h:.1}\">\n\
         <rect width=\"100%\" height=\"100%\" rx=\"8\" fill=\"{bg_default}\"/>\n\
         <g font-family=\"SFMono-Regular,Menlo,Monaco,Consolas,monospace\" font-size=\"13\">\n"
    );
    for y in 0..h {
        let py = pad + (y as f64) * ch;
        for x in 0..w {
            let cell = &buf[(x, y)];
            let cbg = color_to_hex(cell.bg, &bg_default);
            if cbg != bg_default {
                let px = pad + (x as f64) * cw;
                out.push_str(&format!(
                    "<rect x=\"{px:.1}\" y=\"{py:.1}\" width=\"{cw:.1}\" height=\"{ch:.1}\" fill=\"{cbg}\"/>\n"
                ));
            }
            let sym = cell.symbol();
            if !sym.trim().is_empty() {
                let px = pad + (x as f64) * cw;
                let ty = py + 13.5;
                let cfg = color_to_hex(cell.fg, &fg_default);
                let bold = if cell.modifier.contains(ratatui::style::Modifier::BOLD) {
                    " font-weight=\"bold\""
                } else {
                    ""
                };
                out.push_str(&format!(
                    "<text x=\"{px:.1}\" y=\"{ty:.1}\" fill=\"{cfg}\"{bold}>{}</text>\n",
                    svg_escape(sym)
                ));
            }
        }
    }
    out.push_str("</g>\n</svg>\n");
    out
}

fn resolve_pointer_shape(app: &AppState, x: u16, y: u16) -> PointerShape {
    // When a modal is open, block all underlying background hit regions (cards, resizer,
    // topbar, pane close buttons) and only expose modal controls + modal footer shortcuts.
    if !app.modals.is_empty() {
        let over_modal_clickable = app
            .hits
            .footer_item_rects
            .iter()
            .any(|(r, _)| hit(*r, x, y))
            || (matches!(app.modals.last(), Some(app::modal::Modal::NewSession(_)))
                && (app
                    .hits
                    .ns_dir_tree_rects
                    .iter()
                    .any(|(r, _)| hit(*r, x, y))
                    || app.hits.ns_qs_rects.iter().any(|(r, _)| hit(*r, x, y))
                    || hit(app.hits.ns_open_folder_rect, x, y)
                    || app.hits.ns_proj_rects.iter().any(|(r, _)| hit(*r, x, y))
                    || app.hits.ns_rt_rects.iter().any(|(r, _)| hit(*r, x, y))))
            || app
                .hits
                .model_effort_rects
                .iter()
                .any(|(r, _)| hit(*r, x, y))
            || app.hits.modal_item_rects.iter().any(|(r, _)| hit(*r, x, y));

        return if over_modal_clickable {
            PointerShape::Pointer
        } else {
            PointerShape::Default
        };
    }

    if app.dragging_resizer || hit(app.hits.resizer_rect, x, y) {
        return PointerShape::EwResize;
    }
    if app.dragging_chat_scrollbar.is_some() {
        return PointerShape::Pointer;
    }

    let update_toast_visible = !app.update_dismissed && app.update_offer.is_some();
    let over_filter_clear = !app.filter_query.is_empty()
        && hit(app.hits.filter_input_rect, x, y)
        && app.hits.filter_input_rect.width >= 3
        && x >= app.hits.filter_input_rect.x + app.hits.filter_input_rect.width - 3;

    let over_clickable = (update_toast_visible
        && (hit(app.hits.update_toast_close_rect, x, y) || hit(app.hits.update_toast_rect, x, y)))
        || hit(app.hits.new_session_rect, x, y)
        || over_filter_clear
        || (!app.runtime_filters.is_empty() && hit(app.hits.agent_clear_rect, x, y))
        || hit(app.hits.agent_chip_rect, x, y)
        || (!app.project_filters.is_empty() && hit(app.hits.project_clear_rect, x, y))
        || hit(app.hits.project_chip_rect, x, y)
        || hit(app.hits.focus_chip_rect, x, y)
        || hit(app.hits.sidebar_toggle_rect, x, y)
        || hit(app.hits.footer_brand_rect, x, y)
        || app
            .hits
            .footer_item_rects
            .iter()
            .any(|(r, _)| hit(*r, x, y))
        || app
            .hits
            .topbar_runtime_rects
            .iter()
            .any(|(r, _)| hit(*r, x, y))
        || app.hits.pane_close_rects.iter().any(|(r, _)| hit(*r, x, y))
        || app.hits.pane_model_rects.iter().any(|(r, _)| hit(*r, x, y))
        || app
            .hits
            .preview_resume_rects
            .iter()
            .any(|(r, _)| hit(*r, x, y))
        || app
            .hits
            .hud_prompt_rects
            .iter()
            .any(|(r, _, _)| hit(*r, x, y))
        || app.hits.hud_latest_rects.iter().any(|(r, _)| hit(*r, x, y))
        || app.hits.hud_rects.iter().any(|(r, _)| hit(*r, x, y))
        || app
            .hits
            .chat_scrollbar_hits
            .iter()
            .any(|h| hit(h.hot_lane, x, y))
        || app
            .hits
            .sticky_anchor_rects
            .iter()
            .any(|(r, _, _)| hit(*r, x, y))
        || app.hits.list_row_rects.iter().any(|(r, idx)| {
            hit(*r, x, y) && app.rows.get(*idx).is_some_and(|row| row.is_selectable())
        });

    if over_clickable {
        PointerShape::Pointer
    } else {
        PointerShape::Default
    }
}

fn update_pointer_shape(app: &AppState, x: u16, y: u16, tracker: &mut PointerTracker) {
    tracker.set(resolve_pointer_shape(app, x, y));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::modal::Modal;
    use crate::app::state::TextSelection;
    use crate::infra::data::ACTIVE_RUNTIMES;
    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };

    fn make_demo_app() -> AppState {
        let (ws, convs, ansi) = data::build_demo_workspace();
        let mut installed = HashMap::new();
        for rt in ACTIVE_RUNTIMES {
            installed.insert((*rt).to_string(), true);
        }
        AppState::new(
            ws,
            Palette::dark(),
            convs,
            Some(ansi),
            1.0,
            installed,
            true,
            true,
        )
    }

    fn key(code: KeyCode, mods: KeyModifiers) -> Action {
        Action::Key(KeyEvent::new(code, mods))
    }

    fn test_screen_text(buf: &ratatui::buffer::Buffer, w: u16, h: u16) -> String {
        let mut out = String::new();
        for y in 0..h {
            for x in 0..w {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn test_rect_text(buf: &ratatui::buffer::Buffer, rect: ratatui::layout::Rect) -> String {
        let mut out = String::new();
        for y in rect.y..rect.y + rect.height {
            for x in rect.x..rect.x + rect.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn test_is_art_braille(sym: &str) -> bool {
        sym.chars()
            .any(|c| ('\u{2800}'..='\u{28ff}').contains(&c) && c != '\u{2800}')
    }

    fn test_braille_bounds(
        buf: &ratatui::buffer::Buffer,
        rect: ratatui::layout::Rect,
    ) -> Option<(u16, u16, u16, u16)> {
        let mut bounds: Option<(u16, u16, u16, u16)> = None;
        for y in rect.y..rect.y + rect.height {
            for x in rect.x..rect.x + rect.width {
                if test_is_art_braille(buf[(x, y)].symbol()) {
                    bounds = Some(match bounds {
                        None => (x, y, x, y),
                        Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
                    });
                }
            }
        }
        bounds
    }

    fn test_insert_empty_session(app: &mut AppState, runtime: &str, id: &str) -> String {
        let key = format!("{runtime}:{id}");
        app.data.sessions.insert(
            key.clone(),
            data::SessionItem {
                key: key.clone(),
                runtime: runtime.into(),
                id: id.into(),
                path: String::new(),
                cwd: "/tmp/art-project".into(),
                project_label: "art-project".into(),
                title: format!("Empty {runtime}"),
                mtime: 1_800_000_000.0,
                live: false,
                hosted_tmux_name: None,
                loop_count: None,
                first_user_msg: String::new(),
                last_user_msg: String::new(),
                last_agent_msg: String::new(),
                status_tag: String::new(),
                dot: data::AttentionDot::None,
                needs_attention: false,
                delegated_run: None,
            },
        );
        if !app.data.order.contains(&key) {
            app.data.order.push(key.clone());
        }
        app.conversations.remove(&key);
        key
    }

    fn test_assert_empty_art(
        buf: &ratatui::buffer::Buffer,
        viewport: ratatui::layout::Rect,
        runtime: &str,
    ) {
        let art = crate::ui::chat_empty_art::select_empty_art(
            runtime,
            viewport.width as usize,
            viewport.height as usize,
        )
        .unwrap_or_else(|| panic!("missing art for {runtime}"));
        let x0 = viewport.x + ((viewport.width as usize - art.width) / 2) as u16;
        let y0 = viewport.y + ((viewport.height as usize - art.height) / 2) as u16;
        for (row, line) in art.lines.iter().enumerate() {
            for (col, ch) in line.chars().enumerate() {
                let x = x0 + col as u16;
                let y = y0 + row as u16;
                let sym = buf[(x, y)].symbol();
                assert_eq!(
                    sym,
                    ch.to_string(),
                    "art mismatch for {runtime} at ({x},{y})"
                );
            }
        }
        for y in viewport.y..viewport.y + viewport.height {
            for x in viewport.x..viewport.x + viewport.width {
                let in_block =
                    x >= x0 && x < x0 + art.width as u16 && y >= y0 && y < y0 + art.height as u16;
                if !in_block {
                    assert!(
                        !test_is_art_braille(buf[(x, y)].symbol()),
                        "unexpected Braille outside {runtime} art at ({x},{y})"
                    );
                }
            }
        }
        let (bx0, by0, bx1, by1) = test_braille_bounds(buf, viewport).expect("art bounds");
        assert_eq!((bx0, by0), (x0, y0), "{runtime} art origin");
        assert_eq!(
            (bx1 + 1 - bx0, by1 + 1 - by0),
            (art.width as u16, art.height as u16),
            "{runtime} art size"
        );
        let left = bx0 - viewport.x;
        let right = viewport.x + viewport.width - 1 - bx1;
        assert!(
            left.abs_diff(right) <= 1,
            "{runtime} art not horizontally centered: left={left} right={right} viewport={viewport:?}"
        );
        let top = by0 - viewport.y;
        let bottom = viewport.y + viewport.height - 1 - by1;
        assert!(
            top.abs_diff(bottom) <= 1,
            "{runtime} art not vertically centered: top={top} bottom={bottom} viewport={viewport:?}"
        );
    }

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
        assert!(full.contains("Agent: All"));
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

        // Ctrl+S opens Settings modal globally inside a live pane; Plugins is row 4 inside Settings
        let eff_s = app.update(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert!(!eff_s.iter().any(|e| matches!(e, Effect::ForwardKey { .. })));
        assert!(matches!(app.top_modal(), Some(Modal::Settings { .. })));
        for _ in 0..4 {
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
    fn pane_size_heal_backoff_retries_and_cools_down() {
        use crate::app::state::{
            PaneSizeHeal, HOST_SIZE_HEAL_COOLDOWN, HOST_SIZE_HEAL_INTERVAL, HOST_SIZE_HEAL_MAX,
        };
        let mut heal = PaneSizeHeal::default();
        let t0 = Instant::now();
        let expected = (78, 55);
        let actual = (78, 33);
        assert!(heal.on_snapshot(expected, actual, t0));
        assert!(!heal.on_snapshot(expected, actual, t0 + Duration::from_millis(500)));
        let t1 = t0 + HOST_SIZE_HEAL_INTERVAL;
        assert!(heal.on_snapshot(expected, actual, t1));
        let t2 = t1 + HOST_SIZE_HEAL_INTERVAL;
        assert!(heal.on_snapshot(expected, actual, t2));
        assert_eq!(HOST_SIZE_HEAL_MAX, 3);
        // Three attempts reached: wait for the cooldown before retrying.
        assert!(!heal.on_snapshot(expected, actual, t2 + HOST_SIZE_HEAL_INTERVAL));
        assert!(!heal.on_snapshot(
            expected,
            actual,
            t2 + HOST_SIZE_HEAL_COOLDOWN - Duration::from_millis(1)
        ));
        let t3 = t2 + HOST_SIZE_HEAL_COOLDOWN;
        assert!(heal.on_snapshot(expected, actual, t3));
        // Matching dimensions reset the counter and cooldown.
        assert!(!heal.on_snapshot(expected, expected, t3 + Duration::from_millis(1)));
        assert!(heal.on_snapshot(expected, actual, t3 + Duration::from_millis(2)));
        // A new pane layout also resets backoff.
        assert!(heal.on_snapshot((80, 55), actual, t3 + Duration::from_millis(3)));
    }

    #[test]
    fn live_snapshot_emits_size_heal_effect_on_drift() {
        let mut app = make_demo_app();
        app.is_demo = false;
        app.read_only = false;
        let key = app.panes[0].session_key.clone();
        app.open_single_pane(&key, false);
        app.panes[0].tmux_name = Some("corral-pi-heal".into());
        app.panes[0].view_mode = data::PaneViewMode::Terminal;
        app.sidebar_visible = true;
        let mut term = Terminal::new(TestBackend::new(118, 58)).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let rect = app.hits.pane_rects[0];
        assert_eq!((rect.width, rect.height), (78, 55));
        let drifted = crate::infra::tmux::PaneState {
            pane_width: rect.width,
            pane_height: 33,
            ..Default::default()
        };
        let snapshot = |gen, state: crate::infra::tmux::PaneState| Action::LiveSnapshot {
            tmux_name: "corral-pi-heal".into(),
            raw_ansi: "SIZEHEAL 78x33".into(),
            state,
            history_offset: 0,
            gen,
        };

        let effects = app.update(snapshot(1, drifted.clone()));
        assert!(
            effects.iter().any(|e| matches!(
                e,
                Effect::HealLivePaneSize {
                    tmux_name,
                    width: 78,
                    height: 55,
                    history_offset: 0,
                    actual_width: 78,
                    actual_height: 33,
                } if tmux_name == "corral-pi-heal"
            )),
            "expected size heal effect, got {effects:?}"
        );

        // Backoff suppresses an immediate duplicate heal.
        let effects = app.update(snapshot(2, drifted.clone()));
        assert!(!effects
            .iter()
            .any(|e| matches!(e, Effect::HealLivePaneSize { .. })));

        // Matching actual dimensions reset the heal state.
        let mut matched = drifted.clone();
        matched.pane_height = rect.height;
        let effects = app.update(snapshot(3, matched));
        assert!(!effects
            .iter()
            .any(|e| matches!(e, Effect::HealLivePaneSize { .. })));
        let effects = app.update(snapshot(4, drifted.clone()));
        assert!(effects
            .iter()
            .any(|e| matches!(e, Effect::HealLivePaneSize { .. })));

        // A stale generation and legacy states without dimensions never heal.
        let effects = app.update(snapshot(3, drifted.clone()));
        assert!(!effects
            .iter()
            .any(|e| matches!(e, Effect::HealLivePaneSize { .. })));
        let effects = app.update(snapshot(5, crate::infra::tmux::PaneState::default()));
        assert!(!effects
            .iter()
            .any(|e| matches!(e, Effect::HealLivePaneSize { .. })));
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
        app.selection = Some(TextSelection {
            pane_idx: 0,
            start: (2, 0),
            end: (12, 0),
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
            Effect::ResumeSession { .. }
                | Effect::SpawnHosted { .. }
                | Effect::SendChatMessage { .. }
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
        assert_eq!(field.y, transcript.y + transcript.height);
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
        assert_eq!(app.hits.pane_rects[1].height, body.height + field.height);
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

    #[test]
    fn new_session_custom_folder_mode_validates_directory() {
        let mut app = make_demo_app();
        app.update(key(KeyCode::Char('n'), KeyModifiers::CONTROL));
        app.update(key(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert!(matches!(
            app.top_modal(),
            Some(Modal::NewSession(ns)) if ns.custom_dir_mode
        ));
        // Type invalid path and submit
        for ch in "/nonexistent-corral-test-dir-999".chars() {
            app.update(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.update(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            app.top_modal(),
            Some(Modal::NewSession(ns)) if ns.custom_dir_mode && ns.custom_dir_error.is_some()
        ));
    }

    #[test]
    fn w7_01_close_split_pane_preserves_focused_member_and_keeps_base_focus_in_bounds() {
        let mut app = make_demo_app();
        let keys: Vec<String> = app.visible_session_keys().into_iter().take(3).collect();
        assert_eq!(keys.len(), 3);
        app.open_group_panes_focus(&keys, Some(&keys[2]), true);
        app.base_focus = crate::app::state::BaseFocus::Pane(2);
        assert_eq!(app.active_pane_idx, 2);

        // Close unfocused pane 0 while pane 2 is focused -> focus MUST stay on keys[2] (now idx 1)
        // and base_focus MUST update to Pane(1) (never dangle at out-of-bounds Pane(2)).
        app.close_pane(0);
        assert_eq!(app.panes.len(), 2);
        assert_eq!(app.panes[app.active_pane_idx].session_key, keys[2]);
        assert_eq!(app.active_pane_idx, 1);
        assert_eq!(app.base_focus, crate::app::state::BaseFocus::Pane(1));

        // Close focused pane 1 (2 -> 1) -> moves cleanly to surviving keys[1] (idx 0).
        app.close_pane(1);
        assert_eq!(app.panes.len(), 1);
        assert_eq!(app.panes[0].session_key, keys[1]);
        assert_eq!(app.active_pane_idx, 0);
        assert_eq!(app.base_focus, crate::app::state::BaseFocus::Pane(0));
    }

    #[test]
    fn w7_02_quick_filter_cycles_focus_active_off_and_preserves_pinned_visibility() {
        let mut app = make_demo_app();
        assert_eq!(app.quick_filter, data::QuickFilterMode::Off);
        app.quick_filter = app.quick_filter.next();
        assert_eq!(app.quick_filter, data::QuickFilterMode::Focus);
        app.rebuild_rows(None);
        assert!(
            app.visible_session_keys()
                .iter()
                .any(|k| k == "claude:demo-login"),
            "pinned session must stay visible in Focus mode"
        );
        app.quick_filter = app.quick_filter.next();
        assert_eq!(app.quick_filter, data::QuickFilterMode::Active);
        app.quick_filter = app.quick_filter.next();
        assert_eq!(app.quick_filter, data::QuickFilterMode::Off);
    }

    #[test]
    fn ux_p0_ctrl_backslash_is_removed_and_passes_through_to_live_pane() {
        let mut app = make_demo_app();
        app.panes[0].tmux_name = Some("corral-claude-live".into());
        app.panes[0].view_mode = data::PaneViewMode::Terminal;
        app.base_focus = crate::app::state::BaseFocus::Pane(0);

        let eff = app.update(key(KeyCode::Char('\\'), KeyModifiers::CONTROL));
        assert_eq!(app.base_focus, crate::app::state::BaseFocus::Pane(0));
        assert!(eff.iter().any(|e| matches!(e, Effect::ForwardKey { .. })));
    }

    #[test]
    fn ux_p0_shell_pane_stays_out_of_sidebar_and_kills_tmux_on_close() {
        let mut app = make_demo_app();
        app.is_demo = false;
        let orig_order_len = app.data.order.len();
        app.update(Action::HostedCreated {
            key: "shell:abc12345".into(),
            pending_key: None,
            tmux_name: "corral-shell-abc12345".into(),
            runtime: "shell".into(),
            cwd: "/tmp".into(),
            as_split: true,
        });
        assert_eq!(
            app.data.order.len(),
            orig_order_len,
            "free shell must not enter sidebar order"
        );
        let shell_idx = app
            .panes
            .iter()
            .position(|p| p.session_key == "shell:abc12345")
            .expect("shell pane mounted");
        assert_eq!(
            app.panes[shell_idx].tmux_name.as_deref(),
            Some("corral-shell-abc12345")
        );

        // Closing the shell pane emits KillTmuxSession so no orphan tmux shell leaks
        app.close_pane(shell_idx);
        let eff = app.initial_effects();
        assert!(
            eff.iter()
                .any(|e| matches!(e, Effect::KillTmuxSession(n) if n == "corral-shell-abc12345")),
            "closing shell pane must emit KillTmuxSession"
        );
    }

    #[test]
    fn ux_p0_search_ranks_exact_match_above_loose_fuzzy_and_scrolls_cursor() {
        let mut app = make_demo_app();
        app.update(key(KeyCode::Char('f'), KeyModifiers::CONTROL));
        for ch in "auth".chars() {
            app.update(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let top_key = match app.top_modal() {
            Some(Modal::Search { hits, .. }) => hits.first().map(|h| h.key.clone()),
            _ => None,
        };
        assert_eq!(
            top_key.as_deref(),
            Some("claude:demo-login"),
            "exact conversation hit 'auth' must rank above sparse fuzzy title hit"
        );
    }

    #[test]
    fn ux_p1_filter_row_keeps_focus_chip_visible_with_antigravity_at_39_cols() {
        let mut app = make_demo_app();
        app.runtime_filters.insert("antigravity".into());
        app.project_filters.insert("api-server".into());
        app.quick_filter = data::QuickFilterMode::Active;
        app.rebuild_rows(None);

        let backend = TestBackend::new(120, 36);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();

        let sb = app.hits.sidebar_rect;
        let fc = app.hits.focus_chip_rect;
        assert!(fc.width >= 6, "Focus/Active chip must retain full width");
        assert!(
            fc.x + fc.width <= sb.x + sb.width,
            "Focus/Active chip must stay inside sidebar width ({} + {} <= {})",
            fc.x,
            fc.width,
            sb.x + sb.width
        );
        let buf = term.backend().buffer();
        let row: String = (sb.x..sb.x + sb.width)
            .map(|x| buf[(x, fc.y)].symbol())
            .collect();
        assert!(
            row.contains("Active"),
            "Active chip text must remain fully visible: {row:?}"
        );
    }

    #[test]
    fn runtime_surfaces_hide_uninstalled_agents_and_keep_the_cursor() {
        let mut app = make_demo_app();
        app.installed_runtimes
            .retain(|rt, _| matches!(rt.as_str(), "claude" | "pi"));
        app.installed_runtimes.insert("pi".into(), false);
        app.rebuild_rows(None);
        assert_eq!(app.agent_picker_items(), ["claude"]);
        assert_eq!(
            app.new_pane_menu_items()
                .iter()
                .map(|p| p.0)
                .collect::<Vec<_>>(),
            ["shell", "claude"]
        );
        assert!(app.data.sessions.values().any(|s| s.runtime != "claude"));
        assert!(app
            .visible_session_keys()
            .iter()
            .all(|k| k.starts_with("claude:") || k.starts_with("shell:")));
        app.open_actions_modal();
        assert!(
            matches!(app.top_modal(), Some(Modal::Actions { choices, .. }) if choices.iter().filter_map(|c| match c {
            crate::app::modal::ActionChoice::NewFromHistory { runtime, .. } => Some(runtime.as_str()),
            _ => None,
        }).eq(["claude"]))
        );
        app.update(key(KeyCode::Esc, KeyModifiers::NONE));
        app.update(key(KeyCode::Char('n'), KeyModifiers::CONTROL));

        let backend = TestBackend::new(120, 36);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        assert!(
            app.hits.modal_cursor.is_some(),
            "NewSession Filter input must expose hardware cursor"
        );

        app.update(key(KeyCode::Right, KeyModifiers::NONE));
        app.update(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.hits.ns_rt_rects.len(), 1);
        assert!(matches!(app.top_modal(), Some(Modal::NewSession(ns))
            if ns.runtimes == ["claude"] && ns.runtime_cursor == 0
            && ns.quick_starts.iter().all(|c| c.runtime_id == "claude")));

        app.update(key(KeyCode::Esc, KeyModifiers::NONE));
        app.installed_runtimes.clear();
        app.open_new_session_modal();
        app.update(key(KeyCode::Right, KeyModifiers::NONE));
        let effects = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(effects.is_empty());
        assert!(matches!(app.top_modal(), Some(Modal::NewSession(ns)) if ns.runtimes.is_empty()));
    }

    #[test]
    fn ux_p2_wrap_text_breaks_on_word_boundaries() {
        let lines = ui::wrap_text(
            "Updated token cache implementation for task #00. All tests pass.",
            58,
        );
        assert!(
            !lines
                .iter()
                .any(|l| l.ends_with("test") || l.starts_with("s pass")),
            "wrap_text must not split 'tests' mid-word: {lines:?}"
        );
    }

    #[test]
    fn new_session_modal_highlights_both_project_and_agent_and_scrolls() {
        for dark in [true, false] {
            let mut app = make_demo_app();
            app.palette = if dark {
                Palette::dark()
            } else {
                Palette::light()
            };
            let pal = app.palette;
            app.update(key(KeyCode::Char('n'), KeyModifiers::CONTROL));

            let backend = TestBackend::new(120, 32);
            let mut term = Terminal::new(backend).unwrap();
            term.draw(|f| {
                ui::render(f, &mut app);
            })
            .unwrap();

            // Column 0 focused: project 0 has active selection_bg + "▎",
            // while agent 0 ALSO keeps passive split_active + "✓".
            let (p0_rect, p0_idx) = app.hits.ns_proj_rects[0];
            assert_eq!(p0_idx, 0);
            let (a0_rect, a0_idx) = app.hits.ns_rt_rects[0];
            assert_eq!(a0_idx, 0);
            {
                let buf = term.backend().buffer();
                assert_eq!(buf[(p0_rect.x, p0_rect.y)].symbol(), "▎");
                assert_eq!(buf[(p0_rect.x + 2, p0_rect.y)].bg, pal.selection_bg);
                assert_ne!(buf[(p0_rect.x + 2, p0_rect.y)].bg, pal.panel);
                assert_eq!(buf[(a0_rect.x + 1, a0_rect.y)].symbol(), "✓");
                assert_eq!(buf[(a0_rect.x + 3, a0_rect.y)].bg, pal.split_active);
                assert_ne!(buf[(a0_rect.x + 3, a0_rect.y)].bg, pal.panel);
            }

            // Clicking project 1 moves focus to Assistant column, yet project 1 MUST stay
            // visibly highlighted (split_active + "✓") while agent 0 lights up (selection_bg + "▎").
            let (p1_rect, p1_idx) = app.hits.ns_proj_rects[1];
            assert_eq!(p1_idx, 1);
            app.update(Action::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: p1_rect.x + 2,
                row: p1_rect.y,
                modifiers: KeyModifiers::NONE,
            }));
            app.update(key(KeyCode::Down, KeyModifiers::NONE)); // move agent cursor to 1 (Codex)

            term.draw(|f| {
                ui::render(f, &mut app);
            })
            .unwrap();
            let (p1_rect_after, _) = app.hits.ns_proj_rects[1];
            let (a1_rect, a1_idx) = app.hits.ns_rt_rects[1];
            assert_eq!(a1_idx, 1);
            {
                let buf = term.backend().buffer();
                assert_eq!(buf[(p1_rect_after.x, p1_rect_after.y)].symbol(), "✓");
                assert_eq!(
                    buf[(p1_rect_after.x + 2, p1_rect_after.y)].bg,
                    pal.split_active
                );
                assert_eq!(buf[(a1_rect.x + 1, a1_rect.y)].symbol(), "▎");
                assert_eq!(buf[(a1_rect.x + 3, a1_rect.y)].bg, pal.selection_bg);
            }
        }

        // Scroll check: moving cursor down across 12 projects keeps highlighted row visible.
        let mut app = make_demo_app();
        app.update(key(KeyCode::Char('n'), KeyModifiers::CONTROL));
        if let Some(Modal::NewSession(ns)) = app.modals.last_mut() {
            ns.projects = (0..12)
                .map(|i| (format!("proj-{i:02}"), format!("/tmp/proj-{i:02}")))
                .collect();
            ns.project_cursor = 10;
            ns.column = 0;
        }
        let backend = TestBackend::new(100, 22);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let hit_10 = app
            .hits
            .ns_proj_rects
            .iter()
            .find(|&&(_, idx)| idx == 10)
            .copied()
            .expect("scrolled project 10 must be visible in ns_proj_rects");
        assert_eq!(
            term.backend().buffer()[(hit_10.0.x, hit_10.0.y)].symbol(),
            "▎"
        );
        assert_eq!(
            term.backend().buffer()[(hit_10.0.x + 2, hit_10.0.y)].bg,
            app.palette.selection_bg
        );
    }

    #[test]
    fn new_session_opens_single_pane_while_new_pane_menu_opens_split() {
        let mut app = make_demo_app();
        app.is_demo = false;
        assert_eq!(app.panes.len(), 1);
        let initial_key = app.panes[0].session_key.clone();

        // 1. Ctrl+N -> select project -> select agent -> Enter must emit SpawnHosted { as_split: false }
        app.update(key(KeyCode::Char('n'), KeyModifiers::CONTROL));
        app.update(key(KeyCode::Right, KeyModifiers::NONE));
        let eff = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            eff.iter().any(|e| matches!(
                e,
                Effect::SpawnHosted {
                    as_split: false,
                    ..
                }
            )),
            "NewSession modal must spawn with as_split=false: {eff:?}"
        );

        // HostedCreated { as_split: false } opens a SINGLE pane (not split beside previous session)
        let eff_created = app.update(Action::HostedCreated {
            key: "claude:fresh-single-1".into(),
            pending_key: None,
            tmux_name: "corral-claude-fresh001".into(),
            runtime: "claude".into(),
            cwd: "/tmp/proj".into(),
            as_split: false,
        });
        assert_eq!(
            app.panes.len(),
            1,
            "new session from Ctrl+N must open in a single pane, not split"
        );
        assert_eq!(app.panes[0].session_key, "claude:fresh-single-1");
        assert_ne!(app.panes[0].session_key, initial_key);
        assert_eq!(app.base_focus, crate::app::state::BaseFocus::Pane(0));
        assert!(
            !eff_created
                .iter()
                .any(|e| matches!(e, Effect::SyncSplitGroup { .. })),
            "single-pane new session must never create a split group"
        );

        // 2. "+ New pane" menu -> Enter must emit SpawnHosted { as_split: true } and open split
        app.push_modal(Modal::NewPaneMenu { cursor: 1 });
        let eff_split = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
        let pk_split = eff_split.iter().find_map(|e| match e {
            Effect::SpawnHosted {
                pending_key,
                as_split: true,
                ..
            } => Some(pending_key.clone()),
            _ => None,
        });
        assert!(
            pk_split.is_some(),
            "NewPaneMenu must spawn with as_split=true: {eff_split:?}"
        );
        app.update(Action::HostedCreated {
            key: "codex:split-pane-2".into(),
            pending_key: pk_split.flatten(),
            tmux_name: "corral-codex-split002".into(),
            runtime: "codex".into(),
            cwd: "/tmp/proj".into(),
            as_split: true,
        });
        assert_eq!(
            app.panes.len(),
            2,
            "explicit + New pane must add a split pane"
        );
        assert_eq!(app.panes[1].session_key, "codex:split-pane-2");
        assert_eq!(app.base_focus, crate::app::state::BaseFocus::Pane(1));
    }

    #[test]
    fn new_session_quick_start_chips_align_by_column() {
        let mut app = make_demo_app();
        app.update(key(KeyCode::Char('n'), KeyModifiers::CONTROL));
        if let Some(Modal::NewSession(ns)) = app.modals.last_mut() {
            ns.quick_starts = vec![
                ("antigravity", "Codes"),
                ("antigravity", "Corral"),
                ("pi", "Corral"),
                ("pi", "PocketDesktop"),
                ("pi", "SeshKit"),
                ("antigravity", "NeatMark"),
                ("pi", "NeatMark"),
                ("pi", "Codes"),
            ]
            .into_iter()
            .map(|(rt, lbl)| crate::infra::data::RecentCombo {
                runtime_id: rt.into(),
                cwd: format!("/tmp/{lbl}"),
                project_label: lbl.into(),
            })
            .collect();
        }
        let backend = TestBackend::new(140, 32);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();

        assert_eq!(
            app.hits.ns_qs_rects.len(),
            8,
            "all 8 quick-start chips should fit in 2x4 aligned grid"
        );
        for col in 0..4 {
            let (top, top_i) = app.hits.ns_qs_rects[col];
            let (bot, bot_i) = app.hits.ns_qs_rects[col + 4];
            assert_eq!(top_i, col);
            assert_eq!(bot_i, col + 4);
            assert_eq!(
                top.x, bot.x,
                "column {col} leading X must align across rows"
            );
            assert_eq!(
                top.width, bot.width,
                "column {col} width must align across rows"
            );
            assert_eq!(top.y + 1, bot.y);
        }
    }

    #[test]
    fn sidebar_bidirectional_sticky_headers_stack_and_jump_cleanly() {
        let mut app = make_demo_app();
        let now = crate::infra::data::now_epoch();
        app.data.sessions.clear();
        app.data.order.clear();
        app.data.pinned_sessions.clear();
        app.data.groups.clear();

        // Build 4 sections: Pinned (3), Today (6), Yesterday (4), Older (5)
        let add = |app: &mut AppState, key: &str, mtime: f64, pinned: bool| {
            let (rt, id) = key.split_once(':').unwrap();
            app.data.sessions.insert(
                key.into(),
                crate::infra::data::SessionItem {
                    key: key.into(),
                    runtime: rt.into(),
                    id: id.into(),
                    path: String::new(),
                    cwd: "/tmp/corral".into(),
                    project_label: "corral".into(),
                    title: format!("Session {id}"),
                    mtime,
                    live: false,
                    hosted_tmux_name: None,
                    loop_count: Some(3),
                    first_user_msg: String::new(),
                    last_user_msg: String::new(),
                    last_agent_msg: String::new(),
                    status_tag: "done".into(),
                    dot: crate::infra::data::AttentionDot::None,
                    needs_attention: false,
                    delegated_run: None,
                },
            );
            app.data.order.push(key.into());
            if pinned {
                app.data.pinned_sessions.insert(key.into(), mtime);
            }
        };
        let local_noon = |days_ago: i64| -> f64 {
            use chrono::{Duration, Local, NaiveTime, TimeZone};
            let date = Local::now().date_naive() - Duration::days(days_ago);
            let naive = date.and_time(NaiveTime::from_hms_opt(12, 0, 0).unwrap());
            Local
                .from_local_datetime(&naive)
                .earliest()
                .map(|dt| dt.timestamp() as f64)
                .unwrap_or(now - 86400.0 * days_ago as f64)
        };
        let today_ts = local_noon(0);
        let yest_ts = local_noon(1);
        let older_ts = local_noon(10);
        for i in 0..3 {
            add(
                &mut app,
                &format!("claude:pin-{i}"),
                today_ts - 10.0 - i as f64,
                true,
            );
        }
        for i in 0..6 {
            add(
                &mut app,
                &format!("codex:today-{i}"),
                today_ts - 120.0 - i as f64,
                false,
            );
        }
        for i in 0..4 {
            add(&mut app, &format!("pi:yest-{i}"), yest_ts - i as f64, false);
        }
        for i in 0..5 {
            add(
                &mut app,
                &format!("cursor:old-{i}"),
                older_ts - i as f64,
                false,
            );
        }
        app.older_expanded = true;
        app.rebuild_rows(None);
        assert_eq!(app.section_anchors.len(), 4);

        let backend = TestBackend::new(120, 26); // list_area.height = 20
        let mut term = Terminal::new(backend).unwrap();

        // 1. At scroll=0: top stack empty, bottom stack shows Yesterday & Older
        app.list_scroll_lines = 0;
        app.scroll_to_selected = false;
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        assert!(
            !app.hits.sticky_anchor_rects.is_empty(),
            "bottom sticky anchors should appear when lower sections are off-screen"
        );
        let list_top = app.hits.list_rect.y;
        assert!(
            app.hits
                .sticky_anchor_rects
                .iter()
                .all(|(r, _, _)| r.y > list_top),
            "at scroll=0 there should be no top-stacked headers"
        );

        // 2. Scroll deep into Older: top stack shows Pinned, Today, Yesterday; bottom stack empty
        let older_start = app.section_anchors[3].start_line;
        let today_start = app.section_anchors[1].start_line;
        app.list_scroll_lines = older_start + 3;
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let top_rects: Vec<_> = app
            .hits
            .sticky_anchor_rects
            .iter()
            .filter(|(r, _, _)| r.y < list_top + 4)
            .copied()
            .collect();
        assert_eq!(
            top_rects.len(),
            3,
            "scrolling deep into Older must stack Pinned, Today, Yesterday at top"
        );

        // 3. Click the stacked "Today" header (2nd top row) -> jumps straight back to Today!
        let (today_rect, target_line, _) = top_rects[1];
        assert_eq!(target_line, today_start);
        app.update(Action::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: today_rect.x + 2,
            row: today_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.list_scroll_lines, today_start);

        // Re-render: Today popped out of top stack (only Pinned remains on top), bottom stack shows off-screen lower sections
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let top_after: Vec<_> = app
            .hits
            .sticky_anchor_rects
            .iter()
            .filter(|(r, _, _)| r.y < list_top + 4)
            .copied()
            .collect();
        assert_eq!(
            top_after.len(),
            1,
            "after jumping to Today, only Pinned should remain docked at top"
        );
    }

    #[test]
    fn workspace_reloaded_refreshes_cached_open_pane_and_updates_your_prompts_hud() {
        let mut ws = data::WorkspaceData::default();
        let key = "antigravity:f938d3fc-test".to_string();
        let initial_session = data::SessionItem {
            key: key.clone(),
            runtime: "antigravity".into(),
            id: "f938d3fc-test".into(),
            path: "/tmp/nonexistent-antigravity-transcript.jsonl".into(),
            cwd: "/Users/dev/Corral".into(),
            project_label: "Corral".into(),
            title: "Corral Rust 回归测试计划".into(),
            mtime: 1_700_000_000.0,
            live: true,
            hosted_tmux_name: Some("corral-antigravity-test".into()),
            loop_count: Some(100),
            first_user_msg: "prompt 1".into(),
            last_user_msg: "小伙子挺聪明啊".into(),
            last_agent_msg: "reply 6".into(),
            status_tag: "running".into(),
            dot: data::AttentionDot::Working,
            needs_attention: true,
            delegated_run: None,
        };
        ws.sessions.insert(key.clone(), initial_session.clone());
        ws.order.push(key.clone());

        let initial_msgs: Vec<data::ConversationMessage> = (1..=6)
            .map(|i| data::ConversationMessage {
                role: "user".into(),
                text: format!("prompt {i}"),
                timestamp: Some(format!("13:0{i}")),
                ..Default::default()
            })
            .collect();
        let mut convs = HashMap::new();
        convs.insert(key.clone(), initial_msgs);

        let mut app = AppState::new(
            ws.clone(),
            Palette::light(),
            convs,
            None,
            0.0,
            HashMap::from([("antigravity".into(), true)]),
            false,
            false,
        );
        app.panes[0].hud_expanded = true;

        // Before update: Your prompts (6) renders 6 items, and no reload is queued when unchanged.
        assert!(
            app.initial_effects()
                .iter()
                .all(|e| !matches!(e, Effect::LoadConversation(_))),
            "unchanged preloaded conversation should not trigger redundant LoadConversation"
        );
        let backend = TestBackend::new(120, 30);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let before_text: String = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(before_text.contains("Your prompts (6)"));

        // WorkspaceReloaded arrives with newer mtime / loop_count / last_user_msg (prompts 7 & 8).
        let mut updated_ws = ws.clone();
        let updated_session = data::SessionItem {
            mtime: 1_700_001_000.0,
            loop_count: Some(335),
            last_user_msg: "然后tui和mac的会话列表".into(),
            ..initial_session
        };
        updated_ws
            .sessions
            .insert(key.clone(), updated_session.clone());
        let reload_effects = app.update(Action::WorkspaceReloaded(updated_ws));
        assert!(
            reload_effects
                .iter()
                .any(|e| matches!(e, Effect::LoadConversation(s) if s.key == key)),
            "WorkspaceReloaded must trigger LoadConversation when an open pane's session changed"
        );
        // Stale-while-revalidate: existing 6 prompts remain visible while reload is in flight.
        assert_eq!(app.conversations.get(&key).map(Vec::len), Some(6));

        // Background reload finishes with 8 prompts -> HUD updates immediately to Your prompts (8).
        let mut refreshed_msgs = app.conversations.get(&key).cloned().unwrap();
        refreshed_msgs.push(data::ConversationMessage {
            role: "user".into(),
            text: "这个地方制表每一列对齐".into(),
            timestamp: Some("13:34".into()),
            ..Default::default()
        });
        refreshed_msgs.push(data::ConversationMessage {
            role: "user".into(),
            text: "然后tui和mac的会话列表".into(),
            timestamp: Some("13:38".into()),
            ..Default::default()
        });
        let post_effects = app.update(Action::ConversationLoaded {
            key: key.clone(),
            messages: refreshed_msgs,
            stamp: SessionConvStamp::from_session(&updated_session),
            file_fp: 42,
        });
        assert!(
            !post_effects
                .iter()
                .any(|e| matches!(e, Effect::LoadConversation(_))),
            "ConversationLoaded with current stamp must not re-queue LoadConversation: {post_effects:?}"
        );
        assert_eq!(app.conv_generations.get(&key).copied(), Some(1));

        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let mut after_text = String::new();
        for y in 0..buf.area.height {
            let mut x = 0u16;
            while x < buf.area.width {
                let sym = buf[(x, y)].symbol();
                after_text.push_str(sym);
                let step = unicode_width::UnicodeWidthStr::width(sym).max(1) as u16;
                x = x.saturating_add(step);
            }
            after_text.push('\n');
        }
        assert!(
            after_text.contains("Your prompts (8)"),
            "HUD must update to Your prompts (8) after live reload"
        );
        assert!(
            after_text.contains("这个地方制表每一列对齐"),
            "missing prompt 7 in rendered HUD; buffer={after_text}"
        );
        assert!(
            after_text.contains("然后tui和mac的会话列表"),
            "missing prompt 8 in rendered HUD; buffer={after_text}"
        );
    }

    #[test]
    fn conversation_loaded_queues_followup_when_workspace_updated_mid_flight() {
        let mut ws = data::WorkspaceData::default();
        let key = "codex:midflight".to_string();
        let s1 = data::SessionItem {
            key: key.clone(),
            runtime: "codex".into(),
            id: "midflight".into(),
            path: "/tmp/midflight.jsonl".into(),
            cwd: "/tmp/proj".into(),
            project_label: "proj".into(),
            title: "Midflight".into(),
            mtime: 100.0,
            live: true,
            hosted_tmux_name: None,
            loop_count: Some(1),
            first_user_msg: "one".into(),
            last_user_msg: "one".into(),
            last_agent_msg: "r1".into(),
            status_tag: "running".into(),
            dot: data::AttentionDot::Working,
            needs_attention: true,
            delegated_run: None,
        };
        ws.sessions.insert(key.clone(), s1.clone());
        ws.order.push(key.clone());

        let mut app = AppState::new(
            ws.clone(),
            Palette::dark(),
            HashMap::new(),
            None,
            0.0,
            HashMap::from([("codex".into(), true)]),
            false,
            false,
        );
        let init_effects = app.initial_effects();
        assert!(init_effects
            .iter()
            .any(|e| matches!(e, Effect::LoadConversation(s) if s.key == key)));

        // While s1 load is in flight, WorkspaceReloaded delivers s2.
        let mut ws2 = ws.clone();
        let s2 = data::SessionItem {
            mtime: 200.0,
            loop_count: Some(2),
            last_user_msg: "two".into(),
            ..s1.clone()
        };
        ws2.sessions.insert(key.clone(), s2.clone());
        let mid_effects = app.update(Action::WorkspaceReloaded(ws2));
        assert!(
            mid_effects
                .iter()
                .all(|e| !matches!(e, Effect::LoadConversation(_))),
            "must not duplicate LoadConversation while one is already pending"
        );

        // When s1 finishes loading, AppState sees current stamp is s2 != s1 and queues a follow-up reload.
        let followup = app.update(Action::ConversationLoaded {
            key: key.clone(),
            messages: vec![data::ConversationMessage {
                role: "user".into(),
                text: "one".into(),
                timestamp: Some("10:00".into()),
                ..Default::default()
            }],
            stamp: SessionConvStamp::from_session(&s1),
            file_fp: 11,
        });
        assert!(
            followup
                .iter()
                .any(|e| matches!(e, Effect::LoadConversation(s) if s.key == key && s.loop_count == Some(2))),
            "stale in-flight ConversationLoaded must immediately queue a reload for the newer stamp"
        );

        // Transient empty read must not wipe existing cached messages.
        let _ = app.update(Action::ConversationLoaded {
            key: key.clone(),
            messages: Vec::new(),
            stamp: SessionConvStamp::from_session(&s2),
            file_fp: 12,
        });
        assert_eq!(
            app.conversations.get(&key).map(Vec::len),
            Some(1),
            "empty reload must preserve previously cached prompts"
        );
    }

    #[test]
    fn expanding_hud_emits_check_conversation_freshness_effect() {
        let mut ws = data::WorkspaceData::default();
        let key = "claude:hud-expand".to_string();
        ws.sessions.insert(
            key.clone(),
            data::SessionItem {
                key: key.clone(),
                runtime: "claude".into(),
                id: "hud-expand".into(),
                path: "/tmp/claude-hud.jsonl".into(),
                cwd: "/tmp/proj".into(),
                project_label: "proj".into(),
                title: "HUD expand".into(),
                mtime: 100.0,
                live: false,
                hosted_tmux_name: None,
                loop_count: Some(1),
                first_user_msg: "hi".into(),
                last_user_msg: "hi".into(),
                last_agent_msg: "hello".into(),
                status_tag: String::new(),
                dot: data::AttentionDot::None,
                needs_attention: false,
                delegated_run: None,
            },
        );
        ws.order.push(key.clone());
        let mut convs = HashMap::new();
        convs.insert(
            key.clone(),
            vec![data::ConversationMessage {
                role: "user".into(),
                text: "hi".into(),
                timestamp: Some("10:00".into()),
                ..Default::default()
            }],
        );
        let mut app = AppState::new(
            ws,
            Palette::dark(),
            convs,
            None,
            0.0,
            HashMap::from([("claude".into(), true)]),
            false,
            false,
        );
        app.panes[0].hud_expanded = false;
        // Ctrl+G is permanently removed (owner ruling 2026-12-08)
        let eff_g = app.update(Action::Key(KeyEvent::new(
            KeyCode::Char('g'),
            KeyModifiers::CONTROL,
        )));
        assert!(!app.panes[0].hud_expanded, "Ctrl+G must not expand HUD");
        assert!(
            !eff_g
                .iter()
                .any(|e| matches!(e, Effect::CheckConversationFreshness)),
            "Ctrl+G must not trigger HUD freshness check"
        );

        // Clicking the HUD header expands HUD and checks backing-file freshness immediately
        let backend = TestBackend::new(120, 30);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let hdr = app
            .hits
            .hud_rects
            .first()
            .expect("HUD header rect should be rendered")
            .0;
        let eff = app.update(Action::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hdr.x + 1,
            row: hdr.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(app.panes[0].hud_expanded);
        assert!(
            eff.iter()
                .any(|e| matches!(e, Effect::CheckConversationFreshness)),
            "Clicking HUD header to expand should check backing-file freshness immediately"
        );
    }

    #[test]
    fn conversation_file_fingerprint_tracks_dedicated_and_companion_files_but_skips_opencode() {
        let base =
            std::env::temp_dir().join(format!("corral-tui-conv-fp-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let logs = base
            .join("brain")
            .join("cid-123")
            .join(".system_generated")
            .join("logs");
        let conv_dir = base.join("conversations");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::create_dir_all(&conv_dir).unwrap();
        let transcript = logs.join("transcript_full.jsonl");
        let companion = conv_dir.join("cid-123.db");
        std::fs::write(&transcript, "{\"role\":\"user\",\"text\":\"a\"}\n").unwrap();

        let make_item = |rt: &str, path: &std::path::Path| data::SessionItem {
            key: format!("{rt}:cid-123"),
            runtime: rt.into(),
            id: "cid-123".into(),
            path: path.to_string_lossy().into_owned(),
            cwd: "/tmp".into(),
            project_label: "tmp".into(),
            title: "t".into(),
            mtime: 1.0,
            live: true,
            hosted_tmux_name: None,
            loop_count: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            status_tag: String::new(),
            dot: data::AttentionDot::None,
            needs_attention: false,
            delegated_run: None,
        };

        let ag = make_item("antigravity", &transcript);
        let fp1 = data::conversation_file_fingerprint(&ag);
        assert_ne!(fp1, 0);

        // Appending a new prompt to transcript_full.jsonl changes the fingerprint.
        std::fs::write(
            &transcript,
            "{\"role\":\"user\",\"text\":\"a\"}\n{\"role\":\"user\",\"text\":\"b\"}\n",
        )
        .unwrap();
        let fp2 = data::conversation_file_fingerprint(&ag);
        assert_ne!(fp2, fp1);

        // Writing Antigravity's companion DB also changes the fingerprint.
        std::fs::write(&companion, b"sqlite-companion-bytes").unwrap();
        let fp3 = data::conversation_file_fingerprint(&ag);
        assert_ne!(fp3, fp2);

        // Shared-DB OpenCode must return 0 so other sessions writing opencode.db do not thrash it.
        let oc = make_item("opencode", &transcript);
        assert_eq!(data::conversation_file_fingerprint(&oc), 0);

        let _ = std::fs::remove_dir_all(&base);
    }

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
            full.contains("Chat") && full.contains("TUI"),
            "footer should display Chat/TUI view toggle"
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

        // Clicking the toast body emits UpgradeAndRestart with canonical "brew" channel.
        let upgrade_eff = app.update(Action::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: toast_r.x + 1,
            row: toast_r.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(upgrade_eff.iter().any(|e| matches!(
            e,
            Effect::UpgradeAndRestart { version, channel }
                if version == "9.9.9" && channel == "brew"
        )));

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
        assert!(upgrade_eff2.iter().any(|e| matches!(
            e,
            Effect::UpgradeAndRestart { version, channel }
                if version == "9.9.10" && channel == "script"
        )));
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

        // Ghost staging member must NOT appear; Show 2 more row must exist for grp_corral
        assert!(
            !app.rows.iter().any(
                |r| matches!(r, SidebarRow::SessionCard { session_key, .. } if session_key == "codex:deleted-ghost-session")
            ),
            "staging_new must never synthesize absent fallback sessions"
        );
        let show_more_idx = app
            .rows
            .iter()
            .position(|r| {
                matches!(
                    r,
                    SidebarRow::SmartShowMore {
                        hidden_count: 2,
                        expanded: false,
                        ..
                    }
                )
            })
            .expect("expected SmartShowMore(2) row for 5-member group");

        // Render and verify SmartShowMore expands on Space, breathing spacers exist,
        // and every smart group header renders with green (`pal.primary`) foreground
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
                    let title_cell = term.backend().buffer().cell((rect.x + 3, rect.y)).unwrap();
                    assert_eq!(
                        title_cell.fg, app.palette.primary,
                        "smart section header title must use green primary color"
                    );
                    for x in rect.x..rect.x + rect.width {
                        let sym = term.backend().buffer().cell((x, rect.y)).unwrap().symbol();
                        assert_ne!(
                            sym, "─",
                            "smart section header row should not draw inline leader dashes"
                        );
                    }
                }
                Some(SidebarRow::Divider) => {
                    for x in rect.x..rect.x + rect.width {
                        let cell = term.backend().buffer().cell((x, rect.y)).unwrap();
                        assert_eq!(
                            cell.symbol(),
                            "─",
                            "smart group divider row must span the full sidebar width"
                        );
                        assert_eq!(cell.fg, app.palette.time_tiers[2]);
                    }
                }
                _ => {}
            }
        }
        app.selected_row = show_more_idx;
        app.base_focus = BaseFocus::Sidebar;
        app.update(Action::Key(KeyEvent::new(
            KeyCode::Char(' '),
            KeyModifiers::NONE,
        )));
        assert!(app
            .rows
            .iter()
            .any(|r| matches!(r, SidebarRow::SmartShowMore { expanded: true, .. })));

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

        // Optimistic staging section should be first
        assert!(matches!(
            app.rows.first(),
            Some(SidebarRow::SmartSectionHeader {
                is_staging: true,
                collapsed: false,
                ..
            })
        ));
        // Among the 5 domain groups, first 4 expanded and 5th collapsed by default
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
        assert_eq!(domain_headers, vec![false, false, false, false, true]);
    }

    #[test]
    fn smartlist_layout_db_persists_enabled_flag() {
        let dir =
            std::env::temp_dir().join(format!("corral-tui-smartlist-db-{}", std::process::id()));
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
    fn smartlist_collapsed_header_renders_dominant_status_dot_and_hides_when_expanded() {
        use crate::app::state::SidebarRow;
        use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};

        let mut app = make_demo_app();
        app.is_demo = false;
        app.smart_available = true;
        app.smart_enabled = true;
        let now = data::now_epoch();
        // Ensure at least 8 distinct sessions so every smart group has non-overlapping members.
        while app.data.order.len() < 8 {
            let idx = app.data.order.len();
            let mut s = app.data.sessions.get(&app.data.order[0]).unwrap().clone();
            s.key = format!("codex:rollup-{idx}");
            s.title = format!("Rollup Session {idx}");
            s.dot = data::AttentionDot::None;
            app.data.order.push(s.key.clone());
            app.data.sessions.insert(s.key.clone(), s);
        }
        let keys: Vec<String> = app.data.order.iter().take(8).cloned().collect();
        app.data.sessions.get_mut(&keys[0]).unwrap().dot = data::AttentionDot::Working;
        app.data.sessions.get_mut(&keys[1]).unwrap().dot = data::AttentionDot::Waiting;
        app.data.sessions.get_mut(&keys[2]).unwrap().dot = data::AttentionDot::Unread;
        app.data.sessions.get_mut(&keys[3]).unwrap().dot = data::AttentionDot::Working;
        app.data.sessions.get_mut(&keys[4]).unwrap().dot = data::AttentionDot::Waiting;
        app.data.sessions.get_mut(&keys[5]).unwrap().dot = data::AttentionDot::None;
        app.data.sessions.get_mut(&keys[6]).unwrap().dot = data::AttentionDot::Working;
        app.data.sessions.get_mut(&keys[7]).unwrap().dot = data::AttentionDot::None;

        let mk = |idx: usize| SmartListMember {
            key: keys[idx].clone(),
            ref_id: keys[idx].clone(),
            title: format!("Title {idx}"),
            runtime: "codex".into(),
            mtime: now - (idx as f64) * 5.0,
            effective_active_at: now - (idx as f64) * 5.0,
            live: true,
            attention_kind: "none".into(),
            project: "Corral".into(),
        };
        let snapshot = SmartListSnapshot {
            schema_version: 1,
            revision: 9,
            generated_at: now,
            session_ttl_seconds: 129600.0,
            staging_new: vec![],
            pinned_active: vec![],
            groups: vec![
                SmartListGroup {
                    id: "grp_red".into(),
                    name: "Red Group".into(),
                    desc: String::new(),
                    last_active_at: now,
                    session_count: 3,
                    sessions: vec![mk(0), mk(1), mk(2)], // green + yellow + red -> red
                    ..Default::default()
                },
                SmartListGroup {
                    id: "grp_yellow".into(),
                    name: "Yellow Group".into(),
                    desc: String::new(),
                    last_active_at: now - 10.0,
                    session_count: 2,
                    sessions: vec![mk(3), mk(4)], // green + yellow -> yellow
                    ..Default::default()
                },
                SmartListGroup {
                    id: "grp_green".into(),
                    name: "Green Group".into(),
                    desc: String::new(),
                    last_active_at: now - 20.0,
                    session_count: 2,
                    sessions: vec![mk(5), mk(6)], // none + green -> green
                    ..Default::default()
                },
                SmartListGroup {
                    id: "grp_plain".into(),
                    name: "Plain Group".into(),
                    desc: String::new(),
                    last_active_at: now - 30.0,
                    session_count: 1,
                    sessions: vec![mk(7)], // none -> none
                    ..Default::default()
                },
            ],
            fallback_recent: vec![],
            failure_state: None,
        };
        app.update(Action::SmartListSnapshot {
            snapshot,
            refreshing: false,
        });

        // All 4 groups default expanded -> every header must hide its rollup dot.
        for row in &app.rows {
            if let SidebarRow::SmartSectionHeader { status_dot, .. } = row {
                assert_eq!(
                    *status_dot,
                    data::AttentionDot::None,
                    "expanded smart group header must not display a rollup dot"
                );
            }
        }

        // Collapse all 4 groups and verify exact precedence (red > yellow > green > none) + rendered buffer.
        for id in [
            "smart.group.grp_red",
            "smart.group.grp_yellow",
            "smart.group.grp_green",
            "smart.group.grp_plain",
        ] {
            app.smart_section_collapsed.insert(id.to_string(), true);
        }
        app.rebuild_rows(None);

        let expected = [
            (
                "smart.group.grp_red",
                data::AttentionDot::Unread,
                Some(app.palette.error),
            ),
            (
                "smart.group.grp_yellow",
                data::AttentionDot::Waiting,
                Some(app.palette.warning),
            ),
            (
                "smart.group.grp_green",
                data::AttentionDot::Working,
                Some(app.palette.success),
            ),
            ("smart.group.grp_plain", data::AttentionDot::None, None),
        ];

        let backend = ratatui::backend::TestBackend::new(120, 40);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();

        for (sec_id, exp_dot, exp_color) in expected {
            let row_idx = app
                .rows
                .iter()
                .position(|r| matches!(r, SidebarRow::SmartSectionHeader { section_id, .. } if section_id == sec_id))
                .unwrap_or_else(|| panic!("missing header for {sec_id}"));
            match &app.rows[row_idx] {
                SidebarRow::SmartSectionHeader {
                    status_dot,
                    collapsed,
                    ..
                } => {
                    assert!(*collapsed);
                    assert_eq!(*status_dot, exp_dot, "wrong rollup dot for {sec_id}");
                }
                _ => unreachable!(),
            }
            let &(rect, _) = app
                .hits
                .list_row_rects
                .iter()
                .find(|&&(_, idx)| idx == row_idx)
                .unwrap_or_else(|| panic!("missing rendered rect for {sec_id}"));
            let buf = term.backend().buffer();
            let mut found_dot_color = None;
            for x in rect.x..(rect.x + rect.width) {
                let cell = buf.cell((x, rect.y)).unwrap();
                if cell.symbol() == "●" {
                    found_dot_color = Some(cell.fg);
                    break;
                }
            }
            assert_eq!(
                found_dot_color, exp_color,
                "rendered header dot color mismatch for {sec_id}"
            );
        }
    }

    #[test]
    fn smartlist_sticky_dock_renders_rollup_dot_for_offscreen_expanded_group() {
        use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};

        let mut app = make_demo_app();
        app.is_demo = false;
        app.smart_available = true;
        app.smart_enabled = true;
        let now = data::now_epoch();
        while app.data.order.len() < 8 {
            let idx = app.data.order.len();
            let mut s = app.data.sessions.get(&app.data.order[0]).unwrap().clone();
            s.key = format!("codex:sticky-{idx}");
            s.title = format!("Sticky Session {idx}");
            s.dot = data::AttentionDot::None;
            app.data.order.push(s.key.clone());
            app.data.sessions.insert(s.key.clone(), s);
        }
        let keys: Vec<String> = app.data.order.iter().take(8).cloned().collect();
        for k in &keys {
            app.data.sessions.get_mut(k).unwrap().dot = data::AttentionDot::None;
        }
        // Put a red unread dot in the last group, which will be docked at the bottom in a short viewport.
        app.data.sessions.get_mut(&keys[7]).unwrap().dot = data::AttentionDot::Unread;

        let mk = |idx: usize| SmartListMember {
            key: keys[idx].clone(),
            ref_id: keys[idx].clone(),
            title: format!("Title {idx}"),
            runtime: "codex".into(),
            mtime: now - (idx as f64) * 5.0,
            effective_active_at: now - (idx as f64) * 5.0,
            live: true,
            attention_kind: "none".into(),
            project: "Corral".into(),
        };
        let snapshot = SmartListSnapshot {
            schema_version: 1,
            revision: 10,
            generated_at: now,
            session_ttl_seconds: 129600.0,
            staging_new: vec![],
            pinned_active: vec![],
            groups: vec![
                SmartListGroup {
                    id: "grp_top1".into(),
                    name: "Top One".into(),
                    desc: String::new(),
                    last_active_at: now,
                    session_count: 3,
                    sessions: vec![mk(0), mk(1), mk(2)],
                    ..Default::default()
                },
                SmartListGroup {
                    id: "grp_top2".into(),
                    name: "Top Two".into(),
                    desc: String::new(),
                    last_active_at: now - 10.0,
                    session_count: 3,
                    sessions: vec![mk(3), mk(4), mk(5)],
                    ..Default::default()
                },
                SmartListGroup {
                    id: "grp_bottom_red".into(),
                    name: "Bottom Red".into(),
                    desc: String::new(),
                    last_active_at: now - 20.0,
                    session_count: 2,
                    sessions: vec![mk(6), mk(7)],
                    ..Default::default()
                },
            ],
            fallback_recent: vec![],
            failure_state: None,
        };
        app.update(Action::SmartListSnapshot {
            snapshot,
            refreshing: false,
        });

        // Short height (20 rows) forces grp_bottom_red (expanded!) into the bottom sticky dock.
        let backend = ratatui::backend::TestBackend::new(100, 20);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();

        let bottom_anchor = app
            .hits
            .sticky_anchor_rects
            .iter()
            .find(|(_, _, first_row)| {
                matches!(
                    app.rows.get(*first_row),
                    Some(crate::app::state::SidebarRow::SmartSectionHeader { section_id, .. })
                        if section_id == "smart.group.grp_bottom_red"
                )
            })
            .expect("expected grp_bottom_red to be stacked in bottom sticky dock");
        let (rect, _, _) = *bottom_anchor;
        let buf = term.backend().buffer();
        let mut found_dot_color = None;
        for x in rect.x..(rect.x + rect.width) {
            let cell = buf.cell((x, rect.y)).unwrap();
            if cell.symbol() == "●" {
                found_dot_color = Some(cell.fg);
                break;
            }
        }
        assert_eq!(
            found_dot_color,
            Some(app.palette.error),
            "bottom-docked stacked smart header must render its red rollup dot even when logically expanded"
        );
        assert_eq!(
            buf.cell((rect.x + 1, rect.y)).unwrap().symbol(),
            "▼",
            "expanded bottom-docked sticky header must render a left-aligned ▼ triangle"
        );
        let bottom_row_text: String = (rect.x..(rect.x + rect.width))
            .map(|x| buf.cell((x, rect.y)).unwrap().symbol())
            .collect();
        assert!(
            bottom_row_text.starts_with(" ▼ Bottom Red") && !bottom_row_text.contains('─'),
            "expanded bottom sticky header must be left-aligned with ▼ and no centering rules, got: {bottom_row_text:?}"
        );
        assert!(
            bottom_row_text.trim_end().ends_with("● 2"),
            "bottom sticky header must keep rollup dot + count on the right, got: {bottom_row_text:?}"
        );

        // Collapsing grp_bottom_red flips its sticky dock indicator to ▶ while preserving the dot.
        app.smart_section_collapsed
            .insert("smart.group.grp_bottom_red".into(), true);
        app.rebuild_rows(None);
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let collapsed_bottom_anchor = app
            .hits
            .sticky_anchor_rects
            .iter()
            .find(|(_, _, first_row)| {
                matches!(
                    app.rows.get(*first_row),
                    Some(crate::app::state::SidebarRow::SmartSectionHeader { section_id, .. })
                        if section_id == "smart.group.grp_bottom_red"
                )
            })
            .expect("expected collapsed grp_bottom_red to remain stacked in bottom sticky dock");
        let (collapsed_rect, _, _) = *collapsed_bottom_anchor;
        let collapsed_buf = term.backend().buffer();
        let collapsed_row_text: String = (collapsed_rect.x
            ..(collapsed_rect.x + collapsed_rect.width))
            .map(|x| collapsed_buf.cell((x, collapsed_rect.y)).unwrap().symbol())
            .collect();
        assert!(
            collapsed_row_text.starts_with(" ▶ Bottom Red") && !collapsed_row_text.contains('─'),
            "collapsed bottom sticky header must render left-aligned ▶, got: {collapsed_row_text:?}"
        );
        assert!(
            collapsed_row_text.trim_end().ends_with("● 2"),
            "collapsed bottom sticky header must keep rollup dot + count on the right, got: {collapsed_row_text:?}"
        );

        // Restore expanded state and scroll down so grp_top1 docks at the top with ▼ + count.
        app.smart_section_collapsed
            .insert("smart.group.grp_bottom_red".into(), false);
        app.rebuild_rows(None);
        app.list_scroll_lines = app.section_anchors[2].start_line;
        app.scroll_to_selected = false;
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let top_anchor = app
            .hits
            .sticky_anchor_rects
            .iter()
            .find(|(_, _, first_row)| {
                matches!(
                    app.rows.get(*first_row),
                    Some(crate::app::state::SidebarRow::SmartSectionHeader { section_id, .. })
                        if section_id == "smart.group.grp_top1"
                )
            })
            .expect("expected grp_top1 to be stacked in top sticky dock");
        let (top_rect, _, _) = *top_anchor;
        let top_buf = term.backend().buffer();
        let top_row_text: String = (top_rect.x..(top_rect.x + top_rect.width))
            .map(|x| top_buf.cell((x, top_rect.y)).unwrap().symbol())
            .collect();
        assert!(
            top_row_text.starts_with(" ▼ Top One") && !top_row_text.contains('─'),
            "expanded top sticky header must be left-aligned with ▼ triangle and no centering rules, got: {top_row_text:?}"
        );
        assert!(
            top_row_text.trim_end().ends_with(" 3"),
            "top sticky header must show group count on the right, got: {top_row_text:?}"
        );
    }

    #[test]
    fn smartlist_stable_order_prevents_live_group_jumping_and_disables_pin() {
        use crate::app::state::SidebarRow;
        use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};

        let mut app = make_demo_app();
        app.is_demo = false;
        app.read_only = false;
        app.smart_available = true;
        app.smart_enabled = true;
        let now = data::now_epoch();
        let keys: Vec<String> = app.data.order.iter().take(3).cloned().collect();
        assert!(keys.len() >= 3);
        app.data.sessions.get_mut(&keys[0]).unwrap().mtime = now - 10.0;
        app.data.sessions.get_mut(&keys[1]).unwrap().mtime = now - 100.0;

        let mk = |k: &str, t: f64| SmartListMember {
            key: k.to_string(),
            ref_id: k.to_string(),
            title: format!("Title {k}"),
            runtime: "codex".into(),
            mtime: t,
            effective_active_at: t,
            live: true,
            attention_kind: "none".into(),
            project: "Corral".into(),
        };
        let snap1 = SmartListSnapshot {
            schema_version: 1,
            revision: 1,
            generated_at: now,
            session_ttl_seconds: 129600.0,
            staging_new: vec![],
            pinned_active: vec![],
            groups: vec![
                SmartListGroup {
                    id: "g1".into(),
                    name: "First".into(),
                    desc: String::new(),
                    last_active_at: now - 10.0,
                    session_count: 1,
                    sessions: vec![mk(&keys[0], now - 10.0)],
                    ..Default::default()
                },
                SmartListGroup {
                    id: "g2".into(),
                    name: "Second".into(),
                    desc: String::new(),
                    last_active_at: now - 100.0,
                    session_count: 1,
                    sessions: vec![mk(&keys[1], now - 100.0)],
                    ..Default::default()
                },
            ],
            fallback_recent: vec![],
            failure_state: None,
        };
        app.update(Action::SmartListSnapshot {
            snapshot: snap1,
            refreshing: false,
        });

        let header_ids = |app: &AppState| -> Vec<String> {
            app.rows
                .iter()
                .filter_map(|r| match r {
                    SidebarRow::SmartSectionHeader { section_id, .. } => Some(section_id.clone()),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(header_ids(&app), vec!["smart.group.g1", "smart.group.g2"]);

        // Live mtime tick makes g2 much newer than g1 -> groups MUST NOT jump!
        app.data.sessions.get_mut(&keys[1]).unwrap().mtime = now + 50.0;
        app.rebuild_rows(None);
        assert_eq!(header_ids(&app), vec!["smart.group.g1", "smart.group.g2"]);

        // Pin shortcut (^P) must be a no-op while Smart List mode is active.
        let pin_effects = app.update(Action::Key(KeyEvent::new(
            KeyCode::Char('p'),
            KeyModifiers::CONTROL,
        )));
        assert!(
            !pin_effects
                .iter()
                .any(|e| matches!(e, Effect::TogglePinSession(_) | Effect::TogglePinGroup(_))),
            "pinning must be disabled in Smart List mode"
        );
    }

    #[test]
    fn pointer_shape_covers_all_main_surfaces_and_never_ibeam() {
        let mut app = make_demo_app();
        let backend = TestBackend::new(140, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                ui::render(f, &mut app);
            })
            .unwrap();

        let center = |r: ratatui::layout::Rect| (r.x + r.width / 2, r.y + r.height / 2);

        // Resizer strip -> EwResize
        assert!(app.hits.resizer_rect.width > 0);
        let (rx, ry) = center(app.hits.resizer_rect);
        assert_eq!(resolve_pointer_shape(&app, rx, ry), PointerShape::EwResize);

        // While dragging resizer, even coordinates over a pane stay EwResize; releasing restores Default.
        assert!(!app.hits.pane_rects.is_empty());
        let pane_rect = app.hits.pane_rects[0];
        let pane_body = (
            pane_rect.x + pane_rect.width / 2,
            pane_rect.y + pane_rect.height / 2,
        );
        app.dragging_resizer = true;
        assert_eq!(
            resolve_pointer_shape(&app, pane_body.0, pane_body.1),
            PointerShape::EwResize
        );
        app.dragging_resizer = false;
        assert_eq!(
            resolve_pointer_shape(&app, pane_body.0, pane_body.1),
            PointerShape::Default
        );

        // Primary clickable controls -> Pointer
        for (label, rect) in [
            ("new_session", app.hits.new_session_rect),
            ("sidebar_toggle", app.hits.sidebar_toggle_rect),
            ("agent_chip", app.hits.agent_chip_rect),
            ("project_chip", app.hits.project_chip_rect),
            ("focus_chip", app.hits.focus_chip_rect),
            ("footer_brand", app.hits.footer_brand_rect),
        ] {
            assert!(rect.width > 0 && rect.height > 0, "{label} rect empty");
            let (x, y) = center(rect);
            assert_eq!(
                resolve_pointer_shape(&app, x, y),
                PointerShape::Pointer,
                "{label} must show Pointer"
            );
        }
        assert!(!app.hits.topbar_runtime_rects.is_empty());
        for (r, rt) in &app.hits.topbar_runtime_rects {
            let (x, y) = center(*r);
            assert_eq!(
                resolve_pointer_shape(&app, x, y),
                PointerShape::Pointer,
                "topbar runtime {rt} must show Pointer"
            );
        }
        assert!(!app.hits.footer_item_rects.is_empty());
        for (r, _) in &app.hits.footer_item_rects {
            let (x, y) = center(*r);
            assert_eq!(resolve_pointer_shape(&app, x, y), PointerShape::Pointer);
        }
        assert!(!app.hits.pane_close_rects.is_empty());
        for (r, _) in &app.hits.pane_close_rects {
            let (x, y) = center(*r);
            assert_eq!(resolve_pointer_shape(&app, x, y), PointerShape::Pointer);
        }

        // Selectable sidebar rows -> Pointer; non-selectable separators/spacers -> Default
        let mut saw_selectable = false;
        let mut saw_non_selectable = false;
        for (r, idx) in &app.hits.list_row_rects {
            if r.width == 0 || r.height == 0 {
                continue;
            }
            let (x, y) = center(*r);
            if app.rows[*idx].is_selectable() {
                saw_selectable = true;
                assert_eq!(resolve_pointer_shape(&app, x, y), PointerShape::Pointer);
            } else {
                saw_non_selectable = true;
                assert_eq!(resolve_pointer_shape(&app, x, y), PointerShape::Default);
            }
        }
        assert!(saw_selectable, "demo must have selectable sidebar rows");
        assert!(
            saw_non_selectable,
            "demo must have non-selectable separators"
        );

        // Filter input: text area is Default (never I-beam), clear `×` zone is Pointer only when query non-empty.
        let fr = app.hits.filter_input_rect;
        assert!(fr.width >= 6);
        let clear_x = fr.x + fr.width - 1;
        assert_eq!(
            resolve_pointer_shape(&app, fr.x + 1, fr.y),
            PointerShape::Default
        );
        assert_eq!(
            resolve_pointer_shape(&app, clear_x, fr.y),
            PointerShape::Default
        );
        app.filter_query = "abc".into();
        assert_eq!(
            resolve_pointer_shape(&app, fr.x + 1, fr.y),
            PointerShape::Default
        );
        assert_eq!(
            resolve_pointer_shape(&app, clear_x, fr.y),
            PointerShape::Pointer
        );
        app.filter_query.clear();

        // HUD prompt / latest / sticky anchor / update toast hit regions
        app.hits
            .hud_prompt_rects
            .push((ratatui::layout::Rect::new(60, 5, 10, 1), 0, 0));
        assert_eq!(resolve_pointer_shape(&app, 62, 5), PointerShape::Pointer);
        app.hits
            .hud_latest_rects
            .push((ratatui::layout::Rect::new(72, 5, 8, 1), 0));
        assert_eq!(resolve_pointer_shape(&app, 74, 5), PointerShape::Pointer);
        app.hits
            .sticky_anchor_rects
            .push((ratatui::layout::Rect::new(2, 12, 10, 1), 0, 0));
        assert_eq!(resolve_pointer_shape(&app, 4, 12), PointerShape::Pointer);

        // Update toast respects visibility (`!update_dismissed && update_offer.is_some()`)
        app.hits.update_toast_rect = ratatui::layout::Rect::new(90, 20, 24, 3);
        app.hits.update_toast_close_rect = ratatui::layout::Rect::new(112, 20, 2, 1);
        app.update_offer = None;
        assert_eq!(resolve_pointer_shape(&app, 95, 21), PointerShape::Default);
        assert_eq!(resolve_pointer_shape(&app, 112, 20), PointerShape::Default);
        app.update_offer = Some(crate::infra::updater::UpdateOffer {
            latest: "1.1.0".into(),
            channel: "source".into(),
            ready: true,
        });
        app.update_dismissed = false;
        assert_eq!(resolve_pointer_shape(&app, 95, 21), PointerShape::Pointer);
        assert_eq!(resolve_pointer_shape(&app, 112, 20), PointerShape::Pointer);
        app.update_dismissed = true;
        assert_eq!(resolve_pointer_shape(&app, 95, 21), PointerShape::Default);
        assert_eq!(resolve_pointer_shape(&app, 112, 20), PointerShape::Default);
    }

    #[test]
    fn pointer_shape_isolates_open_modals_from_background_widgets() {
        let mut app = make_demo_app();
        let backend = TestBackend::new(140, 40);
        let mut terminal = Terminal::new(backend).unwrap();

        // Open Actions modal and render.
        app.open_actions_modal();
        terminal
            .draw(|f| {
                ui::render(f, &mut app);
            })
            .unwrap();

        let center = |r: ratatui::layout::Rect| (r.x + r.width / 2, r.y + r.height / 2);

        // Modal items & modal footer shortcuts -> Pointer.
        assert!(!app.hits.modal_item_rects.is_empty());
        for (r, _) in &app.hits.modal_item_rects {
            let (x, y) = center(*r);
            assert_eq!(resolve_pointer_shape(&app, x, y), PointerShape::Pointer);
        }
        for (r, _) in &app.hits.footer_item_rects {
            let (x, y) = center(*r);
            assert_eq!(resolve_pointer_shape(&app, x, y), PointerShape::Pointer);
        }

        // Background widgets behind the modal (resizer, new_session button, topbar) MUST be Default.
        let (rx, ry) = center(app.hits.resizer_rect);
        if !app
            .hits
            .modal_item_rects
            .iter()
            .any(|(r, _)| hit(*r, rx, ry))
        {
            assert_eq!(
                resolve_pointer_shape(&app, rx, ry),
                PointerShape::Default,
                "resizer must not bleed EwResize through an open modal"
            );
        }
        let (nx, ny) = center(app.hits.new_session_rect);
        assert_eq!(
            resolve_pointer_shape(&app, nx, ny),
            PointerShape::Default,
            "sidebar controls must not bleed Pointer through an open modal"
        );

        // Open NewSession modal and verify its dedicated interactive hit rects -> Pointer.
        app.pop_modal();
        app.open_new_session_modal();
        terminal
            .draw(|f| {
                ui::render(f, &mut app);
            })
            .unwrap();
        assert!(
            !app.hits.ns_rt_rects.is_empty() || !app.hits.ns_proj_rects.is_empty(),
            "NewSession modal should populate interactive rects"
        );
        for (r, _) in &app.hits.ns_rt_rects {
            let (x, y) = center(*r);
            assert_eq!(resolve_pointer_shape(&app, x, y), PointerShape::Pointer);
        }
        if app.hits.ns_open_folder_rect.width > 0 {
            let (x, y) = center(app.hits.ns_open_folder_rect);
            assert_eq!(resolve_pointer_shape(&app, x, y), PointerShape::Pointer);
        }
    }

    #[test]
    fn normal_workspace_reload_preserves_first_seen_order_and_migrates_alias_in_place() {
        let mut app = make_demo_app();
        app.smart_enabled = false;
        app.rebuild_rows(None);
        assert!(app.data.order.len() >= 3);
        let k0 = app.data.order[0].clone();
        let k1 = app.data.order[1].clone();
        let k2 = app.data.order[2].clone();

        // Simulate a background reload where k2 jumps to the newest mtime and orders first on disk.
        let mut reloaded = app.data.clone();
        let top_mtime = reloaded.sessions.get(&k0).unwrap().mtime + 60.0;
        reloaded.sessions.get_mut(&k2).unwrap().mtime = top_mtime;
        reloaded.order.retain(|k| k != &k2);
        reloaded.order.insert(0, k2.clone());

        // Also inject a genuinely brand-new session that SHOULD insert at the top.
        let mut fresh = reloaded.sessions.get(&k0).unwrap().clone();
        fresh.key = "codex:brand-new-live".to_string();
        fresh.id = "brand-new-live".to_string();
        fresh.mtime = top_mtime + 10.0;
        reloaded.sessions.insert(fresh.key.clone(), fresh.clone());
        reloaded.order.insert(0, fresh.key.clone());

        app.update(Action::WorkspaceReloaded(reloaded));
        assert_eq!(
            app.data.order[0], fresh.key,
            "brand-new session must insert at top"
        );
        assert_eq!(
            app.data.order[1], k0,
            "existing session k0 must remain ahead of k1/k2 despite k2 mtime tick"
        );
        assert_eq!(app.data.order[2], k1);
        assert_eq!(app.data.order[3], k2);

        // Provisional -> canonical key migration inherits slot in place.
        app.migrate_stable_order_key(&k1, "codex:canonical-k1");
        assert_eq!(app.stable_session_order[2].0, "codex:canonical-k1");
    }

    #[test]
    fn smart_show_more_rolls_up_hidden_member_status_dot() {
        use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};
        let mut app = make_demo_app();
        app.is_demo = false;
        app.smart_available = true;
        app.smart_enabled = true;
        let keys: Vec<String> = app.data.order.iter().take(5).cloned().collect();
        let now = data::now_epoch();
        for (idx, k) in keys.iter().enumerate() {
            let s = app.data.sessions.get_mut(k).unwrap();
            s.mtime = now - (idx as f64) * 10.0;
            s.dot = if idx == 4 {
                data::AttentionDot::Waiting
            } else {
                data::AttentionDot::None
            };
        }
        let mk = |idx: usize| SmartListMember {
            key: keys[idx].clone(),
            ref_id: keys[idx].clone(),
            title: format!("S{idx}"),
            runtime: "codex".into(),
            mtime: now - (idx as f64) * 10.0,
            effective_active_at: now - (idx as f64) * 10.0,
            live: true,
            attention_kind: if idx == 4 { "waiting" } else { "none" }.into(),
            project: "Corral".into(),
        };
        app.update(Action::SmartListSnapshot {
            snapshot: SmartListSnapshot {
                schema_version: 1,
                revision: 1,
                generated_at: now,
                session_ttl_seconds: 129600.0,
                staging_new: vec![],
                pinned_active: vec![],
                groups: vec![SmartListGroup {
                    id: "grp_hidden".into(),
                    name: "Hidden Dot".into(),
                    desc: String::new(),
                    last_active_at: now,
                    session_count: 5,
                    sessions: (0..5).map(mk).collect(),
                    ..Default::default()
                }],
                fallback_recent: vec![],
                failure_state: None,
            },
            refreshing: false,
        });

        let show_more_dot = app.rows.iter().find_map(|r| match r {
            crate::app::state::SidebarRow::SmartShowMore {
                section_id,
                hidden_count,
                expanded,
                status_dot,
            } if section_id == "smart.group.grp_hidden" => {
                Some((*hidden_count, *expanded, *status_dot))
            }
            _ => None,
        });
        assert_eq!(
            show_more_dot,
            Some((2, false, data::AttentionDot::Waiting)),
            "collapsed SmartShowMore must roll up hidden member status dots without popping rows out"
        );
    }

    #[test]
    fn smart_group_with_dotted_session_stays_calmly_collapsed_beyond_top_four() {
        use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};

        let mut app = make_demo_app();
        app.is_demo = false;
        app.smart_available = true;
        app.smart_enabled = true;
        let now = data::now_epoch();
        let groups: Vec<SmartListGroup> = (0..6)
            .map(|idx| SmartListGroup {
                id: format!("grp_{idx}"),
                name: format!("Group {idx}"),
                desc: String::new(),
                last_active_at: now - (idx as f64) * 60.0,
                session_count: 1,
                sessions: vec![SmartListMember {
                    key: format!("codex:g{idx}"),
                    ref_id: format!("codex:g{idx}"),
                    title: format!("Session {idx}"),
                    runtime: "codex".into(),
                    mtime: now - (idx as f64) * 60.0,
                    effective_active_at: now - (idx as f64) * 60.0,
                    live: idx == 5,
                    attention_kind: if idx == 5 { "unread" } else { "none" }.into(),
                    project: "Corral".into(),
                }],
                ..Default::default()
            })
            .collect();

        app.update(Action::SmartListSnapshot {
            snapshot: SmartListSnapshot {
                schema_version: 1,
                revision: 1,
                generated_at: now,
                session_ttl_seconds: 129600.0,
                staging_new: vec![],
                pinned_active: vec![],
                groups,
                fallback_recent: vec![],
                failure_state: None,
            },
            refreshing: false,
        });

        let header_of = |id: &str| {
            app.rows.iter().find_map(|r| match r {
                crate::app::state::SidebarRow::SmartSectionHeader {
                    section_id,
                    collapsed,
                    status_dot,
                    ..
                } if section_id == id => Some((*collapsed, *status_dot)),
                _ => None,
            })
        };
        assert_eq!(
            header_of("smart.group.grp_3"),
            Some((false, data::AttentionDot::None))
        );
        assert_eq!(
            header_of("smart.group.grp_4"),
            Some((true, data::AttentionDot::None)),
            "5th undotted group defaults collapsed"
        );
        assert_eq!(
            header_of("smart.group.grp_5"),
            Some((true, data::AttentionDot::Unread)),
            "6th group with red unread dot stays calmly collapsed with rolled-up header dot (Mac parity)"
        );
    }

    #[test]
    fn smart_fallback_interleaves_by_recency_and_matches_apple_expansion_order() {
        use crate::app::state::SidebarRow;
        use crate::infra::smartlist::{SmartListGroup, SmartListMember, SmartListSnapshot};

        let now = data::now_epoch();
        let mk = |k: &str, t: f64, live: bool, attention: &str| SmartListMember {
            key: k.to_string(),
            ref_id: k.to_string(),
            title: format!("Session {k}"),
            runtime: "codex".into(),
            mtime: t,
            effective_active_at: t,
            live,
            attention_kind: attention.into(),
            project: "Corral".into(),
        };
        let mk_groups = |times: &[f64]| -> Vec<SmartListGroup> {
            times
                .iter()
                .enumerate()
                .map(|(idx, &t)| SmartListGroup {
                    id: format!("grp_{idx}"),
                    name: format!("Group {idx}"),
                    desc: String::new(),
                    last_active_at: t,
                    session_count: 1,
                    sessions: vec![mk(&format!("codex:g{idx}"), t, false, "none")],
                    ..Default::default()
                })
                .collect()
        };
        let headers = |app: &AppState| -> Vec<(String, bool)> {
            app.rows
                .iter()
                .filter_map(|r| match r {
                    SidebarRow::SmartSectionHeader {
                        section_id,
                        collapsed,
                        ..
                    } => Some((section_id.clone(), *collapsed)),
                    _ => None,
                })
                .collect()
        };

        // Case 1: Fresh Recent Other (newer than group 0 in host group_order) inserts at index 0
        // and defaults expanded, even when there are 5+ active smart groups (Mac/iOS parity).
        let mut app = make_demo_app();
        app.is_demo = false;
        app.data.order.clear();
        app.data.sessions.clear();
        app.smart_available = true;
        app.smart_enabled = true;
        let groups_case1 = mk_groups(&[
            now - 600.0,
            now - 500.0,
            now - 700.0,
            now - 400.0,
            now - 10.0,
            now - 900.0,
        ]);
        app.update(Action::SmartListSnapshot {
            snapshot: SmartListSnapshot {
                schema_version: 1,
                revision: 1,
                generated_at: now,
                session_ttl_seconds: 129600.0,
                staging_new: vec![],
                pinned_active: vec![],
                groups: groups_case1,
                fallback_recent: vec![mk("codex:fb_hot", now - 20.0, true, "working")],
                failure_state: None,
            },
            refreshing: false,
        });
        assert_eq!(
            headers(&app),
            vec![
                ("smart.fallback".into(), false),
                ("smart.group.grp_0".into(), false),
                ("smart.group.grp_1".into(), false),
                ("smart.group.grp_2".into(), false),
                ("smart.group.grp_3".into(), true),
                ("smart.group.grp_4".into(), true),
                ("smart.group.grp_5".into(), true),
            ],
            "Recent Other newer than the first group must interleave at index 0 and default expanded"
        );

        // Case 2: Middle interleaving (newer than grp_2..grp_4, older than grp_0..grp_1) places
        // Recent Other at index 2 (still within the top 4 expanded sections), and locks position
        // across subsequent snapshots until an explicit force refresh rebases order.
        let mut app_mid = make_demo_app();
        app_mid.is_demo = false;
        app_mid.data.order.clear();
        app_mid.data.sessions.clear();
        app_mid.smart_available = true;
        app_mid.smart_enabled = true;
        let groups_case2 = mk_groups(&[
            now - 10.0,
            now - 20.0,
            now - 300.0,
            now - 400.0,
            now - 500.0,
        ]);
        app_mid.update(Action::SmartListSnapshot {
            snapshot: SmartListSnapshot {
                schema_version: 1,
                revision: 1,
                generated_at: now,
                session_ttl_seconds: 129600.0,
                staging_new: vec![],
                pinned_active: vec![],
                groups: groups_case2.clone(),
                fallback_recent: vec![mk("codex:fb_mid", now - 100.0, true, "none")],
                failure_state: None,
            },
            refreshing: false,
        });
        assert_eq!(
            headers(&app_mid),
            vec![
                ("smart.group.grp_0".into(), false),
                ("smart.group.grp_1".into(), false),
                ("smart.fallback".into(), false),
                ("smart.group.grp_2".into(), false),
                ("smart.group.grp_3".into(), true),
                ("smart.group.grp_4".into(), true),
            ],
            "Recent Other between newer and older groups must interleave at index 2 and default expanded"
        );

        // Subsequent snapshot with newer mtime on fallback must NOT jump while locked.
        app_mid.update(Action::SmartListSnapshot {
            snapshot: SmartListSnapshot {
                schema_version: 1,
                revision: 2,
                generated_at: now + 5.0,
                session_ttl_seconds: 129600.0,
                staging_new: vec![],
                pinned_active: vec![],
                groups: groups_case2.clone(),
                fallback_recent: vec![mk("codex:fb_mid", now + 5.0, true, "working")],
                failure_state: None,
            },
            refreshing: false,
        });
        assert_eq!(
            headers(&app_mid)[2],
            ("smart.fallback".into(), false),
            "smart.fallback must stay spatially stable once seeded"
        );

        // Explicit force refresh clears order and rebases Recent Other to its new recency slot.
        let mut effects = Vec::new();
        app_mid.trigger_smart_refresh(true, &mut effects);
        app_mid.update(Action::SmartListSnapshot {
            snapshot: SmartListSnapshot {
                schema_version: 1,
                revision: 3,
                generated_at: now + 10.0,
                session_ttl_seconds: 129600.0,
                staging_new: vec![],
                pinned_active: vec![],
                groups: groups_case2,
                fallback_recent: vec![mk("codex:fb_mid", now + 10.0, true, "working")],
                failure_state: None,
            },
            refreshing: false,
        });
        assert_eq!(
            headers(&app_mid)[0],
            ("smart.fallback".into(), false),
            "force refresh rebase must interleave Recent Other at index 0 when it is freshest"
        );

        // Case 3: Oldest Recent Other appends at the tail (index 5 >= 4) and defaults collapsed.
        let mut app_tail = make_demo_app();
        app_tail.is_demo = false;
        app_tail.data.order.clear();
        app_tail.data.sessions.clear();
        app_tail.smart_available = true;
        app_tail.smart_enabled = true;
        app_tail.update(Action::SmartListSnapshot {
            snapshot: SmartListSnapshot {
                schema_version: 1,
                revision: 1,
                generated_at: now,
                session_ttl_seconds: 129600.0,
                staging_new: vec![],
                pinned_active: vec![],
                groups: mk_groups(&[now - 10.0, now - 20.0, now - 30.0, now - 40.0, now - 50.0]),
                fallback_recent: vec![mk("codex:fb_old", now - 900.0, false, "none")],
                failure_state: None,
            },
            refreshing: false,
        });
        assert_eq!(
            headers(&app_tail).last().cloned(),
            Some(("smart.fallback".into(), true)),
            "Recent Other older than all 5 groups must append at the tail and default collapsed"
        );
    }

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
        for _ in 0..5 {
            app.update(key(KeyCode::Down, KeyModifiers::NONE));
        }
        assert!(matches!(
            app.top_modal(),
            Some(Modal::Settings { cursor: 5 })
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
    }

    #[test]
    fn ftue_empty_layout_defaults_to_chat_and_hides_agent_activity() {
        let dir =
            std::env::temp_dir().join(format!("corral-tui-ftue-layout-{}", std::process::id()));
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
        let dir =
            std::env::temp_dir().join(format!("corral-tui-saved-layout-{}", std::process::id()));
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
    fn chat_model_control_never_uses_another_sessions_catalog_selection() {
        for runtime in ACTIVE_RUNTIMES {
            let mut app = make_demo_app();
            app.is_demo = false;
            app.lang = crate::core::i18n::UiLang::En;
            let key = format!("{runtime}:fresh");
            app.update(Action::HostedCreated {
                key: key.clone(),
                pending_key: None,
                tmux_name: format!("corral-{runtime}-fresh"),
                runtime: runtime.to_string(),
                cwd: "/tmp".into(),
                as_split: false,
            });
            app.panes[0].view_mode = data::PaneViewMode::Chat;
            let mut term = Terminal::new(TestBackend::new(128, 28)).unwrap();
            app.pending_session_models.clear();
            let effects = app.update(Action::RefreshSessionModels);
            assert!(effects.iter().any(|effect| matches!(effect, Effect::LoadSessionModel {key:k, allow_blocking:false,..} if k==&key)));
            assert!(app.update(Action::RefreshSessionModels).is_empty());
            let stale = std::time::Instant::now();
            app.model_reads
                .insert(key.clone(), stale + std::time::Duration::from_nanos(1));
            app.update(Action::SessionModelLoaded {
                started: stale,
                key: key.clone(),
                model: Some("stale".into()),
                effort: None,
                catalog: None,
            });
            assert!(app.pending_session_models.contains(&key));
            for (model, expected) in [
                (None, "Model"),
                (Some("gpt-5.4"), "GPT-5.4"),
                (None, "Model"),
            ] {
                app.update(Action::SessionModelLoaded {
                    started: std::time::Instant::now(),
                    key: key.clone(),
                    model: model.map(str::to_owned),
                    effort: None,
                    catalog: Some(
                        serde_json::json!({"current_model":"wrong-model","current_effort":"high"}),
                    ),
                });
                term.draw(|f| {
                    ui::render(f, &mut app);
                })
                .unwrap();
                let (badge, _) = app.hits.pane_model_rects[0];
                let text = test_rect_text(term.backend().buffer(), badge);
                assert!(
                    text.contains(expected) && !text.contains("High"),
                    "{runtime}: {text}"
                );
            }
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
        let bottom_row_text: String = (0..110).map(|x| buf[(x, 27)].symbol()).collect();
        // Bottom row of the pane is row 26 (row 27 is global status bar or bottom row)
        let mut pane_bar_text = String::new();
        for y in 24..28 {
            let row: String = (0..110).map(|x| buf[(x, y)].symbol()).collect();
            if row.contains('◇') {
                pane_bar_text = row;
                break;
            }
        }
        assert!(
            pane_bar_text.contains("◇") && pane_bar_text.contains("Opus 4.6") && pane_bar_text.contains("High"),
            "chat bottom row should render model & reasoning effort badge (found: {:?}, row27: {:?})",
            pane_bar_text,
            bottom_row_text
        );
        assert!(
            !app.hits.pane_model_rects.is_empty(),
            "model badge should register a clickable hit region"
        );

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
            all_text.contains("Model & Reasoning Effort") && all_text.contains("Reasoning:"),
            "ModelPicker modal should render title and reasoning effort selector"
        );

        // Move down to next model, press Right to change effort, press Enter to apply
        let _ = app.update(Action::Key(KeyEvent::new(
            KeyCode::Down,
            KeyModifiers::NONE,
        )));
        let _ = app.update(Action::Key(KeyEvent::new(
            KeyCode::Right,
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

    fn wheel_at(rect: ratatui::layout::Rect, up: bool) -> Action {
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
    fn chat_mode_streams_live_snapshot_tokens_and_reconciles_without_duplicates() {
        let mut app = make_demo_app();
        app.is_demo = false;
        let sk = "claude:demo-login".to_string();
        app.open_single_pane(&sk, false);
        app.panes[0].view_mode = data::PaneViewMode::Chat;
        app.panes[0].tmux_name = Some("corral-pi-stream-test".into());
        app.base_focus = crate::app::state::BaseFocus::Pane(0);

        // Type and send a prompt in Chat mode
        for ch in "Explain streaming".chars() {
            app.update(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let send_effects = app.update(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(send_effects
            .iter()
            .any(|e| matches!(e, Effect::SendChatMessage { .. })));
        assert_eq!(
            app.panes[0].chat_stream_anchor_prompt.as_deref(),
            Some("Explain streaming")
        );

        // First live snapshot arrives with partial tokens + Pi TUI chrome
        let snap1 = concat!(
            "Explain streaming\n",
            "\n",
            "Tokens appear live in",
            "\n",
            "────────────────────────────────────────\n",
            "❯ \n",
            "~/proj  ctx 12%  gpt-5.4 (high)\n",
        );
        app.update(Action::LiveSnapshot {
            tmux_name: "corral-pi-stream-test".into(),
            raw_ansi: snap1.into(),
            state: crate::infra::tmux::PaneState::default(),
            history_offset: 0,
            gen: 1,
        });
        assert_eq!(app.panes[0].chat_streaming_text, "Tokens appear live in");

        // Render to TestBackend and verify streamed text + cursor appear without TUI chrome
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
            screen1.contains("Tokens appear live in ▍"),
            "expected live streamed text with cursor in chat pane"
        );
        assert!(
            !screen1.contains("ctx 12%"),
            "TUI footer chrome must be stripped from chat stream"
        );

        // Second snapshot appends more tokens
        let snap2 = concat!(
            "Explain streaming\n",
            "\n",
            "Tokens appear live in Chat mode!\n",
            "────────────────────────────────────────\n",
            "❯ \n",
        );
        app.update(Action::LiveSnapshot {
            tmux_name: "corral-pi-stream-test".into(),
            raw_ansi: snap2.into(),
            state: crate::infra::tmux::PaneState::default(),
            history_offset: 0,
            gen: 2,
        });
        assert_eq!(
            app.panes[0].chat_streaming_text,
            "Tokens appear live in Chat mode!"
        );

        // Persisted ConversationLoaded arrives -> reconciles cleanly and clears streaming draft
        let mut final_msgs = app.conversations.get(&sk).cloned().unwrap_or_default();
        final_msgs.push(data::ConversationMessage::text_only(
            "user",
            "Explain streaming",
            Some("10:20".into()),
        ));
        final_msgs.push(data::ConversationMessage::text_only(
            "assistant",
            "Tokens appear live in Chat mode!",
            Some("10:20".into()),
        ));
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
            .collect();
        assert_eq!(
            screen2.matches("Tokens appear live in Chat mode!").count(),
            1,
            "persisted reply must appear exactly once with zero duplication"
        );
    }

    #[test]
    fn chat_mode_dedups_cjk_wrapped_and_stale_truncated_streaming_snapshot() {
        let mut app = make_demo_app();
        app.is_demo = false;
        let sk = "claude:demo-login".to_string();
        app.open_single_pane(&sk, false);
        app.panes[0].view_mode = data::PaneViewMode::Chat;
        app.panes[0].tmux_name = Some("corral-pi-cjk-dedup".into());
        if let Some(s) = app.data.sessions.get_mut(&sk) {
            s.live = true;
            s.hosted_tmux_name = Some("corral-pi-cjk-dedup".into());
            s.dot = data::AttentionDot::Working;
        }
        app.base_focus = crate::app::state::BaseFocus::Pane(0);

        for ch in "在吗".chars() {
            app.update(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.update(key(KeyCode::Enter, KeyModifiers::NONE));

        // Partial truncated streaming snapshot arrives first
        let partial_snap = concat!(
            "在吗\n",
            "⏺  在的，有什么需要帮忙的？直接说需求就行——排查问题、改代码、查数据、写文档\n",
            "────────────────────────────────────────\n",
            "❯ \n",
        );
        app.update(Action::LiveSnapshot {
            tmux_name: "corral-pi-cjk-dedup".into(),
            raw_ansi: partial_snap.into(),
            state: crate::infra::tmux::PaneState::default(),
            history_offset: 0,
            gen: 1,
        });
        assert_eq!(
            app.panes[0].chat_streaming_text,
            "在的，有什么需要帮忙的？直接说需求就行——排查问题、改代码、查数据、写文档"
        );

        // Complete persisted reply arrives
        let full_reply =
            "在的，有什么需要帮忙的？直接说需求就行——排查问题、改代码、查数据、写文档都可以。";
        let mut final_msgs = app.conversations.get(&sk).cloned().unwrap_or_default();
        final_msgs.push(data::ConversationMessage::text_only("user", "在吗", None));
        final_msgs.push(data::ConversationMessage::text_only(
            "assistant",
            full_reply,
            None,
        ));
        app.update(Action::ConversationLoaded {
            key: sk.clone(),
            messages: final_msgs,
            stamp: SessionConvStamp::default(),
            file_fp: 101,
        });
        assert!(app.panes[0].chat_streaming_text.is_empty());
        assert!(app.panes[0].chat_stream_anchor_prompt.is_none());

        // Even if a late wrapped LiveSnapshot arrives while s.dot was still Working,
        // it must recognize the reply is already persisted and NOT duplicate it.
        if let Some(s) = app.data.sessions.get_mut(&sk) {
            s.dot = data::AttentionDot::Working;
        }
        let wrapped_snap = concat!(
            "在吗\n",
            "⏺  在的，有什么需要帮忙的？直接说需求就行——排查问题、改代码、查数据、写文档\n",
            "   都可以。\n",
            "✻ Worked for 3s\n",
            "────────────────────────────────────────\n",
            "❯ \n",
        );
        app.update(Action::LiveSnapshot {
            tmux_name: "corral-pi-cjk-dedup".into(),
            raw_ansi: wrapped_snap.into(),
            state: crate::infra::tmux::PaneState::default(),
            history_offset: 0,
            gen: 2,
        });
        assert!(
            app.panes[0].chat_streaming_text.is_empty(),
            "late wrapped snapshot must not re-populate chat_streaming_text"
        );
        assert_eq!(
            app.data.sessions.get(&sk).map(|s| s.dot),
            Some(data::AttentionDot::None)
        );

        let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        let screen: String = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        let compact_screen: String = screen.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(
            compact_screen.matches("在的，有什么需要帮忙的？").count(),
            1,
            "agent reply must appear exactly once in Chat view"
        );
        let plain = app.panes[0].rendered_plain_lines.join("\n");
        assert_eq!(
            plain.matches("在的，有什么需要帮忙的？").count(),
            1,
            "rendered plain lines must contain the persisted reply exactly once"
        );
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
    fn pi_long_reply_streams_before_history_and_survives_tool_and_late_frames() {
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
                state: crate::infra::tmux::PaneState::default(),history_offset:0,gen,
            });
            term.draw(|f| {
                ui::render(f, app);
            })
            .unwrap();
            let buf = term.backend().buffer();
            if let Ok(dir) = std::env::var("CORRAL_CHAT_TEST_FRAMES") {
                std::fs::write(
                    format!("{dir}/essay-{gen}.svg"),
                    render_buffer_to_svg(buf, 144, 32, &app.palette),
                )
                .unwrap();
            }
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
        let first = format!(
            " {prompt}\n ∴ Thought for 4s\n\x1b[32m⏺\x1b[0m  雨后的花园\n\n   雨是在午后停的。"
        );
        assert!(snapshot(&mut app, 1, &first).contains("雨是在午后停的。"));
        let second = format!("{first}\n\n   屋檐下的水还连成一串，");
        assert!(snapshot(&mut app, 2, &second).contains("屋檐下的水"));
        let tail =
            "   雨是在午后停的。\n\n   屋檐下的水还连成一串，落在青石板上。\n\n   我推开了门。";
        let screen = snapshot(&mut app, 3, tail);
        assert!(screen.contains("雨后的花园") && screen.contains("我推开了门。"));
        let tool = format!("{tail}\n⏺ UnrecognizedPlugin\n   private payload\n  ⎿  secret output");
        let screen = snapshot(&mut app, 4, &tool);
        assert!(!screen.contains("private payload") && !screen.contains("secret output"));
        assert_eq!(app.conversations[sk].len(), 1);
        let reply = "# 雨后的花园\n\n雨是在午后停的。\n\n屋檐下的水还连成一串，落在青石板上。\n\n我推开了门。";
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
        let screen = snapshot(
            &mut app,
            5,
            &format!("{second}落在青石板上。\n\n   我推开了门。"),
        );
        assert_eq!(screen.matches("雨后的花园").count(), 1);
        assert!(app.panes[0].chat_streaming_text.is_empty());
    }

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
        let expected_bottom_y = content_rect.y + content_rect.height - 1;
        let buf = term.backend().buffer();
        let row_text = |y: u16| -> String {
            (content_rect.x..content_rect.x + content_rect.width)
                .map(|x| buf[(x, y)].symbol())
                .collect()
        };
        let bottom_row = row_text(expected_bottom_y);
        assert!(
            bottom_row.trim_end().ends_with("max effort)"),
            "{bottom_row:?}"
        );
        assert!(
            bottom_row.contains("Working... (8s · thinking with max effort)"),
            "expected working indicator pinned on bottom row {expected_bottom_y}, got: {bottom_row:?}"
        );
        for y in content_rect.y..expected_bottom_y {
            assert!(
                !row_text(y).contains("Working..."),
                "working indicator must not float on row {y} above bottom row {expected_bottom_y}"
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

        // While working, [■ Stop] must be visible
        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        assert!(
            !app.hits.chat_stop_rects.is_empty(),
            "Stop button must be visible while session is working"
        );

        // Turn completes via ConversationLoaded -> [■ Stop] must immediately hide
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

        // Now stream 30 new lines across two realistic viewport-sized tmux snapshots
        // -> latest streamed line must stay pinned at the bottom!
        app.panes[0].chat_stream_anchor_prompt = Some("Write 30 lines".into());
        let mut snap1 = String::from("Write 30 lines\n\n");
        for i in 1..=14 {
            snap1.push_str(&format!("Streamed line #{i:02}\n"));
        }
        snap1.push_str("────────────────────────────────────────\n❯ \n");
        app.update(Action::LiveSnapshot {
            tmux_name: "corral-pi-stick-test".into(),
            raw_ansi: snap1,
            state: crate::infra::tmux::PaneState::default(),
            history_offset: 0,
            gen: 1,
        });

        let mut snap2 = String::new();
        for i in 14..=30 {
            snap2.push_str(&format!("Streamed line #{i:02}\n"));
        }
        snap2.push_str("────────────────────────────────────────\n");
        app.update(Action::LiveSnapshot {
            tmux_name: "corral-pi-stick-test".into(),
            raw_ansi: snap2,
            state: crate::infra::tmux::PaneState::default(),
            history_offset: 0,
            gen: 2,
        });

        term.draw(|f| {
            ui::render(f, &mut app);
        })
        .unwrap();
        assert!(app.panes[0].detail_stick_bottom);
        let visible = app.panes[0].rendered_plain_lines.join("\n");
        assert!(
            visible.contains("Streamed line #30 ▍"),
            "latest streamed line must stay pinned at bottom of viewport; got:\n{visible}"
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
            !screen.contains("]  ×"),
            "bottom bar must not have double space between mode toggle and close button; got:\n{screen}"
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

        let mut compact_term = Terminal::new(TestBackend::new(120, 14)).unwrap();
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

        app.panes[0]
            .chat_optimistic_msgs
            .push(data::ConversationMessage::text_only("user", "hello", None));
        draw_art_present(&mut app, &mut term, false);
        app.panes[0].chat_optimistic_msgs.clear();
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

    fn test_draw(term: &mut Terminal<TestBackend>, app: &mut AppState) {
        term.draw(|f| {
            ui::render(f, app);
        })
        .unwrap();
    }

    fn test_mouse_action(kind: MouseEventKind, column: u16, row: u16) -> Action {
        Action::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn test_rects_overlap(a: ratatui::layout::Rect, b: ratatui::layout::Rect) -> bool {
        a.x < b.right() && b.x < a.right() && a.y < b.bottom() && b.y < a.bottom()
    }

    fn test_chat_column(width: usize) -> (usize, usize) {
        if width >= 100 {
            let col_w = 92;
            ((width - col_w) / 2, col_w)
        } else {
            let pad = usize::from(width >= 10);
            (pad, width.saturating_sub(pad * 2).max(12.min(width)))
        }
    }

    fn test_chat_lane_x(pane: ratatui::layout::Rect) -> u16 {
        let (pad, col_w) = test_chat_column(pane.width as usize);
        pane.x + (pad + col_w) as u16
    }

    fn test_columns_text(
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

    fn test_long_chat_app() -> AppState {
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

        // Working footer owns the last two content rows; scrollbar excludes them.
        app.panes[0].chat_sending = true;
        app.panes[0].chat_working_status = Some("Working…".into());
        test_draw(&mut small, &mut app);
        let pane = app.hits.pane_rects[0];
        let hit = app.hits.chat_scrollbar_hits[0];
        assert_eq!(hit.view_h, pane.height as usize - 2);
        assert_eq!(hit.lane.height, pane.height - 2);
        assert_eq!(hit.lane.y + hit.lane.height, pane.y + pane.height - 2);
        let buf = small.backend().buffer();
        for y in (pane.y + pane.height - 2)..pane.bottom() {
            let sym = buf[(hit.lane.x, y)].symbol();
            assert!(
                sym != "┃" && sym != "│",
                "working footer must not contain scrollbar glyphs: {sym:?} at row {y}"
            );
        }
        let composer = app.hits.chat_composer_rects[0].0;
        assert!(composer.y >= pane.bottom());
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
            let in_thumb =
                y >= hit_hover.thumb_top && y < hit_hover.thumb_top + hit_hover.thumb_len;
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
            let in_thumb =
                y >= hit_hover.thumb_top && y < hit_hover.thumb_top + hit_hover.thumb_len;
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
}
