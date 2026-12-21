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
use app::action::Action;
#[cfg(test)]
use app::action::{Effect, SessionConvStamp};
#[cfg(test)]
use app::state::hit;
use app::state::AppState;
use core::theme::{Palette, ThemeMode};
use infra::data;
#[cfg(test)]
use infra::data::SidebarLayoutDb;
use infra::tmux;
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use std::collections::{HashMap, HashSet};
use std::time::Instant;
use terminal::proto;
use terminal::TerminalSession;
use tokio::sync::mpsc;

mod capture;
mod effects;
mod event_loop;
mod helpers;
#[cfg(test)]
mod main_tests;

#[cfg(test)]
use capture::*;
use event_loop::*;
#[cfg(test)]
use helpers::*;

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
    let mut upgrade_plan: Option<infra::interactive_update::ReadyToRestart> = None;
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
    if let Some(ready) = upgrade_plan {
        let args = infra::interactive_update::restart_args(
            std::env::args().skip(1).collect(),
            app.panes
                .get(app.active_pane_idx)
                .and_then(|p| p.tmux_name.as_deref()),
        );
        if let Err(err) = infra::interactive_update::restart(&ready, &args) {
            infra::updater::record_update_error(&err);
            eprintln!("[corral] {err}");
            std::process::exit(1);
        }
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
pub(crate) fn install_termination_signal_channel() -> mpsc::UnboundedReceiver<()> {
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
pub(crate) fn install_termination_signal_channel() -> mpsc::UnboundedReceiver<()> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = tx.send(());
        }
    });
    rx
}
