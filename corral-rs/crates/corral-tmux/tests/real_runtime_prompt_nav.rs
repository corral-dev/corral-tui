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
    let tmp_dir = std::env::temp_dir().join(format!("corral-pi-accept-{nanos}"));
    std::fs::create_dir_all(&tmp_dir).unwrap();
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
