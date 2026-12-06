//! Host RPC + real tmux acceptance on a disposable normal-screen transcript.
//! No user history, agent credentials, or existing tmux sessions are used.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use corral_remote::worker::dispatch_rpc;
use serde_json::{json, Value};

const ID: &str = "11111111-2222-4333-8444-555555555555";
const SESSION: &str = "corral-claude-11111111";

struct Fixture {
    dir: PathBuf,
    socket: String,
}

impl Fixture {
    fn tmux(&self, args: &[&str]) -> String {
        let output = Command::new("tmux")
            .args(["-L", &self.socket])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "tmux {args:?}: {:?}",
            output.stderr
        );
        String::from_utf8(output.stdout).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-L", &self.socket, "kill-server"])
            .output();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn rpc(method: &str, params: Value) -> Value {
    dispatch_rpc(
        &json!({"t": "req", "id": 1, "m": method, "p": params}),
        "test",
    )
}

#[test]
fn retained_rpc_resolves_distinct_repeated_rows_with_real_tmux() {
    if !Command::new("tmux")
        .arg("-V")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("skipping retained prompt RPC test: tmux unavailable");
        return;
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let socket = format!("corral-prompt-rpc-{}-{nonce}", std::process::id());
    let fixture = Fixture {
        dir: std::env::temp_dir().join(&socket),
        socket,
    };
    let claude = fixture.dir.join(".claude");
    let project = claude.join("projects/-tmp-prompt-rpc");
    fs::create_dir_all(&project).unwrap();
    let mut events = String::new();
    for (role, text) in [
        ("user", "继续"),
        ("assistant", "First answer"),
        ("user", "继续"),
        ("assistant", "Second answer"),
    ] {
        events.push_str(
            &json!({"type": role, "cwd": fixture.dir, "timestamp": "2026-12-06T03:10:00Z",
            "message": {"role": role, "content": [{"type": "text", "text": text}]}})
            .to_string(),
        );
        events.push('\n');
    }
    fs::write(project.join(format!("{ID}.jsonl")), events).unwrap();
    let tmux_conf = fixture.dir.join("tmux.conf");
    fs::write(&tmux_conf, "set -g history-limit 10000\n").unwrap();

    // This integration-test binary owns the environment and has no other tests.
    for (name, value) in [
        ("HOME", fixture.dir.as_path()),
        ("CLAUDE_CONFIG_DIR", claude.as_path()),
        ("XDG_CONFIG_HOME", &fixture.dir.join("config")),
        ("XDG_CACHE_HOME", &fixture.dir.join("cache")),
        ("CORRAL_CONFIG_DIR", &fixture.dir.join("config/corral")),
        ("CORRAL_CACHE_DIR", &fixture.dir.join("cache/corral")),
        ("CORRAL_STATE_DIR", &fixture.dir.join("state")),
    ] {
        std::env::set_var(name, value);
    }
    std::env::set_var("CORRAL_TMUX_SOCKET", &fixture.socket);
    fixture.tmux(&[
        "-f", tmux_conf.to_str().unwrap(), "new-session", "-d", "-x", "100", "-y", "30", "-s", SESSION,
        "awk 'BEGIN { for(i=0;i<10000;i++) { if (i==100 || i==7000) { print \"> 继续\"; print \"answer-\" i } else { print \"synthetic filler\" } } print \"FIXTURE_READY\" }'; exec sleep 60",
    ]);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !fixture
        .tmux(&["capture-pane", "-p", "-t", SESSION])
        .contains("FIXTURE_READY")
    {
        assert!(
            Instant::now() < deadline,
            "fixture did not finish producing output"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let key = format!("claude:{ID}");
    let prompts = rpc("session.userPrompts", json!({"key": key}));
    assert_eq!(prompts["ok"], true, "{prompts}");
    let generation = prompts["d"]["generation"].as_u64().unwrap();
    let rows = prompts["d"]["prompts"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{prompts}");
    let mut max = Duration::ZERO;
    for _ in 0..10 {
        for (index, expected_answer) in ["answer-100", "answer-7000"].iter().enumerate() {
            let started = Instant::now();
            let reply = rpc(
                "terminal.prompt",
                json!({"key": key, "seq": rows[index]["seq"], "generation": generation}),
            );
            max = max.max(started.elapsed());
            assert_eq!(reply["ok"], true, "{reply}");
            assert_eq!(reply["d"]["occurrence"], index);
            let offset = reply["d"]["offset"].as_i64().unwrap();
            let first = (-offset).to_string();
            let second = (1 - offset).to_string();
            let landing = fixture.tmux(&[
                "capture-pane",
                "-p",
                "-t",
                SESSION,
                "-S",
                &first,
                "-E",
                &second,
            ]);
            assert_eq!(landing, format!("> 继续\n{expected_answer}\n"));
        }
    }
    eprintln!(
        "retained tmux RPC max over 20 selections: {:.3} ms (host only)",
        max.as_secs_f64() * 1000.0
    );
    let stale = rpc(
        "terminal.prompt",
        json!({"key": key, "seq": rows[0]["seq"], "generation": generation + 1}),
    );
    assert_eq!(stale["e"]["code"], "stale", "{stale}");
}
