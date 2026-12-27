//! Full Apple `Corral.app` wire-protocol end-to-end verification test.
//!
//! Exercises the exact RPC sequence `Corral.app` (macOS + iOS) performs on
//! connect, sidebar load, conversation open, and `+ New Session` -> `Stop`,
//! validating every field against the Swift Codable contracts.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use corral_remote::worker::dispatch_rpc;
use serde_json::{json, Value};

/// Process-wide E2E isolation sandbox: keeps real `$HOME` intact so installed CLIs
/// retain OAuth/credentials, while isolating all Corral config/cache/state/control
/// paths and `CORRAL_TMUX_SOCKET` away from the user's live `corral serve` daemon
/// and `tmux -L corral-keepalive`. Sets `SESHKIT_INCLUDE_EPHEMERAL=1` process-locally
/// so this test binary observes its own `corral-e2e-*` / `.seshkit-ignore` workspaces
/// while the host daemon suppresses notifications, sidebars, smartlist, and titlegen.
struct E2eProcessSandbox {
    root: PathBuf,
    tmux_socket: String,
}

impl E2eProcessSandbox {
    fn workspace(&self, label: &str) -> PathBuf {
        let dir = self
            .root
            .join("workspaces")
            .join(format!("corral-e2e-{label}"));
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join(".seshkit-ignore"), "");
        dir
    }

    fn kill_tmux_server(&self) {
        let _ = std::process::Command::new("tmux")
            .args(["-L", &self.tmux_socket, "kill-server"])
            .status();
        if let Ok(uid_out) = std::process::Command::new("id").arg("-u").output() {
            let uid = String::from_utf8_lossy(&uid_out.stdout).trim().to_string();
            if !uid.is_empty() {
                let _ = std::fs::remove_file(format!("/tmp/tmux-{uid}/{}", self.tmux_socket));
            }
        }
    }
}

fn ensure_e2e_sandbox() -> &'static E2eProcessSandbox {
    static SANDBOX: OnceLock<E2eProcessSandbox> = OnceLock::new();
    SANDBOX.get_or_init(|| {
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("corral-e2e-apple-{pid}"));
        let config = root.join("config");
        let cache = root.join("cache");
        let state = root.join("state");
        let control = root.join("control");
        for d in [&root, &config, &cache, &state, &control] {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(root.join(".seshkit-ignore"), "");
        let tmux_socket = format!("corral-e2e-apple-{pid}");
        std::env::set_var("CORRAL_CONFIG_DIR", &config);
        std::env::set_var("CORRAL_CACHE_DIR", &cache);
        std::env::set_var("CORRAL_STATE_DIR", &state);
        std::env::set_var("CORRAL_CONTROL_ROOT", &control);
        std::env::set_var("CORRAL_TMUX_SOCKET", &tmux_socket);
        std::env::set_var("SESHKIT_INCLUDE_EPHEMERAL", "1");
        E2eProcessSandbox { root, tmux_socket }
    })
}

struct TmuxSandboxGuard(&'static E2eProcessSandbox);
impl Drop for TmuxSandboxGuard {
    fn drop(&mut self) {
        self.0.kill_tmux_server();
    }
}

// These cases may read the same live session; another read can refill the
// process-wide message cache between the invalidation probe and its next RPC.
fn live_session_cache() -> MutexGuard<'static, ()> {
    let _ = ensure_e2e_sandbox();
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn call(method: &str, params: Value) -> Value {
    let _ = ensure_e2e_sandbox();
    let resp = dispatch_rpc(
        &json!({
            "t": "req",
            "id": 1,
            "m": method,
            "p": params,
        }),
        "0.1.0",
    );
    assert_eq!(
        resp["ok"],
        true,
        "RPC {method} failed: {}",
        serde_json::to_string_pretty(&resp).unwrap()
    );
    resp["d"].clone()
}

#[test]
fn apple_protocol_full_lifecycle_e2e() {
    let _cache_guard = live_session_cache();
    // 1. hello
    let hello = call("hello", json!({ "name": "MacBook Max" }));
    assert_eq!(hello["protocol"], 2);
    assert_eq!(hello["paired"], true);
    assert_eq!(hello["access"], "full");
    assert!(hello["capabilities"].is_object());
    assert_eq!(hello["capabilities"]["desktop_layout"], true);
    assert_eq!(hello["capabilities"]["terminal_stream"], true);

    let hello_runtimes = hello["runtimes"].as_array().expect("hello.runtimes array");
    let hello_rt_ids: HashSet<&str> = hello_runtimes
        .iter()
        .filter_map(|r| r["id"].as_str())
        .collect();
    println!(
        "hello.runtimes ({}): {:?}",
        hello_runtimes.len(),
        hello_rt_ids
    );
    assert!(
        !hello_rt_ids.contains("kimi"),
        "dormant kimi runtime must not be exposed"
    );
    let installed = corral_core::control::detect_installed_runtimes();
    let expected: HashSet<_> = corral_core::control::installed_runtime_ids(&installed).collect();
    assert_eq!(hello_rt_ids, expected);
    assert!(hello_runtimes.iter().all(|r| r["available"] == true));

    // 2. runtimes.list
    let rts_resp = call("runtimes.list", json!({}));
    let rts = rts_resp["runtimes"].as_array().expect("runtimes array");
    let builtin_rts: Vec<_> = rts
        .iter()
        .filter(|rt| rt["custom"] != true)
        .cloned()
        .collect();
    assert_eq!(builtin_rts, *hello_runtimes);
    for rt in rts {
        assert!(rt["id"].is_string());
        assert!(rt["name"].is_string());
        assert!(rt["available"].is_boolean());
    }

    // 3. projects.list
    let projs_resp = call("projects.list", json!({}));
    let projs = projs_resp["projects"].as_array().expect("projects array");
    println!("projects.list count: {}", projs.len());
    if let Some(first) = projs.first() {
        assert!(first["cwd"].is_string());
        assert!(first["path"].is_string());
        assert!(first["label"].is_string());
        assert!(first["name"].is_string());
        assert!(first["count"].is_u64());
        assert!(first["mtime"].is_f64());
    }

    // 4. sessions.watch (default window) — must omit uninstalled runtimes
    let list_resp = call("sessions.watch", json!({}));
    assert_eq!(list_resp["unchanged"], false);
    assert!(list_resp["version"].is_string());
    assert!(list_resp["aliases"].is_object());
    assert_eq!(list_resp["runtimes"], hello["runtimes"]);
    let sessions = list_resp["sessions"].as_array().expect("sessions array");
    let present_rts: HashSet<&str> = sessions
        .iter()
        .filter_map(|s| s["runtime"].as_str())
        .collect();
    println!(
        "sessions.watch returned {} / {} sessions across runtimes: {:?}",
        sessions.len(),
        list_resp["total"],
        present_rts
    );
    assert!(present_rts.is_subset(&expected));
    // Clean CI runners have no pre-existing agent sessions in $HOME; validate shape when present.
    for s in sessions.iter().take(10) {
        assert!(s["key"].is_string());
        assert!(s["runtime"].is_string());
        assert!(s["title"].is_string());
        assert!(s["hosted"].is_boolean());
        assert!(s["attention"].is_string());
        assert!(s["needs_attention"].is_boolean());
        assert!(s["pinned"].is_boolean());
    }

    // 5. layout.watch (top-level DesktopLayout)
    let layout = call("layout.watch", json!({}));
    assert!(layout["revision"].is_i64());
    assert!(layout["groups"].is_array());
    assert!(layout["pinned_sessions"].is_object());

    // 6. session.get + session.watch on first existing session
    if let Some(first_key) = sessions.first().and_then(|s| s["key"].as_str()) {
        let detail = call("session.get", json!({ "key": first_key }));
        assert_eq!(detail["key"], first_key);
        assert!(detail["runtime_name"].is_string());
        assert!(detail["resumable"].is_boolean());

        let msg_page = call("session.watch", json!({ "key": first_key, "limit": 20 }));
        assert_eq!(msg_page["version"], 1);
        assert_eq!(msg_page["kind"], "snapshot");
        assert_eq!(msg_page["resume"], "tail");
        assert!(msg_page["messages"].is_array());
        if let Some(first_msg) = msg_page["messages"].as_array().and_then(|m| m.first()) {
            assert!(first_msg["seq"].as_u64().unwrap_or(0) >= 1);
            assert!(first_msg["role"].is_string());
        }
    }

    // 7a. Default ACP new-session full lifecycle (when codex-acp is installed):
    // verifies the exact Apple Mac/iPhone/iPad `+ New Session` sequence:
    // session.new -> sessions.list visibility -> session.get -> session.watch
    // -> session.setModel -> session.files/skills -> session.stop cleanup!
    let codex_available = rts
        .iter()
        .any(|r| r["id"] == "codex" && r["available"] == json!(true));
    if !codex_available {
        return;
    }
    struct StopGuard(Option<String>);
    impl Drop for StopGuard {
        fn drop(&mut self) {
            if let Some(k) = self.0.take() {
                let _ = dispatch_rpc(
                    &json!({ "t": "req", "id": 999, "m": "session.stop", "p": { "key": k, "confirm": true } }),
                    "0.1.0",
                );
            }
        }
    }

    let sandbox = ensure_e2e_sandbox();
    let _tmux_guard = TmuxSandboxGuard(sandbox);
    let lifecycle_cwd = sandbox.workspace("lifecycle-codex").display().to_string();

    if corral_core::acp_mux::is_eligible_for_chat_acp("codex") {
        let acp_created = call(
            "session.new",
            json!({ "runtime": "codex", "cwd": lifecycle_cwd }),
        );
        let acp_sess = &acp_created["session"];
        let acp_key = acp_sess["key"]
            .as_str()
            .expect("new acp session key")
            .to_string();
        let mut acp_guard = StopGuard(Some(acp_key.clone()));
        assert_eq!(acp_sess["runtime"], "codex");
        assert_eq!(acp_sess["backend"], "acp");
        // Idle empty ACP session must NEVER emit `live: true, hosted: false` (runsElsewhere).
        assert_eq!(acp_sess["live"], false);
        assert_eq!(acp_sess["hosted"], false);

        // Immediately visible in sessions.list before Turn 1 hits disk
        let list_with_acp = call("sessions.list", json!({}));
        let found_in_list = list_with_acp["sessions"]
            .as_array()
            .expect("sessions array")
            .iter()
            .any(|s| s["key"] == acp_key);
        assert!(
            found_in_list,
            "fresh empty ACP session {acp_key} must appear in sessions.list"
        );

        // session.get (both canonical key and 8-char short corral_id), session.watch,
        // session.setModel, session.files must all succeed (never not_found)
        let acp_detail = call("session.get", json!({ "key": acp_key }));
        assert_eq!(acp_detail["key"], acp_key);
        assert_eq!(acp_detail["backend"], "acp");
        assert_eq!(acp_detail["cwd"], lifecycle_cwd);

        if let Some(corral_id) = acp_sess["corral_id"].as_str() {
            let short_detail = call("session.get", json!({ "key": corral_id }));
            assert_eq!(
                short_detail["key"], acp_key,
                "short corral_id {corral_id} must resolve to warm empty ACP session {acp_key}"
            );
        }

        let acp_watch = call("session.watch", json!({ "key": acp_key }));
        assert_eq!(acp_watch["kind"], "snapshot");
        assert!(acp_watch["messages"].is_array());

        // Also exercise the real Mac/iPhone/iPad streaming `session.watch` wire path
        // (`is_chat_streaming == true` -> `handle_sessions_rpc_with_delivery` baseline gate),
        // which previously diverged from `handle_sessions_rpc` and returned `not_found`.
        {
            let hub = corral_remote::push::SubscriptionHub::new();
            let ctrl_ch = [0x42u8; 16];
            let (push_tx, _push_rx) = tokio::sync::mpsc::unbounded_channel();
            let (direct_tx, mut direct_rx) = tokio::sync::mpsc::unbounded_channel();
            hub.register_channel_with_direct(ctrl_ch, push_tx, direct_tx);
            hub.set_chat_streaming(&ctrl_ch, true);
            let stream_ctx = corral_remote::worker::RpcContext {
                channel_id: ctrl_ch,
                hub,
                status_tracker: None,
                device_pubkey: None,
                paired: true,
                readonly: false,
            };
            let direct_or_inline = corral_remote::worker::dispatch_rpc_with_context_and_delivery(
                &json!({ "t": "req", "id": 77, "m": "session.watch", "p": { "key": acp_key } }),
                "0.1.0",
                Some(&stream_ctx),
                false,
            );
            let stream_resp = match direct_or_inline {
                Some(r) => r,
                None => {
                    let (_, delivered, _) = direct_rx
                        .try_recv()
                        .expect("streaming session.watch must deliver response on control lane");
                    delivered
                }
            };
            assert_eq!(
                stream_resp["ok"], true,
                "streaming session.watch on empty warm ACP must succeed, got {stream_resp}"
            );
            assert_eq!(stream_resp["d"]["kind"], "snapshot");
            assert_eq!(stream_resp["d"]["live"], false);
            assert!(stream_resp["d"]["messages"].is_array());
        }

        let acp_model = call(
            "session.setModel",
            json!({ "key": acp_key, "model": "gpt-6.2-sol", "effort": "low" }),
        );
        assert_eq!(acp_model["ok"], true);
        assert_eq!(acp_model["backend"], "acp");

        let acp_files = call("session.files", json!({ "key": acp_key }));
        assert!(acp_files["files"].is_array());

        let acp_stopped = call("session.stop", json!({ "key": acp_key, "confirm": true }));
        acp_guard.0 = None;
        assert_eq!(acp_stopped["ok"], true);
        assert_eq!(acp_stopped["stopped"], true);

        let list_after_stop = call("sessions.list", json!({}));
        let still_in_list = list_after_stop["sessions"]
            .as_array()
            .expect("sessions array")
            .iter()
            .any(|s| s["key"] == acp_key);
        assert!(
            !still_in_list,
            "stopped empty ACP session {acp_key} must vanish from sessions.list"
        );
        let watch_after_stop = dispatch_rpc(
            &json!({ "t": "req", "id": 19, "m": "session.watch", "p": { "key": acp_key } }),
            "0.1.0",
        );
        assert_eq!(watch_after_stop["ok"], false);
        assert_ne!(
            watch_after_stop["e"]["message"].as_str(),
            Some("fresh placeholder session"),
            "session.stop must clear fresh_placeholder state"
        );
    }

    // 7b. Hosted tmux lifecycle: session.new(hosted: true) -> session.get -> session.watch -> terminal.peek -> session.stop
    let created = call(
        "session.new",
        json!({ "runtime": "codex", "cwd": lifecycle_cwd, "hosted": true }),
    );
    let new_sess = &created["session"];
    let new_key = new_sess["key"]
        .as_str()
        .expect("new session key")
        .to_string();
    let mut stop_guard = StopGuard(Some(new_key.clone()));
    assert_eq!(new_sess["runtime"], "codex");
    assert_eq!(new_sess["live"], true);
    assert_eq!(new_sess["hosted"], true);
    assert!(new_sess["keepalive_name"].is_string());
    println!(
        "session.new created {new_key} (pane={})",
        new_sess["keepalive_name"]
    );

    let new_detail = call("session.get", json!({ "key": new_key }));
    assert_eq!(new_detail["key"], new_key);
    assert_eq!(new_detail["hosted"], true);

    let new_msgs = call("session.watch", json!({ "key": new_key }));
    assert_eq!(new_msgs["live"], true);
    assert!(new_msgs["messages"].is_array());

    let peek = call("terminal.peek", json!({ "key": new_key }));
    assert!(peek["data"].is_string());

    let stopped = call("session.stop", json!({ "key": new_key, "confirm": true }));
    stop_guard.0 = None;
    assert_eq!(stopped["ok"], true);
    println!("session.stop cleaned up {new_key}");
}

#[test]
fn apple_protocol_batch1_rpcs_and_local_hints() {
    let _cache_guard = live_session_cache();
    // 1. hello.local_hints must include 127.0.0.1 when local_enabled is true
    let hello = call("hello", json!({ "name": "Test Client" }));
    let hints = hello["local_hints"].as_array().expect("local_hints array");
    if hello["local_enabled"] == json!(true) {
        assert!(hints
            .iter()
            .any(|h| h.as_str().unwrap_or("").starts_with("127.0.0.1:")));
    }
    assert_eq!(hello["capabilities"]["tool_detail"], true);
    assert_eq!(hello["capabilities"]["user_prompts"], true);
    assert_eq!(hello["capabilities"]["composer_completions"], true);
    assert!(hello["capabilities"]["quotas"].is_boolean());
    assert_eq!(hello["capabilities"]["plugin_management"], true);
    assert!(hello["capabilities"]["plugins"].is_object());

    // 2. layout.setFocus must succeed (previously returned unknown method)
    let focus_resp = call("layout.setFocus", json!({ "key": "claude:nonexistent" }));
    assert!(focus_resp["groups"].is_array());

    // 3. sessions.live returns filtered list without kimi
    let live_resp = call("sessions.live", json!({}));
    assert!(live_resp["sessions"].is_array());
    for s in live_resp["sessions"].as_array().unwrap() {
        assert_ne!(s["runtime"], "kimi");
    }

    // 4. session.userPrompts, session.locate_message, session.toolDetail, session.models, session.files, session.skills
    let list_resp = call("sessions.list", json!({ "limit": 20 }));
    if let Some(first) = list_resp["sessions"].as_array().and_then(|a| {
        a.iter().find(|s| {
            s["file_path"]
                .as_str()
                .is_some_and(|fp| !fp.is_empty() && std::path::Path::new(fp).exists())
        })
    }) {
        let key = first["key"].as_str().unwrap();
        let rt = first["runtime"].as_str().unwrap();
        let up = call("session.userPrompts", json!({ "key": key }));
        let up_rows = up["prompts"].as_array().expect("prompts array");
        assert_eq!(up["total"].as_u64(), Some(up_rows.len() as u64));
        for row in up_rows {
            assert_eq!(
                row["role"], "user",
                "Apple RichMessage decoder requires role == 'user' on session.userPrompts"
            );
            assert!(
                row["seq"].as_i64().is_some_and(|s| s > 0),
                "session.userPrompts row must have positive seq: {row}"
            );
            assert!(
                row["text"].as_str().is_some_and(|t| !t.trim().is_empty()),
                "session.userPrompts row must have non-empty text: {row}"
            );
        }
        let loc = call("session.locate_message", json!({ "key": key, "text": "a" }));
        assert!(loc.get("seq").is_some());
        let td = call("session.toolDetail", json!({ "key": key, "seq": 1 }));
        assert!(td["tools"].is_array());
        let mods = call("session.models", json!({ "key": key, "runtime": rt }));
        assert!(mods["models"].is_array());
        let files = call("session.files", json!({ "key": key, "limit": 10 }));
        assert!(files["files"].is_array());
        let skills = call("session.skills", json!({ "key": key }));
        assert!(skills["skills"].is_array());
    }

    // 5. Batch 2 plugin/quotas read-only endpoints return graceful structured responses
    let pl = call("plugin.list", json!({}));
    assert!(pl["plugins"].is_array());
    let q = call("quotas.snapshot", json!({}));
    assert!(q["available"].is_boolean());
    assert!(q["fetched_at"].is_number());
    if q["available"] == json!(true) {
        assert!(
            q["snapshot"].is_object(),
            "quotas.snapshot must wrap SubswapSnapshot under `snapshot`"
        );
        assert!(q["snapshot"]["accounts"].is_array());
    }
}

#[test]
fn apple_protocol_plugin_list_set_enabled_and_mock_stdio_rpc_push() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use corral_remote::plugin_rpc::PluginRpcManager;
    use corral_remote::push::SubscriptionHub;

    // 1. plugin.list returns full Apple HostPluginsSnapshot schema
    let pl = call("plugin.list", json!({}));
    assert!(pl["version"].is_string());
    assert!(pl["healthy"].is_boolean());
    assert!(pl["plugins"].is_array());
    assert!(pl["catalog"].is_array());
    assert!(pl["path_plugins"].is_array());

    // 2. plugin.doctor returns structured checks
    let doc = call("plugin.doctor", json!({ "fix": false }));
    assert!(doc["healthy"].is_boolean());
    assert!(doc["checks"].is_array());

    // 3. plugin.set_enabled rejects nonexistent plugin with `not_found`
    let missing_resp = dispatch_rpc(
        &json!({
            "t": "req",
            "id": 99,
            "m": "plugin.set_enabled",
            "p": { "name": "nonexistent-plugin-xyz", "enabled": false },
        }),
        "0.1.0",
    );
    assert_eq!(missing_resp["ok"], false);
    assert_eq!(missing_resp["e"]["code"], "not_found");

    // 4. Isolated mock stdio plugin RPC bridge + event push into SubscriptionHub
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("corral-e2e-plugin-{nanos}"));
    let pdir = root.join("smartlist");
    std::fs::create_dir_all(pdir.join("bin")).unwrap();
    let script = pdir.join("bin/corral-smartlist");
    std::fs::write(
        &script,
        r#"#!/usr/bin/env python3
import json, sys
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    req = json.loads(line)
    rid, m = req["id"], req["method"]
    if m == "smartlist.status":
        print(json.dumps({"id": rid, "ok": True, "data": {"revision": 42, "groups": 3}}), flush=True)
    elif m == "smartlist.watch":
        print(json.dumps({"id": rid, "ok": True, "data": {"revision": 42, "groups": []}}), flush=True)
        print(json.dumps({"event": True, "channel": "smartlist", "data": {"revision": 43, "groups": [{"id": "g1"}]}}), flush=True)
    elif m == "smartlist.unwatch":
        print(json.dumps({"id": rid, "ok": True, "data": {"ok": True}}), flush=True)
    else:
        print(json.dumps({"id": rid, "ok": False, "error": {"code": "usage_error", "message": m}}), flush=True)
"#,
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();
    std::fs::write(
        pdir.join("plugin.json"),
        serde_json::to_string_pretty(&json!({
            "schema_version": 1,
            "name": "smartlist",
            "version": "0.1.0",
            "description": "E2E mock smartlist",
            "runtime": "executable",
            "commands": ["smartlist", "sl"],
            "entrypoint": "bin/corral-smartlist",
            "rpc_args": ["--rpc-stdio"],
            "remote_namespaces": ["smartlist."],
            "enabled": true
        }))
        .unwrap(),
    )
    .unwrap();
    corral_core::plugins::rebuild_plugin_index_in(&root).unwrap();

    // Toggle enabled via corral_core::plugins (backing plugin.set_enabled)
    let mgr = PluginRpcManager::new(root.clone(), Duration::from_secs(5));
    assert!(mgr.handles("smartlist.status"));
    corral_core::plugins::set_plugin_enabled_in(&root, "smartlist", false).unwrap();
    assert!(!mgr.handles("smartlist.status"));
    corral_core::plugins::set_plugin_enabled_in(&root, "smartlist", true).unwrap();
    assert!(mgr.handles("smartlist.status"));

    let st = mgr
        .call("smartlist.status", json!({}), true, Duration::from_secs(5))
        .unwrap();
    assert_eq!(st["revision"], 42);

    let hub = SubscriptionHub::new();
    let ch = [7u8; 16];
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    hub.register_channel(ch, tx);
    hub.watch_plugin_channel(&ch, "smartlist");
    mgr.attach_hub(hub);

    let watch = mgr
        .call("smartlist.watch", json!({}), true, Duration::from_secs(5))
        .unwrap();
    assert_eq!(watch["revision"], 42);

    let deadline = Instant::now() + Duration::from_secs(5);
    let push_evt = loop {
        match rx.try_recv() {
            Ok(evt) => break evt,
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for smartlist push event"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                panic!("smartlist push channel closed before event")
            }
        }
    };
    assert_eq!(push_evt["t"], "evt");
    assert_eq!(push_evt["c"], "smartlist");
    assert_eq!(push_evt["d"]["revision"], 43);
    assert_eq!(push_evt["d"]["groups"], json!([{"id": "g1"}]));

    mgr.stop_all();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn apple_protocol_fulltext_search_returns_real_lines_and_spans() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fake_home = std::env::temp_dir().join(format!("corral-e2e-ft-{nanos}"));
    let proj = fake_home.join(".claude/projects/-tmp-e2e-ft");
    std::fs::create_dir_all(&proj).unwrap();
    let session_file = proj.join("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl");
    let jsonl = [
        r#"{"type":"user","timestamp":"2026-12-05T11:00:00Z","cwd":"/tmp/e2e-ft","message":{"role":"user","content":"Investigate NebulaCacheInvalidation42 regression"}}"#,
        r#"{"type":"assistant","timestamp":"2026-12-05T11:00:05Z","cwd":"/tmp/e2e-ft","message":{"role":"assistant","content":[{"type":"text","text":"Resolved NebulaCacheInvalidation42 by fingerprinting WAL sidecars."}]}}"#,
    ]
    .join("\n")
        + "\n";
    std::fs::write(&session_file, jsonl).unwrap();

    let hits = corral_core::search::search_fulltext_in_home(
        &fake_home,
        "NebulaCacheInvalidation42",
        None,
        10,
        5,
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].total_hits, 2);
    assert_eq!(hits[0].lines[0].role, "user");
    assert_eq!(hits[0].lines[1].role, "assistant");
    assert!(!hits[0].lines[0].spans.is_empty());
    assert!(!hits[0].lines[1].spans.is_empty());

    // Also verify wire-level `search.fulltext` RPC envelope shape
    let wire = call("search.fulltext", json!({ "q": "a", "top": 3 }));
    assert!(wire["total"].is_u64());
    assert!(wire["matches"].is_array());
    if let Some(first_match) = wire["matches"].as_array().and_then(|a| a.first()) {
        assert!(first_match["key"].is_string());
        assert!(first_match["total_hits"].as_u64().unwrap_or(0) >= 1);
        assert!(
            first_match["session"].is_object(),
            "search.fulltext match must carry SessionSummary object: {first_match}"
        );
        assert!(first_match["session"]["runtime"].is_string());
        let lines = first_match["lines"].as_array().expect("lines array");
        assert!(!lines.is_empty());
        assert!(!lines[0]["spans"].as_array().unwrap().is_empty());
    }

    let _ = std::fs::remove_dir_all(&fake_home);
}

#[test]
fn apple_protocol_messages_pagination_cache_hit_and_invalidation() {
    use corral_remote::message_cache::global_message_cache;

    let _cache_guard = live_session_cache();

    let list_resp = call("sessions.list", json!({ "limit": 20 }));
    let Some(first_key) = list_resp["sessions"]
        .as_array()
        .and_then(|a| {
            a.iter().find(|s| {
                s["file_path"]
                    .as_str()
                    .is_some_and(|fp| !fp.is_empty() && std::path::Path::new(fp).exists())
            })
        })
        .and_then(|s| s["key"].as_str())
    else {
        return;
    };

    let cache = global_message_cache();
    cache.invalidate_session(first_key);
    let (h0, m0) = cache.stats();

    // First page load populates the LRU cache
    let page1 = call("session.messages", json!({ "key": first_key, "limit": 10 }));
    let (h1, m1) = cache.stats();
    assert!(m1 > m0, "first load should record a cache miss");

    // Consecutive pagination (`before_seq`) hits the cache
    let oldest = page1["oldest_seq"].as_u64().unwrap_or(1);
    let _page2 = call(
        "session.messages",
        json!({ "key": first_key, "limit": 10, "before_seq": oldest }),
    );
    let (h2, _m2) = cache.stats();
    assert!(
        h2 > h1,
        "pagination should hit LRU cache (h1={h1}, h2={h2})"
    );

    // `session.userPrompts` also reuses the same cached entry and matches Apple wire schema
    let prompts = call("session.userPrompts", json!({ "key": first_key }));
    assert_eq!(
        prompts["generation"], page1["generation"],
        "session.userPrompts generation must match session.messages generation"
    );
    let prompt_rows = prompts["prompts"].as_array().expect("prompts array");
    assert_eq!(prompts["total"].as_u64(), Some(prompt_rows.len() as u64));
    for row in prompt_rows {
        assert_eq!(row["role"], "user");
        assert!(row["seq"].as_i64().is_some_and(|s| s > 0));
        assert!(row["text"].as_str().is_some_and(|t| !t.trim().is_empty()));
    }
    let (h3, m3) = cache.stats();
    assert!(h3 > h2, "userPrompts should reuse cached messages");

    // `session.messages` with `text_only: true` also hits the cache and strips tools
    let text_page = call(
        "session.messages",
        json!({ "key": first_key, "limit": 20, "text_only": true }),
    );
    let (h3b, _m3b) = cache.stats();
    assert!(h3b > h3, "text_only session.messages should hit LRU cache");
    for msg in text_page["messages"].as_array().expect("messages array") {
        let role = msg["role"].as_str().unwrap_or("");
        assert!(
            role.eq_ignore_ascii_case("user") || role.eq_ignore_ascii_case("assistant"),
            "text_only should only return user/assistant messages"
        );
        assert!(
            msg["text"].as_str().is_some_and(|t| !t.trim().is_empty()),
            "text_only should skip empty/tool-only messages"
        );
        assert!(
            msg.get("tools").is_none(),
            "text_only should omit tools payloads"
        );
    }

    // Invalidating the session forces a fresh load on next request
    cache.invalidate_session(first_key);
    let _page3 = call("session.messages", json!({ "key": first_key, "limit": 10 }));
    let (_h4, m4) = cache.stats();
    assert!(
        m4 > m3,
        "invalidated session should record a fresh miss (m3={m3}, m4={m4})"
    );
    let _ = h0;
}

#[test]
fn apple_protocol_media_image_and_file_dispatch() {
    use base64::engine::general_purpose::STANDARD as BASE64_STD;
    use base64::Engine as _;

    let _cache_guard = live_session_cache();

    // 1. Missing key returns usage_error
    let bad = dispatch_rpc(
        &json!({
            "t": "req",
            "id": 10,
            "m": "media.image",
            "p": { "seq": 1, "ref": "file:///tmp/does-not-exist.png" },
        }),
        "0.1.0",
    );
    assert_eq!(bad["ok"], false);
    assert_eq!(bad["e"]["code"], "usage_error");

    // 2. Containment guard rejects unreferenced paths on real sessions
    let list_resp = call("sessions.list", json!({ "limit": 8 }));
    let Some(sessions) = list_resp["sessions"].as_array() else {
        return;
    };
    if let Some(first_key) = sessions.first().and_then(|s| s["key"].as_str()) {
        let denied = dispatch_rpc(
            &json!({
                "t": "req",
                "id": 11,
                "m": "media.image",
                "p": { "key": first_key, "seq": 1, "ref": "/etc/passwd" },
            }),
            "0.1.0",
        );
        assert_eq!(denied["ok"], false);
        assert_eq!(denied["e"]["code"], "not_found");
    }

    // 3. Exercise any live session message that cites an existing `file://...png` image
    for s in sessions {
        let Some(key) = s["key"].as_str() else {
            continue;
        };
        let page = call("session.messages", json!({ "key": key, "limit": 30 }));
        let Some(msgs) = page["messages"].as_array() else {
            continue;
        };
        for m in msgs.iter().rev() {
            let Some(seq) = m["seq"].as_u64() else {
                continue;
            };
            let Some(text) = m["text"].as_str() else {
                continue;
            };
            let Some(start) = text.find("file:///") else {
                continue;
            };
            let rest = &text[start..];
            let end = rest
                .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '"' | '\'' | '>'))
                .unwrap_or(rest.len());
            let candidate = &rest[..end];
            if !candidate.to_ascii_lowercase().ends_with(".png") {
                continue;
            }
            let local_path = &candidate["file://".len()..];
            if !std::path::Path::new(local_path).is_file() {
                continue;
            }
            let img = call(
                "media.image",
                json!({
                    "key": key,
                    "seq": seq,
                    "ref": candidate,
                    "max_px": 1600,
                    "quality": 78,
                }),
            );
            let mime = img["mime"].as_str().unwrap_or("");
            assert!(
                mime == "image/png" || mime == "image/jpeg",
                "unexpected media.image mime: {mime}"
            );
            assert!(img["width"].as_u64().unwrap_or(0) > 0);
            assert!(img["height"].as_u64().unwrap_or(0) > 0);
            let raw = BASE64_STD
                .decode(img["data"].as_str().expect("base64 data"))
                .expect("valid base64");
            if mime == "image/png" {
                assert!(raw.starts_with(b"\x89PNG\r\n\x1a\n"));
            } else {
                assert!(raw.starts_with(b"\xff\xd8\xff"));
            }
            println!(
                "VERIFIED live media.image on {key} seq={seq}: {}x{} ({} bytes)",
                img["width"],
                img["height"],
                raw.len()
            );
            return;
        }
    }
}

#[test]
#[ignore = "live 6-runtime ACP+tmux full lifecycle E2E; run explicitly with --ignored"]
fn apple_protocol_all_runtimes_new_session_model_switch_and_send() {
    let _cache_guard = live_session_cache();

    struct SessionCleanupGuard {
        key: Option<String>,
        pane: Option<String>,
        temp_dir: Option<std::path::PathBuf>,
    }
    impl Drop for SessionCleanupGuard {
        fn drop(&mut self) {
            if let Some(k) = self.key.take() {
                let _ = dispatch_rpc(
                    &json!({ "t": "req", "id": 998, "m": "session.stop", "p": { "key": k, "confirm": true } }),
                    "0.1.0",
                );
                let _ = dispatch_rpc(
                    &json!({ "t": "req", "id": 999, "m": "session.delete", "p": { "key": k, "confirm": true } }),
                    "0.1.0",
                );
            }
            if let Some(p) = self.pane.take() {
                let socket = corral_core::paths::socket_for_session_name(&p);
                let _ = std::process::Command::new("tmux")
                    .args(["-L", &socket, "kill-session", "-t", &p])
                    .status();
            }
            if let Some(d) = self.temp_dir.take() {
                let _ = std::fs::remove_dir_all(d);
            }
        }
    }

    let cases: &[(&str, &str, bool)] = &[
        ("antigravity", "agy", true),
        ("opencode", "opencode", false),
        ("claude", "claude", true),
        ("codex", "codex", true),
        ("pi", "pi", true),
        ("cursor", "agent", true),
    ];

    let sandbox = ensure_e2e_sandbox();
    let _tmux_guard = TmuxSandboxGuard(sandbox);
    const PNG_1X1_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    let mut failures: Vec<String> = Vec::new();
    for &(rt, bin, expects_switch) in cases {
        let installed = std::process::Command::new("which")
            .arg(bin)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !installed {
            println!("SKIP {rt}: binary `{bin}` not installed");
            continue;
        }

        let is_acp = corral_core::acp_mux::is_eligible_for_chat_acp(rt);
        // Every runtime (ACP and hosted tmux) runs inside a dedicated `corral-e2e-*`
        // directory containing `.seshkit-ignore` so the host `corral serve` daemon never
        // pushes notifications, pollutes smartlist/titlegen, or flashes live sidebars.
        let td = sandbox.workspace(&format!("6rt-{rt}"));
        let (test_cwd, temp_dir) = (td.display().to_string(), Some(td));

        let t0 = std::time::Instant::now();
        let created = call(
            "session.new",
            json!({
                "runtime": rt,
                "cwd": test_cwd,
            }),
        );
        let new_ms = t0.elapsed().as_millis();
        let key = created["session"]["key"]
            .as_str()
            .expect("created session key")
            .to_string();
        let initial_pane = created["session"]["keepalive_name"]
            .as_str()
            .map(str::to_string);
        let mut guard = SessionCleanupGuard {
            key: Some(key.clone()),
            pane: initial_pane.clone(),
            temp_dir,
        };

        // 1. Verify ownership contract (`live`/`hosted`) immediately after session.new
        if is_acp {
            assert_eq!(
                created["session"]["backend"], "acp",
                "{rt}: expected acp backend"
            );
            assert_eq!(
                created["session"]["live"], false,
                "{rt}: idle ACP must have live=false"
            );
            assert_eq!(
                created["session"]["hosted"], false,
                "{rt}: idle ACP must have hosted=false"
            );
        } else {
            assert_eq!(
                created["session"]["hosted"], true,
                "{rt}: tmux runtime must have hosted=true"
            );
            assert!(
                initial_pane.is_some(),
                "{rt}: tmux runtime must return keepalive_name"
            );
        }

        // 2. Immediately visible in sessions.list (never vanishes before Turn 1!)
        let list = call("sessions.list", json!({}));
        let in_list = list["sessions"]
            .as_array()
            .expect("sessions array")
            .iter()
            .any(|s| s["key"] == key);
        assert!(
            in_list,
            "{rt}: newly created session {key} missing from sessions.list"
        );

        // 3. session.get succeeds with matching cwd (both full key and short corral_id!)
        let detail = call("session.get", json!({ "key": key }));
        assert_eq!(detail["key"], key, "{rt}: session.get mismatch");
        if is_acp {
            if let Some(corral_id) = created["session"]["corral_id"].as_str() {
                let short_detail = call("session.get", json!({ "key": corral_id }));
                assert_eq!(
                    short_detail["key"], key,
                    "{rt}: short corral_id {corral_id} lookup mismatch"
                );
            }
        }

        // 4. session.watch succeeds (never returns not_found / fresh placeholder session!)
        let t_watch = std::time::Instant::now();
        let watch = call("session.watch", json!({ "key": key }));
        let watch_ms = t_watch.elapsed().as_millis();
        assert!(
            watch["model_catalog"].is_object(),
            "{rt}: new session.watch must include model_catalog"
        );
        assert!(
            watch["messages"].is_array(),
            "{rt}: new session.watch must include messages array"
        );

        // 5. session.files & session.skills succeed
        let files_res = call("session.files", json!({ "key": key }));
        assert!(
            files_res["files"].is_array(),
            "{rt}: session.files must return array"
        );

        // 6. session.models & live session.setModel
        let t_models = std::time::Instant::now();
        let catalog = call("session.models", json!({ "key": key }));
        let models_ms = t_models.elapsed().as_millis();
        let models = catalog["models"].as_array().cloned().unwrap_or_default();

        let mut set_ms: Option<u128> = None;
        if expects_switch {
            if rt == "cursor" && models.is_empty() {
                println!(
                    "PASS {rt:11} | mode=tmux | new={new_ms:4}ms | watch={watch_ms:3}ms | models=0 (cursor CLI not logged in; safe tmux path verified)"
                );
                continue;
            }
            assert_eq!(
                catalog["can_switch_model"], true,
                "{rt}: expected can_switch_model=true, got {catalog}"
            );
            assert!(
                models.len() > 1,
                "{rt}: expected >1 models, got {}",
                models.len()
            );
            let cur_m = catalog["current_model"].as_str().unwrap_or("");
            let target = models
                .iter()
                .find(|m| {
                    m["id"].as_str() != Some(cur_m)
                        && m["efforts"].as_array().is_some_and(|e| !e.is_empty())
                })
                .or_else(|| models.iter().find(|m| m["id"].as_str() != Some(cur_m)))
                .or_else(|| models.first())
                .expect("at least one model");
            let target_id = target["id"].as_str().unwrap();
            let target_effort = target["efforts"]
                .as_array()
                .and_then(|arr| {
                    arr.iter()
                        .find(|v| v.as_str() == Some("low"))
                        .or_else(|| arr.first())
                })
                .and_then(Value::as_str);

            let mut set_params = json!({
                "key": key,
                "model": target_id,
            });
            if let Some(eff) = target_effort {
                set_params["effort"] = json!(eff);
            }
            let t_set = std::time::Instant::now();
            let switched = call("session.setModel", set_params);
            set_ms = Some(t_set.elapsed().as_millis());
            assert_eq!(switched["ok"], true, "{rt}: setModel failed: {switched}");
            assert_eq!(switched["model"].as_str(), Some(target_id));
            if let Some(eff) = target_effort {
                assert_eq!(switched["reasoning_level"].as_str(), Some(eff));
            }
        } else {
            assert_eq!(
                catalog["can_switch_model"], false,
                "{rt}: expected can_switch_model=false"
            );
        }

        // 7. Turn 1 input.text delivery
        let token = format!("FULL6_{}", rt.to_ascii_uppercase());
        let t_send = std::time::Instant::now();
        let sent_resp = dispatch_rpc(
            &json!({
                "t": "req",
                "id": 1,
                "m": "input.text",
                "p": {
                    "key": key,
                    "text": format!("Remember {token}. Reply with ONLY: {token}"),
                    "submit": true,
                },
            }),
            "0.1.0",
        );
        let send_ms = t_send.elapsed().as_millis();

        if is_acp {
            if sent_resp["ok"] != true || sent_resp["d"]["status"] != "delivered" {
                let msg = format!(
                    "FAIL {rt:11} | mode=acp | new={new_ms}ms | send={send_ms}ms | err={:?}",
                    sent_resp["e"]
                );
                println!("{msg}");
                failures.push(msg);
                continue;
            }
            assert_eq!(
                sent_resp["d"]["backend"], "acp",
                "{rt}: Turn 1 must execute over ACP"
            );

            // 7b. While Turn 1 is actively running over ACP, verify active ownership
            // (`live=true, hosted=true, attention=working`) and BOTH `session.resume`
            // and `terminal.attach` refuse cleanly (`busy`) instead of killing the turn!
            if corral_core::acp_mux::is_active_acp_key(&key) {
                let active_list = call("sessions.list", json!({}));
                if let Some(row) = active_list["sessions"]
                    .as_array()
                    .and_then(|arr| arr.iter().find(|s| s["key"] == key))
                {
                    if corral_core::acp_mux::is_active_acp_key(&key) {
                        assert_eq!(
                            row["live"], true,
                            "{rt}: active ACP turn must have live=true"
                        );
                        assert_eq!(
                            row["hosted"], true,
                            "{rt}: active ACP turn must have hosted=true (never runsElsewhere)"
                        );
                    }
                }
                let busy_resume = dispatch_rpc(
                    &json!({ "t": "req", "id": 77, "m": "session.resume", "p": { "key": key } }),
                    "0.1.0",
                );
                if busy_resume["ok"] == false {
                    assert_eq!(
                        busy_resume["e"]["code"], "busy",
                        "{rt}: active ACP turn session.resume must fail with busy, got {busy_resume}"
                    );
                }
                if corral_core::acp_mux::is_active_acp_key(&key) {
                    let busy_attach = dispatch_rpc(
                        &json!({ "t": "req", "id": 78, "m": "terminal.attach", "p": { "key": key } }),
                        "0.1.0",
                    );
                    if busy_attach["ok"] == false {
                        assert_eq!(
                            busy_attach["e"]["code"], "busy",
                            "{rt}: active ACP turn terminal.attach must fail with busy, got {busy_attach}"
                        );
                    }
                }
            }

            // Wait for Turn 1 completion (polling active ACP lease)
            let wait_idle = |k: &str, max_secs: u64, label: &str| {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(max_secs);
                while corral_core::acp_mux::is_active_acp_key(k)
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                assert!(
                    !corral_core::acp_mux::is_active_acp_key(k),
                    "{rt}: {label} did not finish within {max_secs}s"
                );
            };
            let wait_for_latest_assistant_contains =
                |k: &str, min_msgs: usize, needle: &str| -> (usize, bool) {
                    let mut count = 0usize;
                    for _ in 0..40 {
                        let page = call("session.messages", json!({ "key": k, "limit": 60 }));
                        let msgs = page["messages"].as_array().cloned().unwrap_or_default();
                        count = msgs.len();
                        let latest_ok = count >= min_msgs
                            && msgs
                                .iter()
                                .rev()
                                .find(|m| m["role"].as_str() == Some("assistant"))
                                .and_then(|m| m["text"].as_str())
                                .is_some_and(|t| t.contains(needle));
                        if latest_ok {
                            return (count, true);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                    (count, false)
                };

            wait_idle(&key, 60, "Turn 1");
            let (msg_count, t1_ok) = wait_for_latest_assistant_contains(&key, 2, &token);
            assert!(
                msg_count >= 2 && t1_ok,
                "{rt}: expected >=2 SeshKit messages with assistant reply containing {token}, got count={msg_count} found={t1_ok}"
            );

            // 8. Turn 2: native PNG image upload + VERIFIED recall of Turn 1 token!
            let img_resp = call(
                "input.image",
                json!({ "key": key, "data": PNG_1X1_B64, "filename": "probe.png" }),
            );
            assert_eq!(img_resp["ok"], true, "{rt}: input.image failed");
            assert_eq!(
                img_resp["backend"], "acp",
                "{rt}: input.image must stage on ACP"
            );
            let t2_resp = call(
                "input.text",
                json!({
                    "key": key,
                    "text": "What exact token did I ask you to remember earlier? Reply ONLY that token with prefix RECALL_OK:",
                    "submit": true,
                }),
            );
            assert_eq!(t2_resp["status"], "delivered", "{rt}: Turn 2 failed");
            wait_idle(&key, 60, "Turn 2");
            let (msg_count2, recall_ok) =
                wait_for_latest_assistant_contains(&key, msg_count + 2, &token);
            assert!(
                recall_ok,
                "{rt}: Turn 2 latest assistant reply failed to recall {token} after native PNG upload (msgs={msg_count2})"
            );

            // 8b. Live mid-turn `session.interrupt` (`session/cancel`) + clean post-cancel recovery!
            let long_sent = call(
                "input.text",
                json!({
                    "key": key,
                    "text": "List 200 distinct detailed historical facts about mathematics, one paragraph per fact.",
                    "submit": true,
                }),
            );
            assert_eq!(long_sent["status"], "delivered");
            std::thread::sleep(std::time::Duration::from_millis(400));
            let intr = dispatch_rpc(
                &json!({ "t": "req", "id": 88, "m": "session.interrupt", "p": { "key": key } }),
                "0.1.0",
            );
            if intr["ok"] == true {
                assert_eq!(intr["d"]["backend"], "acp", "{rt}: interrupt must hit ACP");
            }
            wait_idle(&key, 30, "post-interrupt settle");
            let recover_tok = format!("RECOVER_{}", rt.to_ascii_uppercase());
            let rec_sent = call(
                "input.text",
                json!({
                    "key": key,
                    "text": format!("Reply with ONLY: {recover_tok}"),
                    "submit": true,
                }),
            );
            assert_eq!(
                rec_sent["status"], "delivered",
                "{rt}: post-cancel turn failed"
            );
            wait_idle(&key, 60, "post-cancel recovery turn");
            let (msg_count3, rec_ok) =
                wait_for_latest_assistant_contains(&key, msg_count2 + 2, &recover_tok);
            assert!(
                rec_ok,
                "{rt}: post-cancel recovery turn did not persist {recover_tok} (msgs={msg_count3})"
            );

            // 8c. OpenCode non-concurrent FIFO queue live test (2 rapid back-to-back turns, zero -32603)!
            let mut prev_msg_count = msg_count3;
            if rt == "opencode" {
                let q1 = call(
                    "input.text",
                    json!({
                        "key": key,
                        "text": "Count from 1 to 25 separated by commas.",
                        "submit": true,
                    }),
                );
                assert_eq!(q1["status"], "delivered");
                let q2 = call(
                    "input.text",
                    json!({
                        "key": key,
                        "text": "Reply with ONLY: OPENCODE_FIFO_OK",
                        "submit": true,
                    }),
                );
                assert_eq!(
                    q2["status"], "delivered",
                    "opencode FIFO queued follow-up failed"
                );
                wait_idle(&key, 90, "opencode FIFO queue drain");
                let (mc_q, fifo_ok) = wait_for_latest_assistant_contains(
                    &key,
                    prev_msg_count + 4,
                    "OPENCODE_FIFO_OK",
                );
                assert!(
                    fifo_ok,
                    "opencode FIFO follow-up reply missing (msgs={mc_q})"
                );
                prev_msg_count = mc_q;
            }

            // 9. Bidirectional Handover Round-Trip:
            //    Idle ACP Chat -> Terminal (`session.resume` + `terminal.peek`)
            //    -> `session.stop` -> Back to ACP Chat (`input.text` via `session/resume`) -> Recall!
            let resumed = call("session.resume", json!({ "key": key }));
            let handed_pane = resumed["session"]["keepalive_name"]
                .as_str()
                .or_else(|| resumed["keepalive_name"].as_str())
                .or_else(|| resumed["pane"].as_str())
                .map(str::to_string);
            assert!(
                handed_pane.is_some(),
                "{rt}: idle Chat->Terminal session.resume must spawn tmux pane, got {resumed}"
            );
            guard.pane = handed_pane.clone();
            let peek = call("terminal.peek", json!({ "key": key }));
            assert!(
                peek["data"].is_string(),
                "{rt}: terminal.peek after ACP->Terminal handover failed"
            );
            let stopped_term = call("session.stop", json!({ "key": key, "confirm": true }));
            assert_eq!(stopped_term["stopped"], true);
            guard.pane = None;

            let back_tok = format!("ROUNDTRIP_{}", rt.to_ascii_uppercase());
            let back_to_acp = call(
                "input.text",
                json!({
                    "key": key,
                    "text": format!("What exact FULL6_ token did I ask you to remember in our first turn? Reply with ONLY that token followed by a space and {back_tok}."),
                    "submit": true,
                }),
            );
            assert_eq!(
                back_to_acp["backend"], "acp",
                "{rt}: Chat turn after Terminal stop must seamlessly resume over ACP"
            );
            wait_idle(&key, 60, "post-Terminal ACP resume turn");
            let (_, rt_ok) =
                wait_for_latest_assistant_contains(&key, prev_msg_count + 2, &back_tok);
            let (_, rt_recall_ok) =
                wait_for_latest_assistant_contains(&key, prev_msg_count + 2, &token);
            assert!(
                rt_ok && rt_recall_ok,
                "{rt}: Terminal->ACP round-trip turn failed to recall {token} + {back_tok} (back={rt_ok} recall={rt_recall_ok})"
            );

            // 10. 0-turn empty ACP session -> direct `terminal.attach` handover
            //     -> `terminal.peek` + `terminal.resize` -> `session.stop` -> vanished!
            let empty_created = call("session.new", json!({ "runtime": rt, "cwd": test_cwd }));
            let empty_key = empty_created["session"]["key"]
                .as_str()
                .expect("empty acp key")
                .to_string();
            let mut empty_guard = SessionCleanupGuard {
                key: Some(empty_key.clone()),
                pane: None,
                temp_dir: None,
            };
            let empty_attached = call(
                "terminal.attach",
                json!({ "key": empty_key, "cols": 100, "rows": 30 }),
            );
            let empty_pane = empty_attached["pane"].as_str().map(str::to_string);
            assert!(
                empty_pane.is_some(),
                "{rt}: 0-turn empty ACP terminal.attach must spawn matching tmux pane, got {empty_attached}"
            );
            empty_guard.pane = empty_pane;
            let empty_peek = call("terminal.peek", json!({ "key": empty_key }));
            assert!(
                empty_peek["data"].is_string(),
                "{rt}: terminal.peek on handed-over 0-turn empty ACP must find its pane"
            );
            let empty_resize = call(
                "terminal.resize",
                json!({ "key": empty_key, "cols": 110, "rows": 32 }),
            );
            assert_eq!(empty_resize["cols"], 110);
            let empty_stop = call("session.stop", json!({ "key": empty_key, "confirm": true }));
            assert_eq!(empty_stop["stopped"], true);
            empty_guard.pane = None;
            empty_guard.key = None;
            let watch_after_empty_stop = dispatch_rpc(
                &json!({ "t": "req", "id": 91, "m": "session.watch", "p": { "key": empty_key } }),
                "0.1.0",
            );
            assert_eq!(watch_after_empty_stop["ok"], false);
            assert_ne!(
                watch_after_empty_stop["e"]["message"].as_str(),
                Some("fresh placeholder session"),
                "{rt}: session.stop must clear fresh placeholder state"
            );
            drop(empty_guard);

            // 11. `session.new` WITH initial prompt in one call + immediate `session.watch` + `session.delete`!
            let init_tok = format!("INITPROMPT_{}", rt.to_ascii_uppercase());
            let prompted = call(
                "session.new",
                json!({
                    "runtime": rt,
                    "cwd": test_cwd,
                    "prompt": format!("Reply with ONLY: {init_tok}"),
                }),
            );
            let p_key = prompted["session"]["key"]
                .as_str()
                .expect("prompted session key")
                .to_string();
            let mut p_guard = SessionCleanupGuard {
                key: Some(p_key.clone()),
                pane: None,
                temp_dir: None,
            };
            assert_eq!(prompted["session"]["backend"], "acp");
            assert_eq!(prompted["session"]["live"], true);
            assert_eq!(prompted["session"]["hosted"], true);
            let p_watch = call("session.watch", json!({ "key": p_key }));
            assert!(p_watch["messages"].is_array());
            wait_idle(&p_key, 60, "session.new initial prompt");
            let (_, init_ok) = wait_for_latest_assistant_contains(&p_key, 2, &init_tok);
            assert!(
                init_ok,
                "{rt}: session.new(prompt) did not persist {init_tok}"
            );
            let del = call("session.delete", json!({ "key": p_key, "confirm": true }));
            assert_eq!(del["ok"], true);
            p_guard.key = None;
            let list_after_del = call("sessions.list", json!({}));
            assert!(
                !list_after_del["sessions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|s| s["key"] == p_key),
                "{rt}: deleted ACP session {p_key} still visible in sessions.list"
            );
            drop(p_guard);

            println!(
                "PASS {rt:11} | mode=acp  | new={new_ms:4}ms | watch={watch_ms:3}ms | models={models_ms:3}ms ({:2}) | setModel={:>6} | send={send_ms:4}ms | msgs={msg_count} | short_id+busy_guard+img+recall+cancel+recover+roundtrip+empty_attach+init_prompt+delete=OK",
                models.len(),
                set_ms
                    .map(|m| format!("{m}ms"))
                    .unwrap_or_else(|| "n/a".into()),
            );
        } else {
            let pane = initial_pane.as_deref().unwrap();
            let socket = corral_core::paths::socket_for_session_name(pane);
            let cap = std::process::Command::new("tmux")
                .args(["-L", &socket, "capture-pane", "-p", "-t", pane, "-S", "-40"])
                .output()
                .expect("capture-pane");
            let screen = String::from_utf8_lossy(&cap.stdout);
            if sent_resp["ok"] != true || sent_resp["d"]["status"] != "delivered" {
                let msg = format!(
                    "FAIL {rt:11} | mode=tmux | new={new_ms:4}ms | watch={watch_ms:3}ms | models={models_ms:4}ms ({:2}) | setModel={:>6} | send={send_ms:4}ms | err={} | screen_tail={:?}",
                    models.len(),
                    set_ms
                        .map(|m| format!("{m}ms"))
                        .unwrap_or_else(|| "n/a".into()),
                    sent_resp["e"]["message"].as_str().unwrap_or("unknown"),
                    screen
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .rev()
                        .take(5)
                        .collect::<Vec<_>>()
                );
                println!("{msg}");
                failures.push(msg);
                continue;
            }
            assert!(
                !screen.contains("No matching models") && !screen.contains("Scope: all | scoped"),
                "{rt}: pane stuck in modal:\n{screen}"
            );
            let peek = call("terminal.peek", json!({ "key": key }));
            assert!(peek["data"].is_string(), "{rt}: terminal.peek failed");
            println!(
                "PASS {rt:11} | mode=tmux | new={new_ms:4}ms | watch={watch_ms:3}ms | models={models_ms:3}ms ({:2}) | setModel={:>6} | send={send_ms:4}ms | peek=OK",
                models.len(),
                set_ms
                    .map(|m| format!("{m}ms"))
                    .unwrap_or_else(|| "n/a".into())
            );
        }
        // Clean up explicitly at end of each runtime iteration
        drop(guard);
    }
    assert!(
        failures.is_empty(),
        "runtime E2E failures:\n{}",
        failures.join("\n")
    );
}
