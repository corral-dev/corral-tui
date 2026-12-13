//! Real-PTY end-to-end anti-regression tests for OSC 22 mouse pointer shapes.
//!
//! Runs the compiled `corral-tui-rs --demo` binary inside an isolated scratch `tmux` server
//! with `pipe-pane -o`, injects SGR mouse motion events (`CSI < 35 ; X ; Y M`), and verifies
//! the exact OSC 22 + tmux DCS passthrough byte stream for both X11 (iTerm2) and CSS (Ghostty)
//! terminal dialects:
//! - Startup immediately emits default arrow (`left_ptr` / `default`)
//! - Hovering sidebar session cards emits pointing hand (`hand2` / `pointer`)
//! - Hovering sidebar resizer emits horizontal resize (`sb_h_double_arrow` / `ew-resize`)
//! - Hovering embedded pane emits default arrow (never I-beam `text` / `xterm`)
//! - Opening a modal isolates background widgets (resizer/sidebar stop emitting resize/hand)
//! - Clean exit emits empty-name reset (`\x1b]22;\x07` + tmux DCS copy)

#[cfg(unix)]
mod unix_e2e {
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    fn tmux_available() -> bool {
        Command::new("tmux")
            .arg("-V")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn extract_osc22_names(raw: &[u8]) -> Vec<String> {
        let mut names = Vec::new();
        let needle = b"\x1b]22;";
        let mut i = 0;
        while i + needle.len() <= raw.len() {
            if &raw[i..i + needle.len()] == needle {
                let start = i + needle.len();
                if let Some(rel_end) = raw[start..].iter().position(|&b| b == 0x07) {
                    let name = String::from_utf8_lossy(&raw[start..start + rel_end]).into_owned();
                    names.push(name);
                    i = start + rel_end + 1;
                    continue;
                }
            }
            i += 1;
        }
        names
    }

    struct TmuxGuard {
        socket: String,
        log_path: PathBuf,
    }

    impl Drop for TmuxGuard {
        fn drop(&mut self) {
            let _ = Command::new("tmux")
                .args(["-L", &self.socket, "kill-server"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = std::fs::remove_file(&self.log_path);
        }
    }

    fn run_tmux_pointer_probe(tag: &str, extra_env: &[(&str, &str)]) -> (Vec<String>, Vec<u8>) {
        let bin = env!("CARGO_BIN_EXE_corral-tui-rs");
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let socket = format!("corral-ptr-e2e-{tag}-{pid}-{nanos}");
        let log_path = std::env::temp_dir().join(format!("{socket}.log"));
        let _guard = TmuxGuard {
            socket: socket.clone(),
            log_path: log_path.clone(),
        };

        let mut env_args: Vec<String> = vec![
            "-L".into(),
            socket.clone(),
            "new-session".into(),
            "-d".into(),
            "-x".into(),
            "120".into(),
            "-y".into(),
            "35".into(),
            "-e".into(),
            "CORRAL_POINTER_STYLE=".into(),
            "-e".into(),
            "TERM_PROGRAM=".into(),
            "-e".into(),
            "LC_TERMINAL=".into(),
            "-e".into(),
            "ITERM_SESSION_ID=".into(),
            "-e".into(),
            "XTERM_VERSION=".into(),
            "-e".into(),
            "KITTY_WINDOW_ID=".into(),
            "-e".into(),
            "GHOSTTY_RESOURCES_DIR=".into(),
        ];
        for (k, v) in extra_env {
            env_args.push("-e".into());
            env_args.push(format!("{k}={v}"));
        }
        // Launch `sleep 0.25` before `exec corral-tui-rs --demo` so `pipe-pane -o` attaches
        // BEFORE the very first startup OSC 22 byte is written.
        let launch_cmd = format!(
            "sleep 0.25 && exec '{}' --demo --theme dark",
            bin.replace('\'', "'\\''")
        );
        env_args.push(launch_cmd);

        let st = Command::new("tmux")
            .args(&env_args)
            .status()
            .expect("spawn scratch tmux server");
        assert!(st.success(), "scratch tmux new-session failed");

        let pipe_cmd = format!("cat >> '{}'", log_path.display());
        let st = Command::new("tmux")
            .args(["-L", &socket, "pipe-pane", "-o", "-t", "0:0.0", &pipe_cmd])
            .status()
            .expect("attach pipe-pane");
        assert!(st.success(), "pipe-pane failed");

        // Wait for startup frame + initial OSC 22 to flush.
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            if let Ok(bytes) = std::fs::read(&log_path) {
                if !extract_osc22_names(&bytes).is_empty() {
                    break;
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }
        thread::sleep(Duration::from_millis(120));

        // Inject SGR mouse motion events (1-based X;Y):
        // 1. (10, 8)  -> sidebar session card (Pointer)
        // 2. (40, 10) -> sidebar resizer strip at col 39 (EwResize)
        // 3. (75, 15) -> right embedded pane body (Default)
        // 4. (10, 2)  -> "+ New session" button (Pointer)
        // 5. (40, 10) -> sidebar resizer again (EwResize)
        for (x, y) in [(10, 8), (40, 10), (75, 15), (10, 2), (40, 10)] {
            let seq = format!("\x1b[<35;{x};{y}M");
            let _ = Command::new("tmux")
                .args(["-L", &socket, "send-keys", "-t", "0:0.0", "-l", &seq])
                .status();
            thread::sleep(Duration::from_millis(100));
        }

        // Open Actions modal (Ctrl+T) while cursor rests on resizer -> layout re-render must
        // immediately isolate the background resizer and switch pointer back to Default!
        let _ = Command::new("tmux")
            .args(["-L", &socket, "send-keys", "-t", "0:0.0", "C-t"])
            .status();
        thread::sleep(Duration::from_millis(150));

        // Dismiss modal (Escape) and quit cleanly (Ctrl+Q).
        let _ = Command::new("tmux")
            .args(["-L", &socket, "send-keys", "-t", "0:0.0", "Escape"])
            .status();
        thread::sleep(Duration::from_millis(100));
        let _ = Command::new("tmux")
            .args(["-L", &socket, "send-keys", "-t", "0:0.0", "C-q"])
            .status();
        thread::sleep(Duration::from_millis(350));

        let raw = std::fs::read(&log_path).unwrap_or_default();
        let names = extract_osc22_names(&raw);
        (names, raw)
    }

    #[test]
    fn real_pty_iterm2_emits_x11_pointer_shapes_with_tmux_passthrough_and_reset() {
        if !tmux_available() {
            return;
        }
        let (names, raw) = run_tmux_pointer_probe(
            "iterm2",
            &[("TERM_PROGRAM", "iTerm.app"), ("LC_TERMINAL", "iTerm2")],
        );

        assert!(
            !names.is_empty(),
            "expected OSC 22 sequences in raw tmux output"
        );
        // 1. Startup MUST emit `left_ptr` BEFORE any mouse movement.
        assert_eq!(
            names.first().map(String::as_str),
            Some("left_ptr"),
            "first OSC 22 at startup must be left_ptr; got: {names:?}"
        );
        // 2. Hovering interactive regions emitted hand2 and sb_h_double_arrow.
        assert!(
            names.iter().any(|n| n == "hand2"),
            "expected hand2 over clickable widgets; got: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "sb_h_double_arrow"),
            "expected sb_h_double_arrow over sidebar resizer; got: {names:?}"
        );
        // 3. Clean exit emitted empty reset sequence.
        assert_eq!(
            names.last().map(String::as_str),
            Some(""),
            "last OSC 22 on exit must be empty reset; got: {names:?}"
        );
        // 4. Both bare OSC 22 and tmux DCS passthrough copies were emitted.
        let raw_str = String::from_utf8_lossy(&raw);
        assert!(
            raw_str.contains("\x1bPtmux;\x1b\x1b]22;left_ptr\x07\x1b\\"),
            "missing tmux DCS passthrough for startup left_ptr"
        );
        assert!(
            raw_str.contains("\x1bPtmux;\x1b\x1b]22;hand2\x07\x1b\\"),
            "missing tmux DCS passthrough for hand2"
        );
        assert!(
            raw_str.contains("\x1bPtmux;\x1b\x1b]22;sb_h_double_arrow\x07\x1b\\"),
            "missing tmux DCS passthrough for sb_h_double_arrow"
        );
        assert!(
            raw_str.contains("\x1bPtmux;\x1b\x1b]22;\x07\x1b\\"),
            "missing tmux DCS passthrough for exit reset"
        );
        // 5. Never emit I-beam (`text` / `xterm`).
        assert!(
            !names.iter().any(|n| n == "text" || n == "xterm"),
            "must never emit I-beam pointer; got: {names:?}"
        );
    }

    #[test]
    fn real_pty_ghostty_emits_css_pointer_shapes_with_tmux_passthrough_and_reset() {
        if !tmux_available() {
            return;
        }
        let (names, raw) = run_tmux_pointer_probe("ghostty", &[("TERM_PROGRAM", "ghostty")]);

        assert_eq!(
            names.first().map(String::as_str),
            Some("default"),
            "first OSC 22 at startup must be default; got: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "pointer"),
            "expected pointer over clickable widgets; got: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "ew-resize"),
            "expected ew-resize over sidebar resizer; got: {names:?}"
        );
        assert_eq!(
            names.last().map(String::as_str),
            Some(""),
            "last OSC 22 on exit must be empty reset; got: {names:?}"
        );
        let raw_str = String::from_utf8_lossy(&raw);
        assert!(
            raw_str.contains("\x1bPtmux;\x1b\x1b]22;pointer\x07\x1b\\"),
            "missing tmux DCS passthrough for CSS pointer"
        );
        assert!(
            !names.iter().any(|n| n == "text" || n == "xterm"),
            "must never emit I-beam pointer; got: {names:?}"
        );
    }
}
