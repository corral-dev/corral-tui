//! Real-runtime isolated acceptance tests for `corral_tmux::prompt_nav`.
//!
//! Runs against REAL installed `pi` and REAL `agy` inside private tmux sockets
//! (`CORRAL_TMUX_SOCKET=corral-nav-accept-*`), never touching any live user pane,
//! and asserts actual `capture-pane` top-edge landing, draft preservation,
//! repeated-prompt disambiguation, and `return_to_latest_cancellable`.
//!
//! Run explicitly with:
//! `cargo test -p corral-tmux --test real_runtime_prompt_nav -- --ignored --nocapture --test-threads=1`

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use corral_tmux::prompt_nav::{
    extract_pi_prompt_blocks, extract_prompt_rows, jump_to_prompt, return_to_latest_cancellable,
    PromptJumpRequest, PromptJumpResult,
};

struct PrivateSocketGuard {
    socket: String,
    tmp_dir: Option<PathBuf>,
}

impl Drop for PrivateSocketGuard {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-L", &self.socket, "kill-server"])
            .status();
        if let Ok(uid_out) = Command::new("id").arg("-u").output() {
            let uid = String::from_utf8_lossy(&uid_out.stdout).trim().to_string();
            if !uid.is_empty() {
                let _ = std::fs::remove_file(format!("/tmp/tmux-{uid}/{}", self.socket));
            }
        }
        std::env::remove_var("CORRAL_TMUX_SOCKET");
        if let Some(ref d) = self.tmp_dir {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

fn tmux_capture(socket: &str, sess: &str, styled: bool) -> String {
    let mut args = vec!["-L", socket, "capture-pane", "-t", sess, "-p"];
    if styled {
        args.push("-e");
    }
    let out = Command::new("tmux").args(&args).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
#[ignore]
fn real_pi_jumps_accurately_to_oldest_middle_repeated_and_newest_prompts_with_draft() {
    let pi_bin = ["/opt/homebrew/bin/pi", "/usr/local/bin/pi"]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists())
        .expect("pi binary must be installed for real-runtime acceptance");

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let socket = format!("corral-nav-accept-pi-{}-{nanos}", std::process::id());
    let tmp_dir = std::env::temp_dir().join(format!("corral-e2e-nav-pi-{nanos}"));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let _ = std::fs::write(tmp_dir.join(".seshkit-ignore"), "");
    let sess_path = tmp_dir.join("session.jsonl");

    let prompts: Vec<String> = vec![
        "第一轮：帮我排查一下登录超时的问题".into(),
        "继续".into(),
        "第三轮：再看一下数据库索引配置和慢查询日志".into(),
        "第四轮：把刚才那个配置改成异步写入".into(),
        "继续".into(),
        "第六轮：检查一下并发锁有没有死锁风险".into(),
        "第七轮：补充一下单元测试覆盖边界条件".into(),
        "第八轮：总结所有改动并准备发布".into(),
    ];

    let mut jsonl = String::new();
    jsonl.push_str(&format!(
        "{{\"type\":\"session\",\"version\":3,\"id\":\"accept-pi-001\",\"timestamp\":\"2026-12-06T10:00:00.000Z\",\"cwd\":\"{}\"}}\n",
        tmp_dir.display()
    ));
    let mut parent: Option<String> = None;
    let base_ts: u64 = 1_796_550_000_000;
    for (idx, ptxt) in prompts.iter().enumerate() {
        let uid = format!("u{idx:04}aaaa");
        let aid = format!("a{idx:04}bbbb");
        let parent_json = match &parent {
            Some(p) => format!("\"{p}\""),
            None => "null".to_string(),
        };
        jsonl.push_str(&format!(
            "{{\"type\":\"message\",\"id\":\"{uid}\",\"parentId\":{parent_json},\"timestamp\":\"2026-12-06T10:{idx:02}:00.000Z\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"text\",\"text\":\"{ptxt}\"}}],\"timestamp\":{}}}}}\n",
            base_ts + (idx as u64) * 60_000
        ));
        let reply: String = (1..=34)
            .map(|k| format!("Turn {idx} marker_reply_{idx} line {k}: body text."))
            .collect::<Vec<_>>()
            .join("\\n");
        jsonl.push_str(&format!(
            "{{\"type\":\"message\",\"id\":\"{aid}\",\"parentId\":\"{uid}\",\"timestamp\":\"2026-12-06T10:{idx:02}:10.000Z\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{reply}\"}}],\"api\":\"openai-completions\",\"provider\":\"test\",\"model\":\"test-model\",\"usage\":{{\"input\":10,\"output\":10,\"cacheRead\":0,\"cacheWrite\":0,\"totalTokens\":20,\"cost\":{{\"input\":0,\"output\":0,\"cacheRead\":0,\"cacheWrite\":0,\"total\":0}}}},\"stopReason\":\"stop\",\"timestamp\":{}}}}}\n",
            base_ts + (idx as u64) * 60_000 + 10_000
        ));
        parent = Some(aid);
    }
    std::fs::write(&sess_path, jsonl).unwrap();

    std::env::set_var("CORRAL_TMUX_SOCKET", &socket);
    let _guard = PrivateSocketGuard {
        socket: socket.clone(),
        tmp_dir: Some(tmp_dir.clone()),
    };

    let tmux_sess = "corral-pi-accept01";
    let status = Command::new("tmux")
        .args([
            "-L",
            &socket,
            "new-session",
            "-d",
            "-s",
            tmux_sess,
            "-x",
            "90",
            "-y",
            "32",
            &format!(
                "{pi_bin} --session {} --no-extensions --no-mcp",
                sess_path.display()
            ),
        ])
        .status()
        .unwrap();
    assert!(status.success(), "failed spawning real pi in private tmux");

    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(150));
        if tmux_capture(&socket, tmux_sess, false).contains("────────") {
            break;
        }
    }
    std::thread::sleep(Duration::from_millis(400));

    // Type an unsent draft in Pi's composer to verify draft preservation!
    let draft = "DRAFT_KEEP_PI_987";
    let _ = Command::new("tmux")
        .args(["-L", &socket, "send-keys", "-t", tmux_sess, "-l", draft])
        .status();
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        tmux_capture(&socket, tmux_sess, false).contains(draft),
        "draft did not appear in Pi composer"
    );

    let cancel = AtomicBool::new(false);
    // Test matrix: oldest #0, repeated #1 ("继续"), middle #3, repeated #4 ("继续"), #6, newest #7, back to #2!
    let targets: &[(usize, usize, usize, &str)] = &[
        (0, 0, 1, "marker_reply_0"),
        (1, 0, 2, "marker_reply_1"),
        (4, 1, 2, "marker_reply_4"),
        (3, 0, 1, "marker_reply_3"),
        (6, 0, 1, "marker_reply_6"),
        (7, 0, 1, "marker_reply_7"),
        (2, 0, 1, "marker_reply_2"),
    ];

    for &(ord, occ, total, reply_marker) in targets {
        let started = Instant::now();
        let req = PromptJumpRequest {
            tmux_name: tmux_sess,
            runtime: "pi",
            prompt_text: &prompts[ord],
            pane_height: 32,
            occurrence: occ,
            total,
            prompt_ordinal: Some(ord),
            prompt_count: Some(prompts.len()),
            prompt_texts: Some(&prompts),
            allow_escape: true,
        };
        let res = jump_to_prompt(&req, &cancel);
        let elapsed = started.elapsed();
        assert!(
            matches!(res, PromptJumpResult::Found { .. }),
            "pi jump to ord={ord} ({:?}) failed in {:?}: {:?}",
            prompts[ord],
            elapsed,
            res
        );
        let styled = tmux_capture(&socket, tmux_sess, true);
        let plain = tmux_capture(&socket, tmux_sess, false);
        let blocks = extract_pi_prompt_blocks(&styled);
        let top_blk = blocks.first().expect("expected visible Pi prompt block");
        println!(
            "[REAL PI PASS] ord={ord} ({:?}) landed at start_row={} text_row={} in {:?}",
            prompts[ord], top_blk.start_row, top_blk.text_row, elapsed
        );
        assert!(
            top_blk.start_row <= 1,
            "ord={ord} did NOT land at top edge! blocks={blocks:?}\nplain:\n{plain}"
        );
        assert!(
            plain.contains(reply_marker),
            "ord={ord} landed on WRONG turn (missing {reply_marker})!\nplain:\n{plain}"
        );
        assert!(
            plain.contains(draft),
            "ord={ord} clobbered unsent draft! plain:\n{plain}"
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "ord={ord} took too long: {elapsed:?}"
        );
    }

    // Verify return_to_latest returns to bottom and preserves draft.
    let latest = return_to_latest_cancellable(tmux_sess, "pi", 32, &cancel);
    assert!(latest.is_some(), "return_to_latest failed on real pi");
    let plain_bottom = tmux_capture(&socket, tmux_sess, false);
    assert!(
        !plain_bottom.contains("Jump to latest message"),
        "pi did not return to live bottom:\n{plain_bottom}"
    );
    assert!(
        plain_bottom.contains(draft),
        "return_to_latest clobbered draft:\n{plain_bottom}"
    );
}

#[test]
#[ignore]
fn real_agy_jumps_and_lands_at_top_edge_for_old_pinned_midscreen_and_recent_prompts() {
    // Opt-in real-agy fixture via env vars so no personal conversation ID or username path
    // is ever checked into the repository. Read-only scroll keys only.
    let Ok(conv_id) = std::env::var("CORRAL_AGY_TEST_CONV_ID") else {
        eprintln!("skipping real_agy test: CORRAL_AGY_TEST_CONV_ID not set");
        return;
    };
    let cwd = std::env::var("CORRAL_AGY_TEST_CWD")
        .unwrap_or_else(|_| std::env::current_dir().unwrap().display().to_string());
    let transcript_path = PathBuf::from(std::env::var("HOME").unwrap())
        .join(".gemini/antigravity-cli/brain")
        .join(&conv_id)
        .join(".system_generated/logs/transcript.jsonl");
    if !transcript_path.exists() {
        eprintln!("skipping real_agy test: fixture conversation not found");
        return;
    }

    // Parse real human prompt texts from transcript.jsonl (<USER_REQUEST>...</USER_REQUEST>).
    let raw_jsonl = std::fs::read_to_string(&transcript_path).unwrap();
    let mut prompts: Vec<String> = Vec::new();
    for line in raw_jsonl.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("type").and_then(|t| t.as_str()) == Some("USER_INPUT") {
            let content = v.get("content").and_then(|c| c.as_str()).unwrap_or("");
            let body = if let Some(rest) = content.strip_prefix("<USER_REQUEST>\n") {
                rest.split("\n</USER_REQUEST>").next().unwrap_or(rest)
            } else {
                content
            };
            let trimmed = body.trim();
            if !trimmed.is_empty() {
                prompts.push(trimmed.to_string());
            }
        }
    }
    assert!(
        prompts.len() >= 10,
        "expected >= 10 prompts in fixture, got {}",
        prompts.len()
    );

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let socket = format!("corral-nav-accept-agy-{}-{nanos}", std::process::id());
    std::env::set_var("CORRAL_TMUX_SOCKET", &socket);
    let _guard = PrivateSocketGuard {
        socket: socket.clone(),
        tmp_dir: None,
    };

    let tmux_sess = "corral-antigravity-accept01";
    let status = Command::new("tmux")
        .args([
            "-L",
            &socket,
            "new-session",
            "-d",
            "-s",
            tmux_sess,
            "-c",
            &cwd,
            "-x",
            "92",
            "-y",
            "36",
            &format!("agy --conversation {conv_id}"),
        ])
        .status()
        .unwrap();
    assert!(status.success(), "failed spawning real agy in private tmux");

    let last_prompt_prefix: String = prompts.last().unwrap().chars().take(6).collect();
    for _ in 0..60 {
        std::thread::sleep(Duration::from_millis(200));
        let cap = tmux_capture(&socket, tmux_sess, false);
        if cap.contains("────────") && cap.contains(&last_prompt_prefix) {
            break;
        }
    }
    std::thread::sleep(Duration::from_millis(500));

    let cancel = AtomicBool::new(false);
    // Test:
    // - ord 7: older turn above viewport (must gallop + land via pinned header click at row <= 2!)
    // - ord 0: very first turn with long truncated pinned header `...`!
    // - ord 5: jump downward from top (must land at row <= 2!)
    // - ord 8: jump further down (must land at row <= 2!)
    // - ord 4: jump back upward (must land at row <= 2!)
    // - ord 9 & ord 10: within the final viewport (bottom-clamped cleanly!)
    for &ord in &[7usize, 0, 5, 8, 4, 9, 10] {
        let started = Instant::now();
        let req = PromptJumpRequest {
            tmux_name: tmux_sess,
            runtime: "antigravity",
            prompt_text: &prompts[ord],
            pane_height: 36,
            occurrence: 0,
            total: 1,
            prompt_ordinal: Some(ord),
            prompt_count: Some(prompts.len()),
            prompt_texts: Some(&prompts),
            allow_escape: true,
        };
        let res = jump_to_prompt(&req, &cancel);
        let elapsed = started.elapsed();
        assert!(
            matches!(res, PromptJumpResult::Found { .. }),
            "agy jump to ord={ord} ({:?}) failed in {:?}: {:?}",
            prompts[ord].chars().take(24).collect::<String>(),
            elapsed,
            res
        );
        let plain = tmux_capture(&socket, tmux_sess, false);
        let rows = extract_prompt_rows("antigravity", &plain);
        println!(
            "[REAL AGY PASS] ord={ord} ({:?}) landed rows={:?} in {:?}",
            prompts[ord].chars().take(24).collect::<String>(),
            rows.iter().take(2).collect::<Vec<_>>(),
            elapsed
        );
        if ord <= 8 {
            // Turns with >= 1 viewport below MUST land at top edge (row <= 2), NOT pinned header!
            let first_row = rows.first().expect("expected prompt row after landing");
            assert!(
                first_row.0 <= 2,
                "ord={ord} did NOT land at top edge (row={})!\nplain:\n{plain}",
                first_row.0
            );
            // Must NOT still be sitting on a pinned header with full-width divider on row 1.
            let lines: Vec<&str> = plain.lines().collect();
            let still_pinned = first_row.0 == 0
                && lines.get(1).is_some_and(|l| {
                    l.trim().chars().count() >= 10 && l.trim().chars().all(|c| c == '─')
                });
            assert!(
                !still_pinned,
                "ord={ord} stopped on pinned header instead of jumping to actual prompt!\nplain:\n{plain}"
            );
        } else {
            // Turns inside the final viewport may bottom-clamp, must still be visibly on screen.
            assert!(
                !rows.is_empty(),
                "final-viewport ord={ord} not visible on screen!\nplain:\n{plain}"
            );
        }
    }

    // Also test clicking the SAME turn's prompt while scrolled deep into its reply (pinned header visible):
    // Scroll down 1 PPage from ord=5 -> pinned header is on row 0 -> jump to ord=5 MUST click header & land at row <= 2!
    let _ = Command::new("tmux")
        .args([
            "-L",
            &socket,
            "send-keys",
            "-t",
            tmux_sess,
            "PPage",
            "PPage",
        ])
        .status();
    std::thread::sleep(Duration::from_millis(300));
    let before_hdr = tmux_capture(&socket, tmux_sess, false);
    let hdr_rows = extract_prompt_rows("antigravity", &before_hdr);
    println!(
        "[REAL AGY PINNED-HEADER CHECK] before={:?}",
        hdr_rows.first()
    );
    let req_5 = PromptJumpRequest {
        tmux_name: tmux_sess,
        runtime: "antigravity",
        prompt_text: &prompts[5],
        pane_height: 36,
        occurrence: 0,
        total: 1,
        prompt_ordinal: Some(5),
        prompt_count: Some(prompts.len()),
        prompt_texts: Some(&prompts),
        allow_escape: true,
    };
    let res5 = jump_to_prompt(&req_5, &cancel);
    assert!(matches!(res5, PromptJumpResult::Found { .. }));
    let after_5 = tmux_capture(&socket, tmux_sess, false);
    let rows_5 = extract_prompt_rows("antigravity", &after_5);
    assert!(
        rows_5.first().is_some_and(|(r, _)| *r <= 2),
        "ord=5 after pinned-header test did not land at row <= 2: {rows_5:?}"
    );

    // Return to latest
    let latest = return_to_latest_cancellable(tmux_sess, "antigravity", 36, &cancel);
    assert!(latest.is_some());
}

#[test]
#[ignore]
fn real_codex_jumps_idle_backtrack_and_drafted_scroll_fallback() {
    let codex_bin = [
        format!("{}/.local/bin/codex", std::env::var("HOME").unwrap()),
        "/opt/homebrew/bin/codex".to_string(),
    ]
    .into_iter()
    .find(|p| std::path::Path::new(p).exists())
    .expect("codex binary must be installed");

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let socket = format!("corral-nav-accept-codex-{}-{nanos}", std::process::id());
    let tmp_dir = std::env::temp_dir().join(format!("corral-e2e-nav-codex-{nanos}"));
    let native = tmp_dir.join("codex");
    let work = tmp_dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let _ = std::fs::write(tmp_dir.join(".seshkit-ignore"), "");
    std::fs::create_dir_all(native.join("sessions/2026/12/06")).unwrap();

    let sid = format!(
        "01999999-0000-7000-8000-{:012x}",
        (nanos as u64) & 0xffff_ffff_ffff
    );
    let config_toml = format!(
        "model=\"fixture\"\nmodel_provider=\"fixture\"\ncheck_for_update_on_startup=false\n\
         [model_providers.fixture]\nname=\"fixture\"\nbase_url=\"http://127.0.0.1:1/v1\"\n\
         wire_api=\"responses\"\nrequires_openai_auth=false\n\
         [projects.{}]\ntrust_level=\"trusted\"\n",
        serde_json::to_string(&work.display().to_string()).unwrap()
    );
    std::fs::write(native.join("config.toml"), config_toml).unwrap();

    let mut prompts: Vec<String> = Vec::new();
    let mut jsonl = String::new();
    let stamp = "2026-12-06T12:00:00.000Z";
    jsonl.push_str(&format!(
        "{{\"timestamp\":\"{stamp}\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{sid}\",\"timestamp\":\"{stamp}\",\"cwd\":{},\"originator\":\"codex_cli_rs\",\"cli_version\":\"0.174.0\",\"source\":\"cli\",\"model_provider\":\"fixture\"}}}}\n",
        serde_json::to_string(&work.display().to_string()).unwrap()
    ));
    for i in 0..10usize {
        let ptxt = if i == 2 || i == 6 {
            "继续".to_string()
        } else {
            format!("第{i}轮：排查 Codex 跳转逻辑 CODEX_P_{i:02}")
        };
        let reply = (1..=28)
            .map(|k| format!("Codex reply turn {i} line {k}: marker_codex_{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        jsonl.push_str(&format!(
            "{{\"timestamp\":\"{stamp}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"user_message\",\"message\":{}}}}}\n",
            serde_json::to_string(&ptxt).unwrap()
        ));
        jsonl.push_str(&format!(
            "{{\"timestamp\":\"{stamp}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"agent_message\",\"message\":{}}}}}\n",
            serde_json::to_string(&reply).unwrap()
        ));
        prompts.push(ptxt);
    }
    let hist = native.join(format!(
        "sessions/2026/12/06/rollout-2026-12-06T12-00-00-{sid}.jsonl"
    ));
    std::fs::write(&hist, jsonl).unwrap();

    std::env::set_var("CORRAL_TMUX_SOCKET", &socket);
    let _guard = PrivateSocketGuard {
        socket: socket.clone(),
        tmp_dir: Some(tmp_dir.clone()),
    };

    let tmux_sess = "corral-codex-accept01";
    let status = Command::new("tmux")
        .args([
            "-L",
            &socket,
            "new-session",
            "-d",
            "-s",
            tmux_sess,
            "-c",
            &work.display().to_string(),
            "-x",
            "92",
            "-y",
            "32",
            &format!(
                "env CODEX_HOME={} {codex_bin} --no-daemon resume {sid}",
                native.display()
            ),
        ])
        .status()
        .unwrap();
    assert!(status.success(), "failed spawning real codex");

    for _ in 0..60 {
        std::thread::sleep(Duration::from_millis(200));
        if tmux_capture(&socket, tmux_sess, false).contains("marker_codex_9") {
            break;
        }
    }
    std::thread::sleep(Duration::from_millis(400));

    let cancel = AtomicBool::new(false);
    // Phase 1: Idle backtrack browsing (empty composer) — oldest, repeated #2 & #6, middle #4, newest #9.
    for &(ord, occ, total, marker) in &[
        (0usize, 0usize, 1usize, "marker_codex_0"),
        (2, 0, 2, "marker_codex_2"),
        (6, 1, 2, "marker_codex_6"),
        (4, 0, 1, "marker_codex_4"),
        (9, 0, 1, "marker_codex_9"),
    ] {
        let started = Instant::now();
        let req = PromptJumpRequest {
            tmux_name: tmux_sess,
            runtime: "codex",
            prompt_text: &prompts[ord],
            pane_height: 32,
            occurrence: occ,
            total,
            prompt_ordinal: Some(ord),
            prompt_count: Some(prompts.len()),
            prompt_texts: Some(&prompts),
            allow_escape: true,
        };
        let res = jump_to_prompt(&req, &cancel);
        let elapsed = started.elapsed();
        assert!(
            matches!(res, PromptJumpResult::Found { .. }),
            "codex idle jump ord={ord} failed in {elapsed:?}: {res:?}"
        );
        let plain = tmux_capture(&socket, tmux_sess, false);
        let rows = extract_prompt_rows("codex", &plain);
        println!(
            "[REAL CODEX IDLE PASS] ord={ord} ({:?}) rows={:?} in {:?}",
            prompts[ord],
            rows.iter().take(2).collect::<Vec<_>>(),
            elapsed
        );
        assert!(
            plain.contains(marker),
            "codex idle ord={ord} missed {marker}!\n{plain}"
        );
        assert!(
            rows.first().is_some_and(|(r, _)| *r <= 2),
            "codex idle ord={ord} did not land at top: {rows:?}\n{plain}"
        );
    }

    // Phase 2: Drafted scroll fallback (non-empty composer -> backtrack skipped, scroll + header click!)
    let latest = return_to_latest_cancellable(tmux_sess, "codex", 32, &cancel);
    assert!(latest.is_some());
    let draft = "DRAFT_CODEX_KEEP_42";
    let _ = Command::new("tmux")
        .args(["-L", &socket, "send-keys", "-t", tmux_sess, "-l", draft])
        .status();
    std::thread::sleep(Duration::from_millis(150));
    for &(ord, marker) in &[
        (7usize, "marker_codex_7"),
        (3, "marker_codex_3"),
        (0, "marker_codex_0"),
    ] {
        let started = Instant::now();
        let req = PromptJumpRequest {
            tmux_name: tmux_sess,
            runtime: "codex",
            prompt_text: &prompts[ord],
            pane_height: 32,
            occurrence: 0,
            total: 1,
            prompt_ordinal: Some(ord),
            prompt_count: Some(prompts.len()),
            prompt_texts: Some(&prompts),
            allow_escape: true,
        };
        let res = jump_to_prompt(&req, &cancel);
        let elapsed = started.elapsed();
        assert!(
            matches!(res, PromptJumpResult::Found { .. }),
            "codex drafted scroll ord={ord} failed in {elapsed:?}: {res:?}"
        );
        let plain = tmux_capture(&socket, tmux_sess, false);
        let rows = extract_prompt_rows("codex", &plain);
        println!(
            "[REAL CODEX DRAFTED PASS] ord={ord} rows={:?} in {:?}",
            rows.iter().take(2).collect::<Vec<_>>(),
            elapsed
        );
        assert!(
            plain.contains(marker),
            "codex drafted ord={ord} missed {marker}!\n{plain}"
        );
        assert!(
            plain.contains(draft),
            "codex drafted ord={ord} clobbered draft!\n{plain}"
        );
        assert!(
            rows.first().is_some_and(|(r, _)| *r <= 2),
            "codex drafted ord={ord} did not land at top: {rows:?}\n{plain}"
        );
    }
    let _ = return_to_latest_cancellable(tmux_sess, "codex", 32, &cancel);
    assert!(tmux_capture(&socket, tmux_sess, false).contains(draft));
}

#[test]
#[ignore]
fn real_claude_jumps_and_lands_at_top_edge_with_header_click_and_draft() {
    let claude_bin = ["/opt/homebrew/bin/claude", "/usr/local/bin/claude"]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists())
        .expect("claude binary must be installed");

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let socket = format!("corral-nav-accept-claude-{}-{nanos}", std::process::id());
    let base = PathBuf::from(format!(
        "/tmp/caccept{}{}",
        std::process::id(),
        (nanos % 100_000)
    ));
    let work = base.join("work");
    let cfg = base.join("claudecfg");
    std::fs::create_dir_all(&work).unwrap();
    let work_canon = std::fs::canonicalize(&work).unwrap();
    let slug: String = work_canon
        .display()
        .to_string()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let proj_dir = cfg.join("projects").join(slug);
    std::fs::create_dir_all(&proj_dir).unwrap();

    let sid = format!(
        "22222222-1111-4000-8000-{:012x}",
        (nanos as u64) & 0xffff_ffff_ffff
    );
    let api_key = "corral-synthetic-claude-test-key-000000000000";
    let key_tail = &api_key[api_key.len() - 20..];
    std::fs::write(
        cfg.join(".claude.json"),
        serde_json::json!({
            "hasCompletedOnboarding": true,
            "customApiKeyResponses": {"approved": [key_tail], "rejected": []},
            "projects": { work_canon.display().to_string(): {"hasTrustDialogAccepted": true} }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        cfg.join("settings.json"),
        serde_json::json!({"env": {"ANTHROPIC_BASE_URL": "http://127.0.0.1:1"}}).to_string(),
    )
    .unwrap();

    let mut prompts: Vec<String> = Vec::new();
    let mut jsonl = String::new();
    let mut parent: Option<String> = None;
    for i in 0..6usize {
        let u_id = format!("aaaaaaaa-0000-4000-8000-{i:012}");
        let a_id = format!("bbbbbbbb-0000-4000-8000-{i:012}");
        let ptxt = if i == 1 || i == 4 {
            "继续".to_string()
        } else {
            format!("第{i}轮：排查 Claude 跳转逻辑 CLAUDE_P_{i:02}")
        };
        let reply = (1..=26)
            .map(|k| format!("Claude turn {i} line {k}: marker_claude_{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let u_row = serde_json::json!({
            "parentUuid": parent,
            "isSidechain": false,
            "userType": "external",
            "cwd": work_canon.display().to_string(),
            "sessionId": sid,
            "version": "2.1.337",
            "type": "user",
            "uuid": u_id,
            "timestamp": format!("2026-12-06T10:{i:02}:00.000Z"),
            "message": {"role": "user", "content": ptxt}
        });
        let a_row = serde_json::json!({
            "parentUuid": u_id,
            "isSidechain": false,
            "userType": "external",
            "cwd": work_canon.display().to_string(),
            "sessionId": sid,
            "version": "2.1.337",
            "type": "assistant",
            "uuid": a_id,
            "timestamp": format!("2026-12-06T10:{i:02}:05.000Z"),
            "message": {
                "id": format!("msg_{i}"),
                "type": "message",
                "role": "assistant",
                "model": "claude-sonnet-4-6",
                "content": [{"type": "text", "text": reply}],
                "stop_reason": "end_turn"
            }
        });
        jsonl.push_str(&u_row.to_string());
        jsonl.push('\n');
        jsonl.push_str(&a_row.to_string());
        jsonl.push('\n');
        parent = Some(a_id);
        prompts.push(ptxt);
    }
    std::fs::write(proj_dir.join(format!("{sid}.jsonl")), jsonl).unwrap();

    std::env::set_var("CORRAL_TMUX_SOCKET", &socket);
    let _guard = PrivateSocketGuard {
        socket: socket.clone(),
        tmp_dir: Some(base.clone()),
    };

    let tmux_sess = "corral-claude-accept01";
    let status = Command::new("tmux")
        .args([
            "-L",
            &socket,
            "new-session",
            "-d",
            "-s",
            tmux_sess,
            "-c",
            &work_canon.display().to_string(),
            "-x",
            "92",
            "-y",
            "32",
            &format!(
                "env CLAUDE_CONFIG_DIR={} ANTHROPIC_API_KEY={api_key} ANTHROPIC_BASE_URL=http://127.0.0.1:1 CLAUDE_CODE_NO_FLICKER=1 {claude_bin} --resume {sid}",
                cfg.display()
            ),
        ])
        .status()
        .unwrap();
    assert!(status.success(), "failed spawning real claude");

    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(250));
        let cap = tmux_capture(&socket, tmux_sess, false);
        if cap.contains("Do you want to use this API key?") {
            let _ = Command::new("tmux")
                .args(["-L", &socket, "send-keys", "-t", tmux_sess, "Up", "Enter"])
                .status();
            continue;
        }
        if cap.to_ascii_lowercase().contains("trust this folder") {
            let _ = Command::new("tmux")
                .args(["-L", &socket, "send-keys", "-t", tmux_sess, "Enter"])
                .status();
            continue;
        }
        if cap.contains("marker_claude_5") {
            break;
        }
    }
    std::thread::sleep(Duration::from_millis(400));

    let draft = "DRAFT_CLAUDE_KEEP_77";
    let _ = Command::new("tmux")
        .args(["-L", &socket, "send-keys", "-t", tmux_sess, "-l", draft])
        .status();
    std::thread::sleep(Duration::from_millis(150));

    let cancel = AtomicBool::new(false);
    for &(ord, occ, total, marker) in &[
        (3usize, 0usize, 1usize, "marker_claude_3"),
        (0, 0, 1, "marker_claude_0"),
        (4, 1, 2, "marker_claude_4"),
        (1, 0, 2, "marker_claude_1"),
        (5, 0, 1, "marker_claude_5"),
    ] {
        let started = Instant::now();
        let req = PromptJumpRequest {
            tmux_name: tmux_sess,
            runtime: "claude",
            prompt_text: &prompts[ord],
            pane_height: 32,
            occurrence: occ,
            total,
            prompt_ordinal: Some(ord),
            prompt_count: Some(prompts.len()),
            prompt_texts: Some(&prompts),
            allow_escape: true,
        };
        let res = jump_to_prompt(&req, &cancel);
        let elapsed = started.elapsed();
        assert!(
            matches!(res, PromptJumpResult::Found { .. }),
            "claude jump ord={ord} failed in {elapsed:?}: {res:?}\nscreen:\n{}",
            tmux_capture(&socket, tmux_sess, false)
        );
        let plain = tmux_capture(&socket, tmux_sess, false);
        let rows = extract_prompt_rows("claude", &plain);
        println!(
            "[REAL CLAUDE PASS] ord={ord} ({:?}) rows={:?} in {:?}",
            prompts[ord],
            rows.iter().take(2).collect::<Vec<_>>(),
            elapsed
        );
        assert!(
            plain.contains(marker),
            "claude ord={ord} missed {marker}!\n{plain}"
        );
        assert!(
            plain.contains(draft),
            "claude ord={ord} clobbered draft!\n{plain}"
        );
        if ord < prompts.len() - 1 {
            assert!(
                rows.first().is_some_and(|(r, _)| *r <= 1),
                "claude ord={ord} did not land at top: {rows:?}\n{plain}"
            );
        }
    }
    let latest = return_to_latest_cancellable(tmux_sess, "claude", 32, &cancel);
    assert!(latest.is_some());
    assert!(tmux_capture(&socket, tmux_sess, false).contains(draft));
}

#[test]
#[ignore]
fn real_opencode_jumps_via_timeline_including_short_prompt() {
    let Ok(sid) = std::env::var("CORRAL_OC_TEST_SESSION_ID") else {
        eprintln!("skipping real_opencode test: CORRAL_OC_TEST_SESSION_ID not set");
        return;
    };
    let cwd = std::env::var("CORRAL_OC_TEST_CWD")
        .unwrap_or_else(|_| std::env::current_dir().unwrap().display().to_string());
    let oc_bin = ["/opt/homebrew/bin/opencode", "/usr/local/bin/opencode"]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists())
        .expect("opencode binary must be installed");

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let socket = format!("corral-nav-accept-oc-{}-{nanos}", std::process::id());
    let tmp_dir = std::env::temp_dir().join(format!("corral-e2e-nav-oc-{nanos}"));
    let xdg_data = tmp_dir.join("share");
    let oc_data = xdg_data.join("opencode");
    std::fs::create_dir_all(&oc_data).unwrap();
    let _ = std::fs::write(tmp_dir.join(".seshkit-ignore"), "");
    let src_dir = PathBuf::from(std::env::var("HOME").unwrap()).join(".local/share/opencode");
    for name in [
        "opencode.db",
        "opencode.db-wal",
        "opencode.db-shm",
        "auth.json",
        "opencode-local.db",
    ] {
        let src = src_dir.join(name);
        if src.exists() {
            let _ = Command::new("cp")
                .args([
                    "-c",
                    &src.display().to_string(),
                    &oc_data.join(name).display().to_string(),
                ])
                .status();
        }
    }

    // Read one combined text prompt per user message (matching OpenCode's Timeline & SeshKit).
    let sql_out = Command::new("sqlite3")
        .args([
            &oc_data.join("opencode.db").display().to_string(),
            &format!(
                "SELECT json_group_array(json_extract(p.data, '$.text')) \
                 FROM message m JOIN part p ON p.message_id = m.id \
                 WHERE m.session_id = '{sid}' AND json_extract(m.data, '$.role') = 'user' \
                 AND json_extract(p.data, '$.type') = 'text' \
                 GROUP BY m.id \
                 ORDER BY m.time_created ASC;"
            ),
        ])
        .output()
        .unwrap();
    let prompts: Vec<String> = String::from_utf8_lossy(&sql_out.stdout)
        .lines()
        .filter_map(|line| {
            let arr: Vec<String> = serde_json::from_str(line).ok()?;
            let joined = arr.join("\n");
            let t = joined.trim();
            (!t.is_empty()).then(|| t.to_string())
        })
        .collect();
    assert!(
        prompts.len() >= 5,
        "expected >=5 OpenCode prompts, got {}",
        prompts.len()
    );

    std::env::set_var("CORRAL_TMUX_SOCKET", &socket);
    let _guard = PrivateSocketGuard {
        socket: socket.clone(),
        tmp_dir: Some(tmp_dir.clone()),
    };

    let tmux_sess = "corral-opencode-accept01";
    let status = Command::new("tmux")
        .args([
            "-L",
            &socket,
            "new-session",
            "-d",
            "-s",
            tmux_sess,
            "-c",
            &cwd,
            "-x",
            "100",
            "-y",
            "36",
            &format!(
                "env XDG_DATA_HOME={} {oc_bin} --standalone -s {sid} {cwd}",
                xdg_data.display()
            ),
        ])
        .status()
        .unwrap();
    assert!(status.success(), "failed spawning real opencode");

    for _ in 0..60 {
        std::thread::sleep(Duration::from_millis(200));
        if tmux_capture(&socket, tmux_sess, false).contains("╹▀▀▀▀") {
            break;
        }
    }
    std::thread::sleep(Duration::from_millis(600));

    let cancel = AtomicBool::new(false);
    // Test newest-2, a short prompt if present, and an older prompt!
    let mut targets: Vec<usize> = vec![prompts.len() - 3, prompts.len() - 6];
    if let Some(short_idx) = prompts.iter().position(|p| p.chars().count() <= 3) {
        targets.push(short_idx);
    }
    for ord in targets {
        let started = Instant::now();
        let req = PromptJumpRequest {
            tmux_name: tmux_sess,
            runtime: "opencode",
            prompt_text: &prompts[ord],
            pane_height: 36,
            occurrence: 0,
            total: 1,
            prompt_ordinal: Some(ord),
            prompt_count: Some(prompts.len()),
            prompt_texts: Some(&prompts),
            allow_escape: true,
        };
        let res = jump_to_prompt(&req, &cancel);
        let elapsed = started.elapsed();
        assert!(
            matches!(res, PromptJumpResult::Found { .. }),
            "opencode jump ord={ord} ({:?}) failed in {elapsed:?}: {res:?}",
            prompts[ord].chars().take(24).collect::<String>(),
        );
        let plain = tmux_capture(&socket, tmux_sess, false);
        let first_prefix: String = prompts[ord].chars().take(8).collect();
        println!(
            "[REAL OPENCODE PASS] ord={ord} ({:?}) landed in {:?}",
            prompts[ord].chars().take(24).collect::<String>(),
            elapsed
        );
        assert!(
            plain.lines().take(14).any(|l| l.contains(&first_prefix)),
            "opencode ord={ord} did not land near top (missing {first_prefix:?})!\n{plain}"
        );
    }
    let latest = return_to_latest_cancellable(tmux_sess, "opencode", 36, &cancel);
    assert!(latest.is_some());
}

#[test]
#[ignore]
fn real_cursor_normal_buffer_scrollback_handles_cjk_wrapping_quotes_and_repeats() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let socket = format!("corral-nav-accept-cursor-{}-{nanos}", std::process::id());
    std::env::set_var("CORRAL_TMUX_SOCKET", &socket);
    let _guard = PrivateSocketGuard {
        socket: socket.clone(),
        tmp_dir: None,
    };

    let tmux_sess = "corral-cursor-accept01";
    // Real tmux normal-buffer (`alternate_on = 0`) pane at width 60 with wrapped Chinese prompts,
    // quoted assistant prose, and repeated "继续" prompts!
    let script = concat!(
        "printf '> 第一轮：这是一条很长很长很长很长很长很长会自动换行的中文提问用于验证宽度计算\\n';",
        "for i in $(seq 1 25); do printf 'assistant turn 0 line %d quoting 继续 inside prose\\n' $i; done;",
        "printf '> 继续\\n';",
        "for i in $(seq 1 25); do printf 'assistant turn 1 line %d marker_cursor_1\\n' $i; done;",
        "printf '> 第三轮：验证普通缓冲区的重复提示词定位\\n';",
        "for i in $(seq 1 25); do printf 'assistant turn 2 line %d marker_cursor_2\\n' $i; done;",
        "printf '> 继续\\n';",
        "for i in $(seq 1 25); do printf 'assistant turn 3 line %d marker_cursor_3\\n' $i; done;",
        "sleep 60"
    );
    let status = Command::new("tmux")
        .args([
            "-L",
            &socket,
            "new-session",
            "-d",
            "-s",
            tmux_sess,
            "-x",
            "60",
            "-y",
            "20",
            "/bin/sh",
            "-c",
            script,
        ])
        .status()
        .unwrap();
    assert!(status.success(), "failed spawning normal-buffer tmux pane");

    for _ in 0..30 {
        std::thread::sleep(Duration::from_millis(80));
        if tmux_capture(&socket, tmux_sess, false).contains("marker_cursor_3") {
            break;
        }
    }

    let cancel = AtomicBool::new(false);
    // 1) Long wrapped CJK prompt at top of scrollback
    let req0 = PromptJumpRequest {
        tmux_name: tmux_sess,
        runtime: "cursor",
        prompt_text: "第一轮：这是一条很长很长很长很长很长很长会自动换行的中文提问用于验证宽度计算",
        pane_height: 20,
        occurrence: 0,
        total: 1,
        prompt_ordinal: Some(0),
        prompt_count: Some(4),
        prompt_texts: None,
        allow_escape: true,
    };
    let res0 = jump_to_prompt(&req0, &cancel);
    match res0 {
        PromptJumpResult::Found {
            history_offset,
            raw_ansi,
            ..
        } => {
            println!("[REAL CURSOR NORMAL-BUF PASS] wrapped CJK ord=0 offset={history_offset}");
            assert!(
                history_offset > 50,
                "expected offset in scrollback, got {history_offset}"
            );
            let top_line = raw_ansi.lines().next().unwrap_or("");
            assert!(
                top_line.contains("第一轮："),
                "wrapped CJK prompt did not land on top line! top={top_line:?}"
            );
        }
        other => panic!("normal-buffer CJK jump failed: {other:?}"),
    }

    // 2) Repeated "继续" #0 vs #1 — MUST ignore the 25 quoted "继续" inside assistant prose!
    for (occ, expected_marker) in [(0usize, "marker_cursor_1"), (1usize, "marker_cursor_3")] {
        let req_rep = PromptJumpRequest {
            tmux_name: tmux_sess,
            runtime: "cursor",
            prompt_text: "继续",
            pane_height: 20,
            occurrence: occ,
            total: 2,
            prompt_ordinal: None,
            prompt_count: None,
            prompt_texts: None,
            allow_escape: true,
        };
        match jump_to_prompt(&req_rep, &cancel) {
            PromptJumpResult::Found {
                history_offset,
                raw_ansi,
                ..
            } => {
                println!(
                    "[REAL CURSOR NORMAL-BUF PASS] repeated '继续' occ={occ} offset={history_offset}"
                );
                let top_line = raw_ansi.lines().next().unwrap_or("");
                assert!(
                    top_line.contains("> 继续"),
                    "repeated '继续' occ={occ} did not land on '> 继续'! top={top_line:?}"
                );
                assert!(
                    raw_ansi.contains(expected_marker),
                    "repeated '继续' occ={occ} landed on wrong occurrence (missing {expected_marker})!"
                );
            }
            other => panic!("normal-buffer repeated jump occ={occ} failed: {other:?}"),
        }
    }
}
