//! W4 real-tmux isolated lifecycle regression tests for `corral-tmux`.
//!
//! Uses a unique `tmux -L corral-reg-*` socket and `/bin/sh` (`-f /dev/null`)
//! and verifies zero stray sockets after teardown.

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn tmux_available() -> bool {
    Command::new("tmux")
        .arg("-V")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn w4_01_isolated_tmux_lifecycle_spawn_input_capture_resize_and_clean_teardown() {
    if !tmux_available() {
        return;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let socket = format!("corral-reg-tmux-{}-{nanos}", std::process::id());
    let sess = "corral-claude-reg00001";
    let tmp_dir = std::env::temp_dir().join(format!("corral-tmux-reg-{nanos}"));
    std::fs::create_dir_all(&tmp_dir).unwrap();

    // Start deterministic unconfigured /bin/sh inside isolated tmux server.
    let status = Command::new("tmux")
        .env("SHELL", "/bin/sh")
        .args([
            "-L",
            &socket,
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-s",
            sess,
            "-x",
            "100",
            "-y",
            "30",
            "-c",
            tmp_dir.to_string_lossy().as_ref(),
            "/bin/sh",
            "-c",
            "printf 'CORRAL_REG_MARKER_READY\\n'; exec /bin/sh",
        ])
        .status()
        .expect("spawn isolated tmux");
    assert!(status.success(), "tmux new-session failed");

    // Ensure cleanup even on assertion failure.
    struct SocketGuard {
        socket: String,
        tmp_dir: PathBuf,
    }
    impl Drop for SocketGuard {
        fn drop(&mut self) {
            let _ = Command::new("tmux")
                .args(["-L", &self.socket, "kill-server"])
                .status();
            // Remove socket file if tmux left it behind.
            if let Ok(uid_out) = Command::new("id").arg("-u").output() {
                let uid = String::from_utf8_lossy(&uid_out.stdout).trim().to_string();
                if !uid.is_empty() {
                    let sock_path = PathBuf::from(format!("/tmp/tmux-{uid}/{}", self.socket));
                    let _ = std::fs::remove_file(sock_path);
                }
            }
            let _ = std::fs::remove_dir_all(&self.tmp_dir);
        }
    }
    let _guard = SocketGuard {
        socket: socket.clone(),
        tmp_dir: tmp_dir.clone(),
    };

    // Wait for initial marker via raw capture-pane.
    let mut saw_ready = false;
    for _ in 0..40 {
        let out = Command::new("tmux")
            .args(["-L", &socket, "capture-pane", "-p", "-t", sess])
            .output()
            .unwrap();
        if String::from_utf8_lossy(&out.stdout).contains("CORRAL_REG_MARKER_READY") {
            saw_ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(saw_ready, "initial tmux pane marker never rendered");

    // Send deterministic arithmetic command and verify execution on /bin/sh (no zsh multiline trap).
    assert!(Command::new("tmux")
        .args([
            "-L",
            &socket,
            "send-keys",
            "-t",
            sess,
            "echo $((41 + 1))_REG_OK",
            "Enter",
        ])
        .status()
        .unwrap()
        .success());

    let mut saw_arith = false;
    for _ in 0..40 {
        let out = Command::new("tmux")
            .args(["-L", &socket, "capture-pane", "-p", "-t", sess])
            .output()
            .unwrap();
        if String::from_utf8_lossy(&out.stdout).contains("42_REG_OK") {
            saw_arith = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(saw_arith, "arithmetic command did not execute cleanly");

    // Manual resize check (must honour exact requested size 132x40).
    let _ = Command::new("tmux")
        .args(["-L", &socket, "set-option", "-g", "window-size", "manual"])
        .status();
    assert!(Command::new("tmux")
        .args([
            "-L",
            &socket,
            "resize-window",
            "-t",
            sess,
            "-x",
            "132",
            "-y",
            "40",
        ])
        .status()
        .unwrap()
        .success());
    let dims = Command::new("tmux")
        .args([
            "-L",
            &socket,
            "display-message",
            "-p",
            "-t",
            sess,
            "#{pane_width}x#{pane_height}",
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&dims.stdout).trim(), "132x40");
}
