//! Full Apple `Corral.app` wire-protocol end-to-end verification test.
//!
//! Exercises the exact RPC sequence `Corral.app` (macOS + iOS) performs on
//! connect, sidebar load, conversation open, and `+ New Session` -> `Stop`,
//! validating every field against the Swift Codable contracts.

use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard, PoisonError};

use corral_remote::worker::dispatch_rpc;
use serde_json::{json, Value};

// These cases may read the same live session; another read can refill the
// process-wide message cache between the invalidation probe and its next RPC.
fn live_session_cache() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn call(method: &str, params: Value) -> Value {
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
    assert_eq!(rts, hello_runtimes);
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

    // 7. session.new -> session.get -> session.watch -> terminal.peek -> session.stop
    // Guard cleanup via Drop so an assertion failure never leaks a hosted tmux pane.
    let codex_available = rts
        .iter()
        .any(|r| r["id"] == "codex" && r["available"] == json!(true));
    if !codex_available {
        return;
    }
    let created = call("session.new", json!({ "runtime": "codex", "cwd": "/tmp" }));
    let new_sess = &created["session"];
    let new_key = new_sess["key"]
        .as_str()
        .expect("new session key")
        .to_string();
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

    // 5. Batch 2 plugin/workflow/quotas read-only endpoints return graceful structured responses
    let pl = call("plugin.list", json!({}));
    assert!(pl["plugins"].is_array());
    let wf = call("workflow.list", json!({}));
    assert!(wf["workflows"].is_array());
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
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

    let hub = SubscriptionHub::new();
    let ch = [7u8; 16];
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    hub.register_channel(ch, tx);
    hub.watch_plugin_channel(&ch, "smartlist");
    mgr.attach_hub(hub);

    let st = mgr
        .call("smartlist.status", json!({}), true, Duration::from_secs(5))
        .unwrap();
    assert_eq!(st["revision"], 42);

    let _ = mgr
        .call("smartlist.watch", json!({}), true, Duration::from_secs(5))
        .unwrap();
    std::thread::sleep(Duration::from_millis(80));
    let push_evt = rx.try_recv().expect("expected smartlist push event");
    assert_eq!(push_evt["t"], "evt");
    assert_eq!(push_evt["c"], "smartlist");
    assert_eq!(push_evt["d"]["revision"], 43);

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
#[ignore = "live 6-runtime tmux/CLI E2E; run explicitly with --ignored"]
fn apple_protocol_all_runtimes_new_session_model_switch_and_send() {
    let _cache_guard = live_session_cache();

    struct PaneGuard(String);
    impl Drop for PaneGuard {
        fn drop(&mut self) {
            let socket = corral_core::paths::socket_for_session_name(&self.0);
            let _ = std::process::Command::new("tmux")
                .args(["-L", &socket, "kill-session", "-t", &self.0])
                .status();
        }
    }

    let cases: &[(&str, &str, bool)] = &[
        ("pi", "pi", true),
        ("antigravity", "agy", true),
        ("codex", "codex", true),
        ("claude", "claude", true),
        ("cursor", "agent", true),
        ("opencode", "opencode", false),
    ];

    let trusted_cwd = corral_core::paths::home_dir().join("Codes").join("Corral");
    let test_cwd = if trusted_cwd.is_dir() {
        trusted_cwd.display().to_string()
    } else {
        std::env::temp_dir().display().to_string()
    };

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
        let pane = created["session"]["keepalive_name"]
            .as_str()
            .expect("created keepalive_name")
            .to_string();
        let _guard = PaneGuard(pane.clone());

        let t_watch = std::time::Instant::now();
        let watch = call("session.watch", json!({ "key": key }));
        let watch_ms = t_watch.elapsed().as_millis();
        assert!(
            watch["model_catalog"].is_object(),
            "{rt}: new session.watch must include model_catalog"
        );

        let t_models = std::time::Instant::now();
        let catalog = call("session.models", json!({ "key": key }));
        let models_ms = t_models.elapsed().as_millis();
        let models = catalog["models"].as_array().cloned().unwrap_or_default();

        let mut set_ms: Option<u128> = None;
        if expects_switch {
            if rt == "cursor" && models.is_empty() {
                println!(
                    "INFO {rt:11} | new={new_ms:4}ms | watch={watch_ms:3}ms | models={models_ms:4}ms ( 0, cursor CLI not authenticated; default={:?})",
                    catalog["current_model"].as_str()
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
                        .find(|v| v.as_str() == Some("high"))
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

        let t_send = std::time::Instant::now();
        let sent_resp = dispatch_rpc(
            &json!({
                "t": "req",
                "id": 1,
                "m": "input.text",
                "p": {
                    "key": key,
                    "text": "hello",
                    "submit": true,
                },
            }),
            "0.1.0",
        );
        let send_ms = t_send.elapsed().as_millis();
        let socket = corral_core::paths::socket_for_session_name(&pane);
        let cap = std::process::Command::new("tmux")
            .args([
                "-L",
                &socket,
                "capture-pane",
                "-p",
                "-t",
                &pane,
                "-S",
                "-40",
            ])
            .output()
            .expect("capture-pane");
        let screen = String::from_utf8_lossy(&cap.stdout);
        if sent_resp["ok"] != true || sent_resp["d"]["status"] != "delivered" {
            let msg = format!(
                "FAIL {rt:11} | new={new_ms:4}ms | watch={watch_ms:3}ms | models={models_ms:4}ms ({:2}) | setModel={:>6} | send={send_ms:4}ms | err={} | screen_tail={:?}",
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

        println!(
            "PASS {rt:11} | new={new_ms:4}ms | watch={watch_ms:3}ms | models={models_ms:4}ms ({:2}) | setModel={:>6} | send={send_ms:4}ms",
            models.len(),
            set_ms
                .map(|m| format!("{m}ms"))
                .unwrap_or_else(|| "n/a".into())
        );
    }
    assert!(
        failures.is_empty(),
        "runtime E2E failures:\n{}",
        failures.join("\n")
    );
}
