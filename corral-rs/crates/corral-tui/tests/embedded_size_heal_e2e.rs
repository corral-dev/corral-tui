//! Real-PTY regression for embedded pane host-size reconciliation.
//!
//! Launches the compiled `corral-tui-rs` in an isolated outer tmux server with a
//! synthetic fullscreen agent in an isolated inner tmux server. The TUI initially
//! sizes the inner pane to its rendered cell (78x55); an external `resize-window`
//! shrinks the inner grid to 78x33. A background capture must detect the drift,
//! respect viewer arbitration, restore the inner grid to 78x55, and repaint the
//! agent footer at the bottom row of the outer cell instead of leaving 22 blank rows.

#[cfg(unix)]
mod unix_e2e {
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    const MOCK_AGENT: &str = r#"
import os
import signal
import sys
import time

out = sys.stdout.buffer
skip_redraw_flag = sys.argv[1] if len(sys.argv) > 1 else None

def render():
    try:
        sz = os.get_terminal_size(1)
        cols, rows = sz.columns, sz.lines
    except OSError:
        cols, rows = 80, 24
    line = f"SIZEHEAL {cols}x{rows}"
    parts = ["\x1b[?2026h\x1b[H"]
    for row in range(1, rows):
        parts.append(f"\x1b[{row};1H{' ' * cols}")
    parts.append(f"\x1b[{rows};1H{line[:cols]:<{cols}}")
    parts.append("\x1b[?2026l")
    out.write("".join(parts).encode())
    out.flush()

def on_winch(_sig, _frame):
    if skip_redraw_flag and os.path.exists(skip_redraw_flag):
        return
    render()

signal.signal(signal.SIGWINCH, on_winch)
out.write(b"\x1b[?1049h")
out.flush()
render()
while True:
    time.sleep(1)
"#;

    fn tmux_available() -> bool {
        Command::new("tmux")
            .arg("-V")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn tmux(socket: &str, args: &[&str]) -> std::process::Output {
        Command::new("tmux")
            .arg("-L")
            .arg(socket)
            .args(args)
            .output()
            .expect("run tmux")
    }

    fn capture(socket: &str, session: &str) -> String {
        let out = tmux(socket, &["capture-pane", "-t", session, "-p"]);
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn pane_size(socket: &str, session: &str) -> Option<(u16, u16)> {
        let out = tmux(
            socket,
            &[
                "display-message",
                "-t",
                session,
                "-p",
                "#{pane_width}x#{pane_height}",
            ],
        );
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let (w, h) = text.trim().split_once('x')?;
        Some((w.parse().ok()?, h.parse().ok()?))
    }

    fn wait_until(mut f: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if f() {
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }
        f()
    }

    fn shell_quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "'\\''"))
    }

    fn remove_socket_file(socket: &str) {
        let base = std::env::var("TMUX_TMPDIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "/tmp".to_string());
        // SAFETY: getuid takes no pointers and has no preconditions.
        let uid = unsafe { libc::getuid() };
        let _ = std::fs::remove_file(format!("{base}/tmux-{uid}/{socket}"));
    }

    struct FixtureGuard {
        inner_socket: String,
        outer_socket: String,
        root: PathBuf,
    }

    impl Drop for FixtureGuard {
        fn drop(&mut self) {
            for socket in [&self.outer_socket, &self.inner_socket] {
                let _ = Command::new("tmux")
                    .args(["-L", socket, "kill-server"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                remove_socket_file(socket);
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn external_shrink_heals_back_to_rendered_pane_size() {
        if !tmux_available() {
            eprintln!("skipping embedded_size_heal_e2e: tmux not available");
            return;
        }
        let bin = env!("CARGO_BIN_EXE_corral-tui-rs");
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-sizeheal-e2e-{pid}-{nanos}"));
        let cache = root.join("cache");
        let xdg = root.join("xdg");
        let home = root.join("home");
        for dir in [&cache, &xdg, &home] {
            std::fs::create_dir_all(dir).expect("create fixture dir");
        }
        let script = root.join("mock_agent.py");
        std::fs::write(&script, MOCK_AGENT).expect("write mock agent");
        let skip_redraw_flag = root.join("skip_redraw");
        let inner_socket = format!("corral-sizeheal-in-{pid}-{nanos}");
        let outer_socket = format!("corral-sizeheal-out-{pid}-{nanos}");
        let _guard = FixtureGuard {
            inner_socket: inner_socket.clone(),
            outer_socket: outer_socket.clone(),
            root: root.clone(),
        };

        let session = "corral-pi-sizeheal";
        let inner_cmd = format!(
            "{} {} {}",
            shell_quote("python3"),
            shell_quote(script.to_str().expect("script path")),
            shell_quote(skip_redraw_flag.to_str().expect("flag path"))
        );
        let out = tmux(
            &inner_socket,
            &[
                "new-session",
                "-d",
                "-s",
                session,
                "-x",
                "78",
                "-y",
                "33",
                inner_cmd.as_str(),
            ],
        );
        assert!(
            out.status.success(),
            "inner tmux new-session failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            wait_until(
                || capture(&inner_socket, session).contains("SIZEHEAL 78x33"),
                Duration::from_secs(5)
            ),
            "mock agent did not render SIZEHEAL 78x33: {:?}",
            capture(&inner_socket, session)
        );

        let launch_cmd = format!(
            "exec {} --theme dark --read-only --tmux {}",
            shell_quote(bin),
            shell_quote(session)
        );
        let mut outer_args: Vec<String> = vec![
            "-L".into(),
            outer_socket.clone(),
            "new-session".into(),
            "-d".into(),
            "-s".into(),
            "outer".into(),
            "-x".into(),
            "118".into(),
            "-y".into(),
            "58".into(),
        ];
        for (k, v) in [
            ("CORRAL_TMUX_SOCKET", inner_socket.as_str()),
            ("CORRAL_CACHE_DIR", cache.to_str().unwrap()),
            ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
            ("HOME", home.to_str().unwrap()),
            ("CORRAL_ISOLATE_MANAGED_HOSTS", "1"),
            ("CORRAL_DISABLE_KITTY_KEY", "1"),
        ] {
            outer_args.push("-e".into());
            outer_args.push(format!("{k}={v}"));
        }
        outer_args.push(launch_cmd);
        let out = Command::new("tmux")
            .args(&outer_args)
            .output()
            .expect("spawn outer tmux");
        assert!(
            out.status.success(),
            "outer tmux new-session failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        assert!(
            wait_until(
                || capture(&outer_socket, "outer").contains("Chat"),
                Duration::from_secs(10)
            ),
            "TUI did not render the pane mode toggle: {:?}",
            capture(&outer_socket, "outer")
        );

        // Switch the pane from Chat to the Agent Terminal view.
        let _ = tmux(&outer_socket, &["send-keys", "-t", "outer", "C-t"]);
        thread::sleep(Duration::from_millis(150));
        let _ = tmux(&outer_socket, &["send-keys", "-t", "outer", "Enter"]);
        assert!(
            wait_until(
                || pane_size(&inner_socket, session) == Some((78, 55)),
                Duration::from_secs(10)
            ),
            "inner pane was not sized to 78x55 after switching to Terminal: {:?}",
            pane_size(&inner_socket, session)
        );
        assert!(
            wait_until(
                || capture(&outer_socket, "outer").contains("SIZEHEAL 78x55"),
                Duration::from_secs(8)
            ),
            "TUI did not show the live inner terminal: {:?}",
            capture(&outer_socket, "outer")
        );
        let full = capture(&outer_socket, "outer");
        let footer_row = full
            .lines()
            .position(|line| line.contains("SIZEHEAL 78x55"))
            .expect("footer marker present");
        assert_eq!(
            footer_row, 55,
            "agent footer must sit at the bottom of the 55-row cell, got row {footer_row}:\n{full}"
        );

        // External shrink: baseline leaves the inner grid at 78x33 forever and shows
        // the footer at row 33 with 22 blank rows below.
        let out = tmux(
            &inner_socket,
            &["resize-window", "-t", session, "-x", "78", "-y", "33"],
        );
        assert!(
            out.status.success(),
            "external resize-window failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            wait_until(
                || pane_size(&inner_socket, session) == Some((78, 55)),
                Duration::from_secs(5)
            ),
            "TUI did not heal externally shrunk tmux pane back to 78x55: {:?}",
            pane_size(&inner_socket, session)
        );
        assert!(
            wait_until(
                || {
                    let screen = capture(&outer_socket, "outer");
                    screen
                        .lines()
                        .nth(55)
                        .is_some_and(|line| line.contains("SIZEHEAL 78x55"))
                },
                Duration::from_secs(5)
            ),
            "healed TUI did not repaint the footer at row 56: {:?}",
            capture(&outer_socket, "outer")
        );
        let healed = capture(&outer_socket, "outer");
        assert!(
            !healed
                .lines()
                .nth(33)
                .is_some_and(|line| line.contains("SIZEHEAL 78x33")),
            "stale 33-row footer frame remained visible:\n{healed}"
        );

        // Second phase: suppress the mock's SIGWINCH redraw so the external shrink
        // emits no `%output`. The 2 s idle capture tick must still detect the drift,
        // heal the tmux grid back to 78x55, and recover without user input.
        std::fs::write(&skip_redraw_flag, b"1").expect("write skip redraw flag");
        let out = tmux(
            &inner_socket,
            &["resize-window", "-t", session, "-x", "78", "-y", "33"],
        );
        assert!(
            out.status.success(),
            "second external resize-window failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            wait_until(
                || pane_size(&inner_socket, session) == Some((78, 55)),
                Duration::from_secs(5)
            ),
            "idle capture tick did not heal a silent external shrink: {:?}",
            pane_size(&inner_socket, session)
        );
    }
}
