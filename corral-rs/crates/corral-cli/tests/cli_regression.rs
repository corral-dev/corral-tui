//! W6 isolated CLI binary regression suite.
//!
//! Exercises the compiled `corral-rs` binary inside a completely disposable
//! `HOME` / `XDG_CONFIG_HOME` / `XDG_CACHE_HOME` with synthetic multi-runtime
//! histories (including dormant `kimi` to verify hiding). Never touches the
//! developer's real histories, caches, or live tmux server.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

fn corral_bin() -> &'static str {
    env!("CARGO_BIN_EXE_corral-rs")
}

struct IsolatedEnv {
    root: PathBuf,
    home: PathBuf,
    config: PathBuf,
    cache: PathBuf,
    project_dir: PathBuf,
    path: std::ffi::OsString,
}

impl IsolatedEnv {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "corral-cli-w6-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let home = root.join("home");
        let config = home.join(".config");
        let cache = home.join(".cache");
        let project_dir = root.join("proj-alpha");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::create_dir_all(&project_dir).unwrap();
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for name in ["claude", "codex"] {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let stub = bin.join(name);
                std::fs::write(&stub, "#!/bin/sh\nexit 0\n").unwrap();
                std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            #[cfg(windows)]
            std::fs::write(bin.join(format!("{name}.cmd")), "@exit /b 0\r\n").unwrap();
        }
        let inherited_path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(bin).chain(std::env::split_paths(&inherited_path)),
        )
        .unwrap();

        let now = chrono::Utc::now();
        let ts0 = (now - chrono::Duration::seconds(120))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let ts1 = (now - chrono::Duration::seconds(115))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let codex_day = now.format("%Y/%m/%d").to_string();
        let codex_file = "rollout-fixture-01a20000-0000-7000-8000-000000000002.jsonl";
        let ts_c0 = (now - chrono::Duration::seconds(60))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let ts_c1 = (now - chrono::Duration::seconds(59))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let ts_c2 = (now - chrono::Duration::seconds(56))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();

        // Seed synthetic Claude Code session
        let claude_dir = home.join(".claude/projects/-tmp-proj-alpha");
        std::fs::create_dir_all(&claude_dir).unwrap();
        let proj_str = project_dir.to_string_lossy();
        std::fs::write(
            claude_dir.join("11111111-2222-4333-8444-555555555555.jsonl"),
            format!(
                concat!(
                    "{{\"type\":\"user\",\"timestamp\":\"{ts0}\",\"cwd\":\"{cwd}\",\"message\":{{\"role\":\"user\",\"content\":\"Implement FluxCapacitor99 check\"}}}}\n",
                    "{{\"type\":\"assistant\",\"timestamp\":\"{ts1}\",\"cwd\":\"{cwd}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"FluxCapacitor99 verified.\"}}]}}}}\n"
                ),
                cwd = proj_str,
                ts0 = ts0,
                ts1 = ts1
            ),
        )
        .unwrap();

        // Seed synthetic Codex session
        let codex_dir = home.join(".codex/sessions").join(&codex_day);
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join(codex_file),
            format!(
                concat!(
                    "{{\"type\":\"session_meta\",\"timestamp\":\"{ts_c0}\",\"payload\":{{\"id\":\"01a20000-0000-7000-8000-000000000002\",\"cwd\":\"{cwd}\"}}}}\n",
                    "{{\"type\":\"event_msg\",\"timestamp\":\"{ts_c1}\",\"payload\":{{\"type\":\"user_message\",\"message\":\"Audit QuantumWidget77\"}}}}\n",
                    "{{\"type\":\"event_msg\",\"timestamp\":\"{ts_c2}\",\"payload\":{{\"type\":\"task_complete\",\"turn_id\":\"t1\",\"last_agent_message\":\"QuantumWidget77 ok\"}}}}\n"
                ),
                cwd = proj_str,
                ts_c0 = ts_c0,
                ts_c1 = ts_c1,
                ts_c2 = ts_c2
            ),
        )
        .unwrap();

        // Seed dormant Kimi session to confirm it NEVER surfaces in Corral list/search.
        let kimi_dir = home.join(".kimi/sessions/hash1/kimi-hidden-1");
        std::fs::create_dir_all(&kimi_dir).unwrap();
        std::fs::write(
            kimi_dir.join("context.jsonl"),
            "{\"role\":\"user\",\"content\":\"KimiSecretToken88\"}\n",
        )
        .unwrap();

        Self {
            root,
            home,
            config,
            cache,
            project_dir,
            path,
        }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(corral_bin());
        c.args(args)
            .env("PATH", &self.path)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_CACHE_HOME", &self.cache)
            .env("CORRAL_CACHE_DIR", self.cache.join("corral"))
            .env(
                "CORRAL_TMUX_SOCKET",
                format!("corral-reg-none-{}", std::process::id()),
            )
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("OPENCODE_SESSION_ID")
            .env_remove("PI_SESSION_ID")
            .env_remove("ANTIGRAVITY_CONVERSATION_ID")
            .env_remove("CORRAL_RUNTIME")
            .env_remove("CORRAL_SESSION_ID")
            .env_remove("CORRAL_CONTROL_ROOT")
            .env_remove("CORRAL_ACTOR")
            .env_remove("SC_RUNTIME")
            .env_remove("SC_SESSION_ID");
        c
    }

    fn run_json(&self, args: &[&str]) -> Value {
        let out = self.cmd(args).output().expect("exec corral-rs");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "corral-rs {args:?} failed (exit {:?}):\nstdout={stdout}\nstderr={stderr}",
            out.status.code()
        );
        serde_json::from_str(&stdout).unwrap_or_else(|e| {
            panic!("invalid JSON from corral-rs {args:?}: {e}\nstdout={stdout}")
        })
    }
}

impl Drop for IsolatedEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn w6_01_readonly_queries_list_search_show_describe_doctor_respect_kimi_hiding_and_no_side_effects()
{
    let env = IsolatedEnv::new("readonly");

    // 1. describe & doctor
    let desc = env.run_json(&["describe", "--json"]);
    assert_eq!(desc["ok"], true);
    let doc = env.run_json(&["doctor", "--json"]);
    assert_eq!(doc["ok"], true);

    // 2. list --json returns seeded Claude & Codex sessions and strictly hides dormant Kimi
    let list = env.run_json(&["list", "--json", "--limit", "10"]);
    assert_eq!(list["ok"], true);
    let sessions = list["data"]["sessions"].as_array().unwrap();
    let runtimes: Vec<&str> = sessions
        .iter()
        .filter_map(|s| s["runtime"].as_str())
        .collect();
    assert!(
        runtimes.contains(&"claude"),
        "missing claude in {runtimes:?}"
    );
    assert!(runtimes.contains(&"codex"), "missing codex in {runtimes:?}");
    assert!(
        !runtimes.contains(&"kimi"),
        "dormant kimi leaked into list!"
    );

    // 3. --top caps returned count separately from --limit
    let top1 = env.run_json(&["list", "--json", "--limit", "10", "--top", "1", "--compact"]);
    assert_eq!(top1["data"]["sessions"].as_array().unwrap().len(), 1);

    // 4. search finds FluxCapacitor99 and never returns dormant Kimi
    let search = env.run_json(&["search", "FluxCapacitor99", "--deep", "--json"]);
    assert_eq!(search["ok"], true);
    let hits = search["data"]["sessions"]
        .as_array()
        .or_else(|| search["data"]["matches"].as_array())
        .expect("search results array");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["runtime"], "claude");

    let kimi_search = env.run_json(&["search", "KimiSecretToken88", "--deep", "--json"]);
    let kimi_hits = kimi_search["data"]["sessions"]
        .as_array()
        .or_else(|| kimi_search["data"]["matches"].as_array())
        .expect("search results array");
    assert!(
        kimi_hits.is_empty(),
        "dormant kimi must never appear in search"
    );

    // 5. show returns full plain-text messages for seeded Claude session
    let show = env.run_json(&[
        "show",
        "claude:11111111-2222-4333-8444-555555555555",
        "--json",
    ]);
    assert_eq!(show["ok"], true);
    let msgs = show["data"]["messages"].as_array().unwrap();
    assert!(msgs.len() >= 2);

    // 6. Read-only queries must NOT create sidebar-layout.sqlite3 or control runs.sqlite3.
    assert!(
        !Path::new(&env.cache.join("corral/sidebar-layout.sqlite3")).exists(),
        "read-only commands must not create sidebar-layout.sqlite3"
    );
    assert!(
        !Path::new(&env.config.join("corral/control/runs.sqlite3")).exists(),
        "read-only commands must not create runs.sqlite3"
    );
}

#[test]
fn w6_03_direct_launch_dry_run_binds_identities_for_six_runtimes_and_rejects_kimi() {
    let env = IsolatedEnv::new("direct-launch");
    let cwd = env.project_dir.to_string_lossy().to_string();

    for (alias, expected_rt) in [
        ("claude", "claude"),
        ("codex", "codex"),
        ("opencode", "opencode"),
        ("cursor", "cursor"),
        ("pi", "pi"),
        ("agy", "antigravity"),
    ] {
        let out = env
            .cmd(&[alias, "--dry-run", "--cwd", &cwd])
            .output()
            .expect("exec direct launch dry-run");
        if !out.status.success() {
            // Skip only if that specific runtime binary is absent on CI host PATH.
            let stderr = String::from_utf8_lossy(&out.stderr);
            if stderr.contains("not available on PATH") {
                continue;
            }
            panic!("corral {alias} --dry-run failed: {stderr}");
        }
        let plan: Value = serde_json::from_slice(&out.stdout).expect("valid dry-run JSON");
        assert_eq!(plan["runtime"], expected_rt);
        let argv: Vec<&str> = plan["argv"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let tmux_env: Vec<&str> = plan["tmux_env"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();

        match expected_rt {
            "claude" => {
                assert!(
                    argv.contains(&"--session-id"),
                    "fresh claude launch must inject --session-id for deterministic binding: {argv:?}"
                );
            }
            "pi" => {
                assert!(
                    argv.contains(&"--session-id"),
                    "fresh pi launch must inject --session-id: {argv:?}"
                );
                assert!(tmux_env
                    .iter()
                    .any(|e| e.starts_with("CORRAL_PI_INSTANCE_ID=")));
            }
            "opencode" => {
                assert!(
                    argv.contains(&"-s"),
                    "fresh opencode launch must bind -s: {argv:?}"
                );
                assert!(tmux_env
                    .iter()
                    .any(|e| e.starts_with("CORRAL_OPENCODE_SESSION_ID=ses_")));
            }
            "codex" => {
                assert!(tmux_env
                    .iter()
                    .any(|e| e.starts_with("CORRAL_CODEX_CLAIM_PATH=")));
            }
            _ => {}
        }
    }

    // Dormant kimi & retired pickup must be rejected.
    for bad in ["kimi", "pickup"] {
        let out = env.cmd(&[bad, "--dry-run"]).output().unwrap();
        assert!(!out.status.success(), "{bad} subcommand must be rejected");
    }
}

#[test]
fn w9_01_clean_install_and_legacy_state_compatibility() {
    // 1. Completely empty HOME / XDG clean-install smoke: zero crashes, zero real-session leaks.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let clean_root = std::env::temp_dir().join(format!(
        "corral-cli-w9-clean-{}-{nanos}",
        std::process::id()
    ));
    let clean_home = clean_root.join("home");
    let clean_cfg = clean_home.join(".config");
    let clean_cache = clean_home.join(".cache");
    std::fs::create_dir_all(&clean_home).unwrap();

    let run_clean = |args: &[&str]| -> Value {
        let out = Command::new(corral_bin())
            .args(args)
            .env("HOME", &clean_home)
            .env("XDG_CONFIG_HOME", &clean_cfg)
            .env("XDG_CACHE_HOME", &clean_cache)
            .env("CORRAL_CACHE_DIR", clean_cache.join("corral"))
            .env(
                "CORRAL_TMUX_SOCKET",
                format!("corral-reg-clean-{}", std::process::id()),
            )
            .output()
            .expect("exec clean corral-rs");
        assert!(
            out.status.success(),
            "clean corral-rs {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).expect("clean json")
    };

    let clean_doc = run_clean(&["doctor", "--json"]);
    assert_eq!(clean_doc["ok"], true);
    let clean_list = run_clean(&["list", "--json", "--limit", "10"]);
    assert_eq!(clean_list["ok"], true);
    assert_eq!(
        clean_list["data"]["sessions"].as_array().unwrap().len(),
        0,
        "clean install with isolated CORRAL_TMUX_SOCKET must leak zero host sessions"
    );
    let clean_peers = run_clean(&["peers", "--json"]);
    assert_eq!(clean_peers["ok"], true);
    let _ = std::fs::remove_dir_all(&clean_root);

    // 2. Legacy Python titles.json + update --check-only --json compatibility.
    let env = IsolatedEnv::new("w9-legacy");
    let corral_cache = env.cache.join("corral");
    std::fs::create_dir_all(&corral_cache).unwrap();
    std::fs::write(
        corral_cache.join("titles.json"),
        r#"{"claude:11111111-2222-4333-8444-555555555555":"Legacy Custom Title 42"}"#,
    )
    .unwrap();
    let list = env.run_json(&["list", "--json", "--limit", "10"]);
    let sessions = list["data"]["sessions"].as_array().unwrap();
    let claude = sessions
        .iter()
        .find(|s| s["runtime"] == "claude")
        .expect("seeded claude session");
    assert_eq!(
        claude["title"], "Legacy Custom Title 42",
        "legacy titles.json custom title must be preserved by Rust scanner"
    );
}

#[test]
fn remote_allow_project_contract() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "corral-cli-allow-project-{}-{nanos}",
        std::process::id()
    ));
    let state_root = root.join("state");
    let remote_dir = state_root.join("remote");
    let project_dir = root.join("AlphaForge");
    std::fs::create_dir_all(&project_dir).unwrap();
    let canonical_project = std::fs::canonicalize(&project_dir)
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let run_cli = |args: &[&str]| {
        Command::new(corral_bin())
            .args(args)
            .env("CORRAL_STATE_DIR", &state_root)
            .output()
            .expect("exec corral-rs")
    };

    // Missing --host-id exits 2 (usage error).
    let missing_host = run_cli(&["remote", "allow-project", &canonical_project, "--json"]);
    assert_eq!(missing_host.status.code(), Some(2));

    // Uninitialized state dir returns host_mismatch (exit 2) without generating state.
    let uninit = run_cli(&[
        "remote",
        "allow-project",
        &canonical_project,
        "--host-id",
        "host-1",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(uninit.status.code(), Some(2));
    let uninit_json: Value = serde_json::from_slice(&uninit.stdout).expect("uninit json");
    assert_eq!(uninit_json["ok"], false);
    assert_eq!(uninit_json["error"]["code"], "host_mismatch");
    assert!(!remote_dir.exists());

    // Seed remote.json with host_id = "host-1".
    std::fs::create_dir_all(&remote_dir).unwrap();
    std::fs::write(
        remote_dir.join("remote.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "host_id": "host-1",
            "host_name": "dev",
            "cwd_whitelist": []
        }))
        .unwrap(),
    )
    .unwrap();

    // Missing directory returns invalid_directory (exit 2).
    let missing_dir = root.join("DoesNotExist");
    let bad_dir = run_cli(&[
        "remote",
        "allow-project",
        missing_dir.to_str().unwrap(),
        "--host-id",
        "host-1",
        "--json",
    ]);
    assert_eq!(bad_dir.status.code(), Some(2));
    let bad_json: Value = serde_json::from_slice(&bad_dir.stdout).expect("bad dir json");
    assert_eq!(bad_json["ok"], false);
    assert_eq!(bad_json["error"]["code"], "invalid_directory");

    // Dry-run succeeds with changed=false, dry_run=true, without mutating remote.json.
    let dry = run_cli(&[
        "remote",
        "allow-project",
        &canonical_project,
        "--host-id",
        "host-1",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(dry.status.code(), Some(0));
    let dry_json: Value = serde_json::from_slice(&dry.stdout).expect("dry json");
    assert_eq!(dry_json["ok"], true);
    assert_eq!(
        dry_json["data"],
        serde_json::json!({
            "host_id": "host-1",
            "path": canonical_project,
            "changed": false,
            "dry_run": true,
        })
    );

    // Real grant persists path and reports changed=true.
    let real = run_cli(&[
        "remote",
        "allow-project",
        &canonical_project,
        "--host-id",
        "host-1",
        "--json",
    ]);
    assert_eq!(real.status.code(), Some(0));
    let real_json: Value = serde_json::from_slice(&real.stdout).expect("real json");
    assert_eq!(real_json["ok"], true);
    assert_eq!(
        real_json["data"],
        serde_json::json!({
            "host_id": "host-1",
            "path": canonical_project,
            "changed": true,
            "dry_run": false,
        })
    );

    // Second grant is idempotent (changed=false) and keeps whitelist deduplicated.
    let again = run_cli(&[
        "remote",
        "allow-project",
        &canonical_project,
        "--host-id",
        "host-1",
        "--json",
    ]);
    assert_eq!(again.status.code(), Some(0));
    let again_json: Value = serde_json::from_slice(&again.stdout).expect("again json");
    assert_eq!(again_json["data"]["changed"], false);
    let saved: Value =
        serde_json::from_slice(&std::fs::read(remote_dir.join("remote.json")).unwrap()).unwrap();
    assert_eq!(
        saved["cwd_whitelist"],
        serde_json::json!([canonical_project])
    );

    // Plain-text mode prints the resolved path.
    let plain = run_cli(&[
        "remote",
        "allow-project",
        &canonical_project,
        "--host-id",
        "host-1",
    ]);
    assert_eq!(plain.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&plain.stdout).trim(),
        canonical_project
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn remote_subcommands_contract() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "corral-cli-remote-subcmds-{}-{nanos}",
        std::process::id()
    ));
    let state_root = root.join("state");
    let remote_dir = state_root.join("remote");

    let run_cli = |args: &[&str]| {
        Command::new(corral_bin())
            .args(args)
            .env("CORRAL_STATE_DIR", &state_root)
            .env("CORRAL_REMOTE_NO_SPAWN", "1")
            .output()
            .expect("exec corral-rs")
    };

    // 1. status --json returns lean Mac-compatible contract even when stopped/uninitialized,
    //    omitting the bulky `device_list` unless `--devices` is explicitly passed.
    let status = run_cli(&["remote", "status", "--json"]);
    assert_eq!(status.status.code(), Some(0));
    let st_json: Value = serde_json::from_slice(&status.stdout).expect("status json");
    assert_eq!(st_json["ok"], true);
    assert_eq!(st_json["data"]["running"], false);
    assert_eq!(st_json["data"]["wanted"], false);
    assert_eq!(st_json["data"]["paired_devices"], 0);
    assert!(st_json["data"].get("device_list").is_none());

    let status_with_devices = run_cli(&["remote", "status", "--devices", "--json"]);
    assert_eq!(status_with_devices.status.code(), Some(0));
    let st_dev_json: Value =
        serde_json::from_slice(&status_with_devices.stdout).expect("status --devices json");
    assert_eq!(st_dev_json["ok"], true);
    assert_eq!(st_dev_json["data"]["paired_devices"], 0);

    // 2. pair --dry-run does not create identity or pairing.json.
    let pair_dry = run_cli(&["remote", "pair", "--readonly", "--dry-run", "--json"]);
    assert_eq!(pair_dry.status.code(), Some(0));
    let pair_dry_json: Value = serde_json::from_slice(&pair_dry.stdout).expect("pair dry json");
    assert_eq!(pair_dry_json["data"]["dry_run"], true);
    assert_eq!(pair_dry_json["data"]["mode"], "readonly");
    assert_eq!(pair_dry_json["data"]["would_start_service"], true);
    assert!(!remote_dir.exists());

    // 3. on --relay-url with plaintext ws:// without --insecure-relay exits 2.
    let bad_relay = run_cli(&["remote", "on", "--relay-url", "ws://example.com", "--json"]);
    assert_eq!(bad_relay.status.code(), Some(2));

    // 4. on --dry-run and off --dry-run write nothing.
    let on_dry = run_cli(&["remote", "on", "--dry-run", "--json"]);
    assert_eq!(on_dry.status.code(), Some(0));
    let on_dry_json: Value = serde_json::from_slice(&on_dry.stdout).expect("on dry json");
    assert_eq!(on_dry_json["data"]["would"], "start");
    assert_eq!(on_dry_json["data"]["changed"], false);
    assert!(!remote_dir.exists());

    // 5. Real pair --readonly --json initializes identity, writes pairing.json, returns corral://pair URL.
    let pair = run_cli(&["remote", "pair", "--readonly", "--json"]);
    assert_eq!(pair.status.code(), Some(0));
    let pair_json: Value = serde_json::from_slice(&pair.stdout).expect("pair json");
    assert_eq!(pair_json["ok"], true);
    let url = pair_json["data"]["url"].as_str().expect("pairing url");
    assert!(
        url.starts_with("corral://pair?v=2&"),
        "unexpected pairing url: {url}"
    );
    assert_eq!(pair_json["data"]["access"], "readonly");
    assert_eq!(pair_json["data"]["public_key"].as_str().unwrap().len(), 64);
    assert!(remote_dir.join("pairing.json").is_file());

    // 6. rename --dry-run, real rename, and idempotent repeat.
    let ren_dry = run_cli(&["remote", "rename", "Work Mac", "--dry-run", "--json"]);
    assert_eq!(ren_dry.status.code(), Some(0));
    let ren_dry_json: Value = serde_json::from_slice(&ren_dry.stdout).expect("ren dry json");
    assert_eq!(ren_dry_json["data"]["host_name"], "Work Mac");
    assert_eq!(ren_dry_json["data"]["changed"], false);
    assert_eq!(ren_dry_json["data"]["dry_run"], true);

    let ren = run_cli(&["remote", "rename", "Work Mac", "--json"]);
    assert_eq!(ren.status.code(), Some(0));
    let ren_json: Value = serde_json::from_slice(&ren.stdout).expect("ren json");
    assert_eq!(ren_json["data"]["host_name"], "Work Mac");
    assert_eq!(ren_json["data"]["changed"], true);

    let ren2 = run_cli(&["remote", "rename", "Work Mac", "--json"]);
    let ren2_json: Value = serde_json::from_slice(&ren2.stdout).expect("ren2 json");
    assert_eq!(ren2_json["data"]["changed"], false);

    // 7. rotate-key --dry-run and real rotate-key (preserves host.key.prev).
    let rot_dry = run_cli(&["remote", "rotate-key", "--dry-run", "--json"]);
    let rot_dry_json: Value = serde_json::from_slice(&rot_dry.stdout).expect("rot dry json");
    assert_eq!(rot_dry_json["data"]["rotated"], false);
    assert!(!remote_dir.join("host.key.prev").exists());

    let rot = run_cli(&["remote", "rotate-key", "--json"]);
    assert_eq!(rot.status.code(), Some(0));
    let rot_json: Value = serde_json::from_slice(&rot.stdout).expect("rot json");
    assert_eq!(rot_json["data"]["rotated"], true);
    assert!(remote_dir.join("host.key.prev").is_file());

    // 8. devices & unpair (missing -> exit 3, dry-run -> keeps, real -> removes).
    let mut state: Value =
        serde_json::from_slice(&std::fs::read(remote_dir.join("remote.json")).unwrap()).unwrap();
    state["devices"] = serde_json::json!([{
        "id": "dev-123",
        "name": "iPhone Test",
        "public_key": "aa".repeat(32),
        "access": "full",
        "platform": "ios"
    }]);
    std::fs::write(
        remote_dir.join("remote.json"),
        serde_json::to_vec_pretty(&state).unwrap(),
    )
    .unwrap();

    let devs = run_cli(&["remote", "devices", "--json"]);
    assert_eq!(devs.status.code(), Some(0));
    let devs_json: Value = serde_json::from_slice(&devs.stdout).expect("devs json");
    assert_eq!(devs_json["data"]["devices"][0]["id"], "dev-123");

    let missing_unpair = run_cli(&["remote", "unpair", "nope", "--json"]);
    assert_eq!(missing_unpair.status.code(), Some(3));

    let dry_unpair = run_cli(&["remote", "unpair", "dev-123", "--dry-run", "--json"]);
    assert_eq!(dry_unpair.status.code(), Some(0));
    let dry_unpair_json: Value = serde_json::from_slice(&dry_unpair.stdout).expect("dry unpair");
    assert_eq!(dry_unpair_json["data"]["removed"], false);

    let real_unpair = run_cli(&["remote", "unpair", "dev-123", "--json"]);
    assert_eq!(real_unpair.status.code(), Some(0));
    let real_unpair_json: Value = serde_json::from_slice(&real_unpair.stdout).expect("real unpair");
    assert_eq!(real_unpair_json["data"]["removed"], true);

    let devs_after = run_cli(&["remote", "devices", "--json"]);
    let devs_after_json: Value = serde_json::from_slice(&devs_after.stdout).expect("devs after");
    assert_eq!(
        devs_after_json["data"]["devices"].as_array().unwrap().len(),
        0
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn compat_cli_plan_cache_shim_skills_and_root_json_contract() {
    let env = IsolatedEnv::new("batch2-compat");
    let corral_cache = env.cache.join("corral");
    std::fs::create_dir_all(&corral_cache).unwrap();

    // 1. Legacy root `corral --json` returns flat array (hiding kimi).
    let root_out = env.cmd(&["--json"]).output().unwrap();
    assert!(root_out.status.success());
    let root_arr: Value = serde_json::from_slice(&root_out.stdout).expect("flat json array");
    let items = root_arr.as_array().expect("must be array");
    assert!(items.iter().any(|s| s["runtime"] == "claude"));
    assert!(items.iter().all(|s| s["runtime"] != "kimi"));

    // 2. `corral plan continue` builds read-only external continuation argv and rejects blank instruction.
    let plan = env.run_json(&[
        "plan",
        "continue",
        "claude:11111111-2222-4333-8444-555555555555",
        "--instruction",
        "run regression checks",
        "--json",
    ]);
    assert_eq!(plan["ok"], true);
    assert_eq!(plan["data"]["runtime"], "claude");
    assert_eq!(plan["data"]["capabilities"]["execution"], "external_only");
    let argv: Vec<&str> = plan["data"]["launch"]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(argv[0], "claude");
    assert!(argv.contains(&"--resume"));
    assert!(argv.contains(&"--print"));
    assert_eq!(argv.last().copied(), Some("run regression checks"));

    let blank_plan = env
        .cmd(&[
            "plan",
            "continue",
            "claude:11111111-2222-4333-8444-555555555555",
            "--instruction",
            "   ",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(blank_plan.status.code(), Some(2));

    // 3. `corral cache status|clear` removes rebuildable caches while preserving titles.json.
    let snap_file = corral_cache.join("sidebar-snapshot.json");
    let titles_file = corral_cache.join("titles.json");
    std::fs::write(&snap_file, r#"{"version":1}"#).unwrap();
    std::fs::write(&titles_file, r#"{"claude:1":"Keep Me"}"#).unwrap();

    let cache_status = env.run_json(&["cache", "status", "--json"]);
    assert_eq!(cache_status["ok"], true);
    assert!(cache_status["data"]["rebuildable_count"].as_u64().unwrap() >= 1);

    let cache_dry = env.run_json(&["cache", "clear", "--dry-run", "--json"]);
    assert_eq!(cache_dry["data"]["status"], "would_clear");
    assert!(snap_file.exists());

    let cache_clear = env.run_json(&["cache", "clear", "--json"]);
    assert_eq!(cache_clear["data"]["status"], "cleared");
    assert!(!snap_file.exists());
    assert!(
        titles_file.exists(),
        "cache clear must preserve user titles.json"
    );

    // 4. `corral shim status|install|uninstall` manages rc block + script with dry-run support.
    let shim_st0 = env.run_json(&["shim", "status", "--shell", "zsh", "--json"]);
    assert_eq!(shim_st0["data"]["installed"], false);

    let shim_dry = env.run_json(&["shim", "install", "--shell", "zsh", "--dry-run", "--json"]);
    assert_eq!(shim_dry["data"]["changed"], false);
    assert_eq!(shim_dry["data"]["would_change"], true);
    assert!(!env.home.join(".zshrc").exists());

    let shim_in = env.run_json(&["shim", "install", "--shell", "zsh", "--json"]);
    assert_eq!(shim_in["data"]["changed"], true);
    let rc_content = std::fs::read_to_string(env.home.join(".zshrc")).unwrap();
    assert!(rc_content.contains("# >>> corral shim >>>"));
    let script_path = shim_in["data"]["script_path"].as_str().unwrap();
    let script_content = std::fs::read_to_string(script_path).unwrap();
    assert!(script_content.contains("CORRAL_SHIM_ACTIVE"));
    assert!(script_content.contains("CORRAL_RUNTIME"));
    assert!(script_content.contains("SC_RUNTIME"));

    let shim_st1 = env.run_json(&["shim", "status", "--shell", "zsh", "--json"]);
    assert_eq!(shim_st1["data"]["installed"], true);
    assert_eq!(shim_st1["data"]["up_to_date"], true);

    let shim_un = env.run_json(&["shim", "uninstall", "--shell", "zsh", "--json"]);
    assert_eq!(shim_un["data"]["changed"], true);
    let rc_after = std::fs::read_to_string(env.home.join(".zshrc")).unwrap();
    assert!(!rc_after.contains("# >>> corral shim >>>"));

    // 5. `corral skills status|install|uninstall` installs bundled skill and protects user edits.
    let claude_skills = env.home.join(".claude").join("skills");
    std::fs::create_dir_all(&claude_skills).unwrap();

    let sk_dry = env.run_json(&["skills", "install", "--dry-run", "--json"]);
    assert_eq!(sk_dry["data"]["dry_run"], true);
    assert!(!claude_skills.join("corral").join("SKILL.md").exists());

    let sk_in = env.run_json(&["skills", "install", "--json"]);
    assert_eq!(sk_in["ok"], true);
    assert!(claude_skills.join("corral").join("SKILL.md").is_file());
    assert!(claude_skills
        .join("corral")
        .join("references")
        .join("reference.md")
        .is_file());

    let sk_st = env.run_json(&["skills", "status", "--json"]);
    let claude_target = sk_st["data"]["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| {
            t["runtimes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r == "claude")
        })
        .expect("claude skill target");
    assert_eq!(claude_target["skills"]["corral"], "current");

    // Clean uninstall removes unmodified Corral-managed skill.
    let sk_un = env.run_json(&["skills", "uninstall", "--json"]);
    assert_eq!(sk_un["ok"], true);
    assert!(!claude_skills.join("corral").exists());
}

#[test]
fn p0_default_json_envelopes_and_schema_parity() {
    let env = IsolatedEnv::new("p0-json");

    // Seed a rich Codex rollout with a tool call and long (>500 char) output to verify `share`.
    let long_tool_out =
        "OUTPUT_MARKER_DeepNeedle42_".to_string() + &"X".repeat(620) + "_END_MARKER";
    let now = chrono::Utc::now();
    let codex_dir = env
        .home
        .join(".codex/sessions")
        .join(now.format("%Y/%m/%d").to_string());
    std::fs::create_dir_all(&codex_dir).unwrap();
    let rollout_name = "rollout-fixture-01a20000-0000-7000-8000-000000000002.jsonl";
    let t0 = (now - chrono::Duration::seconds(30))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let t1 = (now - chrono::Duration::seconds(29))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let t2 = (now - chrono::Duration::seconds(28))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let t3 = (now - chrono::Duration::seconds(27))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let t4 = (now - chrono::Duration::seconds(26))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    std::fs::write(
        codex_dir.join(rollout_name),
        format!(
            concat!(
                "{{\"type\":\"session_meta\",\"timestamp\":\"{t0}\",\"payload\":{{\"id\":\"01a20000-0000-7000-8000-000000000002\",\"cwd\":\"{cwd}\"}}}}\n",
                "{{\"type\":\"event_msg\",\"timestamp\":\"{t1}\",\"payload\":{{\"type\":\"user_message\",\"message\":\"Audit QuantumWidget77\"}}}}\n",
                "{{\"type\":\"response_item\",\"timestamp\":\"{t2}\",\"payload\":{{\"type\":\"function_call\",\"name\":\"shell\",\"arguments\":\"{{\\\"cmd\\\":\\\"echo hi\\\"}}\",\"call_id\":\"call_tool_1\"}}}}\n",
                "{{\"type\":\"response_item\",\"timestamp\":\"{t3}\",\"payload\":{{\"type\":\"function_call_output\",\"call_id\":\"call_tool_1\",\"output\":\"{tool_out}\"}}}}\n",
                "{{\"type\":\"event_msg\",\"timestamp\":\"{t4}\",\"payload\":{{\"type\":\"task_complete\",\"turn_id\":\"t1\",\"last_agent_message\":\"QuantumWidget77 ok\"}}}}\n"
            ),
            cwd = env.project_dir.display(),
            tool_out = long_tool_out,
            t0 = t0,
            t1 = t1,
            t2 = t2,
            t3 = t3,
            t4 = t4,
        ),
    )
    .unwrap();

    // 1. Default JSON envelopes (NO --json passed) + integer meta.version == 1 + lean default projection.
    let list = env.run_json(&["list"]);
    assert_eq!(list["ok"], true);
    assert_eq!(list["meta"]["version"], 1);
    let sessions = list["data"]["sessions"].as_array().unwrap();
    let codex = sessions
        .iter()
        .find(|s| s["runtime"] == "codex")
        .expect("codex session in list");
    let cid_str = codex["ref"].as_str().unwrap();
    assert!(cid_str.starts_with("codex:"));
    assert_eq!(cid_str.split_once(':').unwrap().1.len(), 8);
    assert!(matches!(
        codex["status"].as_str().unwrap(),
        "done" | "pending" | "aborted" | "unknown"
    ));
    assert!(codex["display_time"].is_string());
    assert!(codex["cwd_display"].is_string());
    // Default list omits noisy internal fields unless requested via --fields.
    assert!(codex.get("history_path").is_none());
    assert!(codex.get("resume_command").is_none());
    assert!(codex.get("corral_id").is_none());
    assert!(codex.get("keepalive_name").is_none());

    // Explicit `--fields` can still project any full session field on demand.
    let list_fields = env.run_json(&[
        "list",
        "--fields",
        "ref,runtime,corral_id,history_path,resume_command,size_kb",
    ]);
    let full_codex = list_fields["data"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["runtime"] == "codex")
        .unwrap();
    assert_eq!(full_codex["ref"], full_codex["corral_id"]);
    assert!(full_codex["history_path"].is_string());
    assert!(full_codex["resume_command"].is_string());
    assert!(full_codex["size_kb"].is_number());

    // 2. `--compact` forces JSON and uses lean COMPACT_FIELDS.
    let list_compact = env.run_json(&["list", "--compact"]);
    assert_eq!(list_compact["ok"], true);
    let compact_codex = list_compact["data"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["ref"].as_str().is_some_and(|r| r.starts_with("codex:")))
        .unwrap();
    assert!(compact_codex.get("ref").is_some());
    assert!(compact_codex.get("attention").is_some());
    assert!(compact_codex.get("resume_command").is_none());
    assert!(compact_codex.get("first_user").is_none());

    // 3. Unknown `--fields` emits exit code 2 (`usage_error`).
    let bad_fields = env
        .cmd(&["list", "--fields", "corral_id,bogus_field"])
        .output()
        .unwrap();
    assert_eq!(bad_fields.status.code(), Some(2));
    let bad_fields_json: Value = serde_json::from_slice(&bad_fields.stdout).unwrap();
    assert_eq!(bad_fields_json["ok"], false);
    assert_eq!(bad_fields_json["error"]["code"], "usage_error");

    // 4. Clap parse error in JSON-preferring command emits exit 2 JSON `usage_error`.
    let bad_flag = env.cmd(&["list", "--unknown-flag-xyz"]).output().unwrap();
    assert_eq!(bad_flag.status.code(), Some(2));
    let bad_flag_json: Value = serde_json::from_slice(&bad_flag.stdout).unwrap();
    assert_eq!(bad_flag_json["ok"], false);
    assert_eq!(bad_flag_json["error"]["code"], "usage_error");

    // 5. `search`: default JSON uses `sessions` (no duplicate `hits`), `--compact` preserves search metadata, `--deep` returns snippet, bad `--scope` exits 2.
    let search = env.run_json(&["search", "QuantumWidget77"]);
    assert_eq!(search["ok"], true);
    assert_eq!(search["meta"]["version"], 1);
    assert!(search["data"].get("hits").is_none());
    assert!(search["data"]["sessions"].is_array());

    let search_compact = env.run_json(&["search", "QuantumWidget77", "--compact"]);
    let hit = &search_compact["data"]["sessions"][0];
    assert!(hit.get("matched_fields").is_some());
    assert_eq!(hit["matched_via"], "quick");

    let search_deep = env.run_json(&["search", "DeepNeedle42", "--deep", "--scope", "activity"]);
    assert_eq!(search_deep["data"]["sessions"][0]["matched_via"], "deep");
    assert!(search_deep["data"]["sessions"][0]["snippet"]
        .as_str()
        .unwrap()
        .contains("DeepNeedle42"));

    let bad_scope = env
        .cmd(&["search", "foo", "--scope", "invalid_scope"])
        .output()
        .unwrap();
    assert_eq!(bad_scope.status.code(), Some(2));

    // 6. `show` flat payload + `control` + `session_origin` + `--out` summary.
    let cid = codex["ref"].as_str().unwrap();
    let show = env.run_json(&["show", cid]);
    assert_eq!(show["meta"]["version"], 1);
    assert_eq!(show["data"]["runtime"], "codex");
    assert!(show["data"]["control"].get("control").is_some());
    assert!(show["data"].get("session_origin").is_some());
    assert!(show["data"]["message_count_shown"].is_number());
    assert!(show["data"]["message_count_total"].is_number());
    let first_msg = &show["data"]["messages"][0];
    assert!(first_msg.get("role").is_some());
    assert!(first_msg.get("text").is_some());
    assert!(first_msg.get("origin").is_some());

    // `show --compact` strips internal metadata (`control`, `session_origin`, `resume_command`).
    let show_compact = env.run_json(&["show", cid, "--compact"]);
    assert!(show_compact["data"].get("control").is_none());
    assert!(show_compact["data"].get("session_origin").is_none());
    assert!(show_compact["data"].get("resume_command").is_none());
    assert!(show_compact["data"]["messages"].is_array());

    let show_out_file = env.root.join("show-out.json");
    let show_out = env.run_json(&["show", cid, "--out", show_out_file.to_str().unwrap()]);
    assert!(show_out_file.is_file());
    assert!(show_out["data"].get("messages").is_none());
    assert_eq!(
        show_out["data"]["output_path"],
        show_out_file.to_string_lossy().as_ref()
    );

    // 7. `peers` lean contract (no duplicated `touched_files`/`keepalive_name`/`last_agent` noise).
    let peers = env.run_json(&["peers", "--files"]);
    assert_eq!(peers["meta"]["version"], 1);
    assert!(peers["data"].get("next_commands").is_some());
    let first_peer = &peers["data"]["peers"][0];
    assert!(first_peer.get("ref").is_some());
    assert!(first_peer.get("state").is_some());
    assert!(first_peer.get("same_project").is_some());
    assert!(first_peer.get("control").is_some());
    assert!(first_peer.get("reachable").is_some());
    assert!(first_peer.get("touched_files").is_none());
    assert!(first_peer.get("keepalive_name").is_none());
    assert!(first_peer.get("last_agent").is_none());

    // 8. `share`: untruncated by default + `--format jsonl` stdout + `--tail`.
    let share = env.run_json(&["share", cid]);
    assert_eq!(share["data"]["schema"], "seshkit.transcript/v1");
    assert!(share["data"]["event_count"].as_u64().unwrap() >= 3);
    assert!(share["data"].get("counts").is_some());
    let events_arr = share["data"]["events"].as_array().unwrap();
    let has_full_output = events_arr.iter().any(|ev| {
        ev.get("output")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("OUTPUT_MARKER_") && s.contains("_END_MARKER"))
    });
    assert!(
        has_full_output,
        "share must not truncate tool output by default: {events_arr:?}"
    );

    let share_jsonl_out = env
        .cmd(&["share", cid, "--format", "jsonl", "--tail", "2"])
        .output()
        .unwrap();
    assert!(share_jsonl_out.status.success());
    let jsonl_lines: Vec<Value> = String::from_utf8_lossy(&share_jsonl_out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // `session_meta` header + 2 tailed event lines = 3 JSONL records.
    assert_eq!(jsonl_lines.len(), 3);
    assert_eq!(jsonl_lines[0]["type"], "session_meta");

    // 9. `context <session>` handoff mode vs `context --project` summary mode.
    let ctx_sess = env.run_json(&["context", cid]);
    assert_eq!(ctx_sess["meta"]["version"], 1);
    assert!(ctx_sess["data"].get("handoff_package").is_some());
    assert!(ctx_sess["data"].get("suggested_prompt").is_some());
    assert!(ctx_sess["data"].get("resume_command").is_some());

    let ctx_proj = env.run_json(&["context", "--project", env.project_dir.to_str().unwrap()]);
    assert!(ctx_proj["data"].get("project").is_some());
    assert!(ctx_proj["data"].get("active_count").is_some());
    assert!(ctx_proj["data"].get("sessions").is_some());

    // 10. Multi-word `describe run submit`, `diagnose`, `export`, non-TTY bare `corral`, aliases, `-v`.
    let desc_sub = env.run_json(&["describe", "run", "submit"]);
    assert_eq!(desc_sub["data"]["name"], "run submit");
    assert!(desc_sub["data"].get("args").is_some());

    let diag = env.run_json(&["diagnose"]);
    assert!(diag["data"].get("events_log").is_some());
    assert!(diag["data"].get("tmux_version").is_some());
    assert!(diag["data"].get("keepalive_server").is_some());
    assert!(diag["data"].get("install_channel").is_some());

    let exp = env.run_json(&[
        "export",
        "--status",
        "done",
        "--cwd",
        env.project_dir.to_str().unwrap(),
    ]);
    assert_eq!(exp["ok"], true);
    assert!(!exp["data"]["sessions"].as_array().unwrap().is_empty());

    let bare = env.cmd(&["--limit", "5"]).output().unwrap();
    assert!(bare.status.success());
    let bare_arr: Value = serde_json::from_slice(&bare.stdout).unwrap();
    assert!(bare_arr.is_array());

    let agy_alias = env.run_json(&["antigravity", "--dry-run", "--json"]);
    assert_eq!(agy_alias["runtime"], "antigravity");
    let cursor_alias = env.run_json(&["cursor-agent", "--dry-run", "--json"]);
    assert_eq!(cursor_alias["runtime"], "cursor");
    let agent_alias = env.run_json(&["agent", "--dry-run", "--json"]);
    assert_eq!(agent_alias["runtime"], "cursor");

    let short_v = env.cmd(&["-v"]).output().unwrap();
    assert!(short_v.status.success());
    assert!(String::from_utf8_lossy(&short_v.stdout).starts_with("corral "));
}

#[test]
fn p0_a2a_unified_pause_send_and_run_store_contracts() {
    let env = IsolatedEnv::new("p0-a2a");
    let control_root = env.config.join("corral").join("control");
    std::fs::create_dir_all(&control_root).unwrap();

    // 1. Legacy `a2a-state.json` migration + canonical `a2a-pause.json` parity.
    std::fs::write(
        control_root.join("a2a-state.json"),
        r#"{"paused":true,"reason":"legacy-stop","updated_at":1700000000.0}"#,
    )
    .unwrap();
    let st_legacy = env.run_json(&["a2a", "status"]);
    assert_eq!(st_legacy["data"]["paused"], true);
    assert_eq!(st_legacy["data"]["reason"], "legacy-stop");

    let pause_res = env.run_json(&["a2a", "pause", "--reason", "ops-freeze"]);
    assert_eq!(pause_res["data"]["paused"], true);
    assert!(control_root.join("a2a-pause.json").is_file());

    // `corral internal a2a-dispatch status` shares the same canonical pause file.
    let plugin_st = env.run_json(&["internal", "a2a-dispatch", "status"]);
    assert_eq!(plugin_st["data"]["paused"], true);
    assert_eq!(plugin_st["data"]["reason"], "ops-freeze");

    // `corral send` rejects new A2A messages while paused.
    let send_paused = env
        .cmd(&["send", "codex:01a20000", "hello"])
        .output()
        .unwrap();
    assert!(!send_paused.status.success());
    let send_paused_json: Value = serde_json::from_slice(&send_paused.stdout).unwrap();
    assert_eq!(send_paused_json["error"]["code"], "a2a_paused");

    let resume_res = env.run_json(&["a2a", "resume"]);
    assert_eq!(resume_res["data"]["paused"], false);

    // 2. `corral send` positional message + `--prompt-file -` stdin + self-target rejection.
    let dry_pos = env.run_json(&[
        "send",
        "codex:01a20000",
        "Check PR",
        "--from-agent",
        "claude:11111111",
        "--dry-run",
        "--ask",
    ]);
    assert_eq!(dry_pos["data"]["dry_run"], true);
    assert!(dry_pos["data"]["prompt"]
        .as_str()
        .unwrap()
        .contains("Check PR"));
    assert!(dry_pos["data"]["prompt"]
        .as_str()
        .unwrap()
        .contains("report"));

    use std::io::Write;
    let mut stdin_child = env
        .cmd(&[
            "send",
            "codex:01a20000",
            "--prompt-file",
            "-",
            "--no-reply-footer",
            "--no-report-back",
            "--dry-run",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    stdin_child
        .stdin
        .take()
        .unwrap()
        .write_all(b"Prompt from stdin")
        .unwrap();
    let stdin_out = stdin_child.wait_with_output().unwrap();
    assert!(stdin_out.status.success());
    let stdin_json: Value = serde_json::from_slice(&stdin_out.stdout).unwrap();
    assert!(stdin_json["data"]["prompt"]
        .as_str()
        .unwrap()
        .contains("Prompt from stdin"));

    let self_send = env
        .cmd(&["send", "codex:01a20000", "loop", "--dry-run"])
        .env("CORRAL_RUNTIME", "codex")
        .env("CORRAL_SESSION_ID", "01a20000-0000-7000-8000-000000000002")
        .output()
        .unwrap();
    assert_eq!(self_send.status.code(), Some(5));
    let self_json: Value = serde_json::from_slice(&self_send.stdout).unwrap();
    assert_eq!(self_json["error"]["code"], "self_target");

    // 3. Seeded `RunStore` rows verify `run status`, `run wait`, `run message`, `run withdraw`, `run list --mine`, and `a2a ledger` (`pairs[]`).
    let store = seshctl_core::store::RunStore::new(Some(control_root.clone()), None, None).unwrap();
    let spec1 = serde_json::json!({
        "kind": "send",
        "target": "codex:01a20000",
        "prompt": "initial prompt"
    });
    let mut init1 = serde_json::Map::new();
    init1.insert("execution".into(), Value::String("completed".into()));
    init1.insert("delivery".into(), Value::String("delivered".into()));
    init1.insert("mode".into(), Value::String("a2a".into()));
    init1.insert(
        "session_ref".into(),
        Value::String("codex:01a20000-0000-7000-8000-000000000002".into()),
    );
    init1.insert(
        "target".into(),
        Value::String("codex:01a20000-0000-7000-8000-000000000002".into()),
    );
    init1.insert("runtime".into(), Value::String("codex".into()));
    init1.insert(
        "session_id".into(),
        Value::String("01a20000-0000-7000-8000-000000000002".into()),
    );
    init1.insert(
        "from_agent".into(),
        Value::String("claude:11111111-2222-4333-8444-555555555555".into()),
    );
    init1.insert("sender".into(), Value::String("agent-alpha".into()));
    init1.insert("hop".into(), Value::from(4));
    let (run1, _) = store
        .create("agent-alpha", "k-run-1", &spec1, &init1)
        .unwrap();
    let run1_id = run1["run_id"].as_str().unwrap().to_string();

    let spec2 = serde_json::json!({
        "kind": "send",
        "target": "claude:11111111",
        "prompt": "second prompt"
    });
    let mut init2 = serde_json::Map::new();
    init2.insert("execution".into(), Value::String("queued".into()));
    init2.insert("delivery".into(), Value::String("accepted".into()));
    init2.insert("mode".into(), Value::String("a2a".into()));
    init2.insert("target".into(), Value::String("claude:11111111".into()));
    init2.insert("runtime".into(), Value::String("claude".into()));
    init2.insert(
        "session_id".into(),
        Value::String("11111111-2222-4333-8444-555555555555".into()),
    );
    init2.insert("sender".into(), Value::String("other-actor".into()));
    let (run2, _) = store
        .create("other-actor", "k-run-2", &spec2, &init2)
        .unwrap();
    let run2_id = run2["run_id"].as_str().unwrap().to_string();
    let run2_ver = seshctl_core::store::run_version(&run2);

    // Hop limit >= 4 rejected when `--reply-to <run1_id>` replies back to sender.
    let hop_err = env
        .cmd(&[
            "send",
            "claude:11111111",
            "next hop",
            "--from-agent",
            "codex:01a20000",
            "--reply-to",
            &run1_id,
        ])
        .output()
        .unwrap();
    assert_eq!(hop_err.status.code(), Some(5));
    let hop_json: Value = serde_json::from_slice(&hop_err.stdout).unwrap();
    assert_eq!(hop_json["error"]["code"], "chain_budget_exhausted");

    // `run message` enqueues & `run withdraw` withdraws cleanly using `--if-version`.
    let msg_res = env
        .cmd(&[
            "run",
            "message",
            &run2_id,
            "--prompt",
            "follow up note",
            "--if-version",
            &run2_ver,
        ])
        .env("CORRAL_SUPERVISOR", "0")
        .output()
        .unwrap();
    assert!(
        msg_res.status.success(),
        "run message failed: {}",
        String::from_utf8_lossy(&msg_res.stdout)
    );
    let msg_json: Value = serde_json::from_slice(&msg_res.stdout).unwrap();
    let msg_id = msg_json["data"]["message_id"].as_str().unwrap().to_string();
    let ver_after_msg = msg_json["data"]["run"]["version"]
        .as_str()
        .unwrap()
        .to_string();

    let wd_res = env.run_json(&[
        "run",
        "withdraw",
        &run2_id,
        "--message-id",
        &msg_id,
        "--if-version",
        &ver_after_msg,
    ]);
    assert_eq!(wd_res["ok"], true);
    assert_eq!(wd_res["data"]["message"]["state"], "withdrawn");

    // Multi-id `run status` + `run list --mine` + `a2a ledger` (`pairs[]`).
    let multi_st = env.run_json(&["run", "status", &run1_id, &run2_id]);
    assert_eq!(multi_st["data"]["runs"].as_array().unwrap().len(), 2);

    let mine_list = env
        .cmd(&["run", "list", "--mine", "-n", "5"])
        .env("CORRAL_ACTOR", "agent-alpha")
        .output()
        .unwrap();
    assert!(mine_list.status.success());
    let mine_json: Value = serde_json::from_slice(&mine_list.stdout).unwrap();
    assert_eq!(mine_json["data"]["count"], 1);
    assert_eq!(mine_json["data"]["runs"][0]["run_id"], run1_id);

    let ledger = env.run_json(&["a2a", "ledger", "--hours", "24"]);
    assert!(ledger["data"]["entries"].is_array());
    assert!(!ledger["data"]["pairs"].as_array().unwrap().is_empty());
}

#[test]
fn p1_p2_plugins_internal_sqlite_skills_and_remote_account() {
    let env = IsolatedEnv::new("p1-p2");

    // 1. `plugin init`, `plugin list`, `plugin disable`/`enable`, `plugin doctor --fix`, `plugin upgrade`.
    let plugin_ws = env.root.join("my-plugin");
    let init_res = env.run_json(&[
        "plugin",
        "init",
        "demo",
        "--dest-dir",
        plugin_ws.to_str().unwrap(),
    ]);
    assert_eq!(init_res["ok"], true);
    assert!(plugin_ws.join("plugin.json").is_file());

    let pinst = env.run_json(&[
        "plugin",
        "install",
        plugin_ws.to_str().unwrap(),
        "--editable",
    ]);
    assert_eq!(pinst["ok"], true);
    assert_eq!(pinst["data"]["name"], "demo");

    let plist = env.run_json(&["plugin", "list"]);
    assert_eq!(plist["meta"]["version"], 1);
    let pdis = env.run_json(&["plugin", "disable", "demo"]);
    assert_eq!(pdis["data"]["enabled"], false);
    let pena = env.run_json(&["plugin", "enable", "demo"]);
    assert_eq!(pena["data"]["enabled"], true);
    let pdoc = env.run_json(&["plugin", "doctor", "--fix"]);
    assert_eq!(pdoc["ok"], true);
    let pupg = env.run_json(&["plugin", "upgrade", "--dry-run"]);
    assert_eq!(pupg["ok"], true);
    let prm = env.run_json(&["plugin", "remove", "demo", "--purge-state"]);
    assert_eq!(prm["data"]["removed"], true);

    // 2. `internal lease` and `internal hidden` + list hiding integration.
    let list_before = env.run_json(&["list", "--fields", "runtime,key"]);
    let codex_ref = list_before["data"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["runtime"] == "codex")
        .unwrap()["key"]
        .as_str()
        .unwrap()
        .to_string();

    let hid_add = env.run_json(&[
        "internal",
        "hidden",
        "add",
        "--session-key",
        &codex_ref,
        "--owner",
        "test-hide",
    ]);
    assert_eq!(hid_add["ok"], true);
    let hid_list = env.run_json(&["internal", "hidden", "list"]);
    assert_eq!(hid_list["data"]["sessions"].as_array().unwrap().len(), 1);

    let list_hidden = env.run_json(&["list", "--fields", "runtime,key"]);
    assert!(!list_hidden["data"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["key"] == codex_ref));

    let list_inc = env.run_json(&["list", "--include-hidden", "--fields", "runtime,key"]);
    assert!(list_inc["data"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["key"] == codex_ref));

    let hid_rm = env.run_json(&["internal", "hidden", "remove", "--session-key", &codex_ref]);
    assert_eq!(hid_rm["data"]["removed"], 1);

    let lease_acq = env.run_json(&[
        "internal",
        "lease",
        "acquire",
        "--owner",
        "wf-1",
        "--lease-id",
        "lease-1",
        "--keepalive",
        "corral-codex-1",
        "--ttl",
        "60",
    ]);
    assert_eq!(lease_acq["data"]["lease_id"], "lease-1");
    let lease_lst = env.run_json(&["internal", "lease", "list"]);
    assert_eq!(lease_lst["data"]["leases"].as_array().unwrap().len(), 1);
    let lease_rel = env.run_json(&[
        "internal",
        "lease",
        "release",
        "--owner",
        "wf-1",
        "--lease-id",
        "lease-1",
    ]);
    assert_eq!(lease_rel["data"]["released"], true);

    // 3. `skills status --runtime claude`.
    std::fs::create_dir_all(env.home.join(".claude").join("skills")).unwrap();
    let sk = env.run_json(&["skills", "status", "--runtime", "claude"]);
    assert_eq!(sk["meta"]["version"], 1);
    assert_eq!(sk["data"]["targets"].as_array().unwrap().len(), 1);

    // 4. `remote login|whoami|logout` + top-level `whoami|logout`.
    let acct_path = env.cache.join("corral").join("remote").join("account.json");
    std::fs::create_dir_all(acct_path.parent().unwrap()).unwrap();
    std::fs::write(
        &acct_path,
        r#"{"token":"gho_demo","login":"octocat","relay_url":"https://relay.example.com"}"#,
    )
    .unwrap();
    let who = env.run_json(&["whoami", "--json"]);
    assert_eq!(who["data"]["logged_in"], true);
    assert_eq!(who["data"]["login"], "octocat");
    let rwho = env.run_json(&["remote", "whoami", "--json"]);
    assert_eq!(rwho["data"]["logged_in"], true);

    let rlog = env.run_json(&["remote", "logout", "--json"]);
    assert_eq!(rlog["data"]["logged_out"], true);
    assert!(!acct_path.exists());
    let who_after = env.run_json(&["whoami", "--json"]);
    assert_eq!(who_after["data"]["logged_in"], false);

    // 5. External `corral-*` PATH binary discovery + unknown subcommand diagnostics.
    let bin_dir = env.root.join("path-bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let ext_bin = bin_dir.join("corral-helloext");
    std::fs::write(&ext_bin, "#!/bin/sh\necho \"ext-ok:$*\"\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ext_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path_var = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let ext_out = env
        .cmd(&["helloext", "--flag"])
        .env("PATH", &path_var)
        .output()
        .unwrap();
    assert!(ext_out.status.success());
    assert!(String::from_utf8_lossy(&ext_out.stdout).contains("ext-ok:--flag"));

    let unknown = env.cmd(&["not-a-real-cmd"]).output().unwrap();
    assert!(!unknown.status.success());
}

#[test]
fn run_create_dry_run_passthrough_runtime_args_and_help_surface() {
    let env = IsolatedEnv::new("run-create-passthrough");

    // 1. `corral run create --dry-run --json -- <runtime-args...>` preserves passthrough args
    //    at the tail of `data.argv` without leaking the `--` separator.
    let dry = env.run_json(&[
        "run",
        "create",
        "--runtime",
        "pi",
        "--cwd",
        env.root.to_str().unwrap(),
        "--model",
        "deepseek-v4.1-flash",
        "--prompt",
        "hello",
        "--dry-run",
        "--json",
        "--",
        "--no-skills",
        "--skill",
        "/tmp/s/SKILL.md",
    ]);
    assert_eq!(dry["ok"], true);
    assert_eq!(dry["data"]["dry_run"], true);
    assert_eq!(dry["data"]["runtime"], "pi");
    assert_eq!(
        dry["data"]["runtime_args"],
        serde_json::json!(["--no-skills", "--skill", "/tmp/s/SKILL.md"])
    );
    let argv: Vec<String> = dry["data"]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(
        !argv.contains(&"--".to_string()),
        "must not leak `--` into argv: {argv:?}"
    );
    assert!(
        argv.windows(3)
            .any(|w| w == ["--no-skills", "--skill", "/tmp/s/SKILL.md"]),
        "argv missing passthrough runtime_args: {argv:?}"
    );
    assert!(
        argv.windows(2)
            .any(|w| w == ["--model", "deepseek-v4.1-flash"]),
        "argv missing --model: {argv:?}"
    );

    // 2. Top-level `--help` hides internal plumbing / compat aliases while keeping them callable.
    let help_out = env.cmd(&["--help"]).output().unwrap();
    assert!(help_out.status.success());
    let help_text = String::from_utf8_lossy(&help_out.stdout);
    for hidden in [
        "\n  scan ",
        "\n  flex ",
        "\n  control ",
        "\n  daemon ",
        "\n  gateway ",
        "\n  worker ",
        "\n  reclaim ",
        "\n  remote-status ",
        "\n  remote-pair ",
    ] {
        assert!(
            !help_text.contains(hidden),
            "internal command {hidden:?} should be hidden from top-level --help"
        );
    }
    for compat in ["scan", "control", "daemon"] {
        let sub_help = env.cmd(&[compat, "--help"]).output().unwrap();
        assert!(
            sub_help.status.success(),
            "hidden command {compat} must remain callable"
        );
    }

    // 3. `corral describe run create --compact` documents `-- <runtime-args...>`, risk, and runtime choices.
    let desc = env.run_json(&["describe", "run", "create", "--compact"]);
    assert_eq!(desc["ok"], true);
    assert_eq!(desc["data"]["risk"], "write_local");
    let desc_str = desc.to_string();
    assert!(desc_str.contains("runtime-args"));
    assert!(desc_str.contains("deepseek-v4.1-flash"));
}

#[test]
fn deep_link_cli_outputs_and_commands() {
    let env = IsolatedEnv::new("deep-links");

    // Seed a paired host_id in remote.json (IsolatedEnv routes CORRAL_CACHE_DIR to env.cache/corral).
    let remote_dir = env.cache.join("corral/remote");
    std::fs::create_dir_all(&remote_dir).unwrap();
    std::fs::write(
        remote_dir.join("remote.json"),
        r#"{"host_id":"ABCDEF1234567890"}"#,
    )
    .unwrap();

    // Seed a Codex rollout session.
    let now = chrono::Utc::now();
    let codex_dir = env
        .home
        .join(".codex/sessions")
        .join(now.format("%Y/%m/%d").to_string());
    std::fs::create_dir_all(&codex_dir).unwrap();
    let sid = "01a20000-0000-7000-8000-000000000099";
    let t0 = (now - chrono::Duration::seconds(20))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let t1 = (now - chrono::Duration::seconds(19))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let t2 = (now - chrono::Duration::seconds(18))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    std::fs::write(
        codex_dir.join(format!("rollout-fixture-{sid}.jsonl")),
        format!(
            concat!(
                "{{\"type\":\"session_meta\",\"timestamp\":\"{t0}\",\"payload\":{{\"id\":\"{sid}\",\"cwd\":\"{cwd}\"}}}}\n",
                "{{\"type\":\"event_msg\",\"timestamp\":\"{t1}\",\"payload\":{{\"type\":\"user_message\",\"message\":\"Verify DeepLinkBeacon99\"}}}}\n",
                "{{\"type\":\"event_msg\",\"timestamp\":\"{t2}\",\"payload\":{{\"type\":\"task_complete\",\"turn_id\":\"t1\",\"last_agent_message\":\"DeepLinkBeacon99 done\"}}}}\n"
            ),
            cwd = env.project_dir.display(),
            sid = sid,
            t0 = t0,
            t1 = t1,
            t2 = t2,
        ),
    )
    .unwrap();

    // 1. `corral list --json` emits `link` with corral_id and 8-char host prefix.
    let listed = env.run_json(&["list", "--fresh", "--json"]);
    assert_eq!(listed["ok"], true, "listed={listed}");
    let sessions = listed["data"]["sessions"]
        .as_array()
        .expect("sessions array");
    let first = sessions
        .iter()
        .find(|s| s["title"].as_str() == Some("Verify DeepLinkBeacon99"))
        .unwrap_or_else(|| panic!("seeded session {sid} missing in listed={listed}"));
    let cid = first["ref"].as_str().unwrap().to_string();
    let expected_link = format!("corral://session/{cid}?host=abcdef12");
    assert_eq!(first["link"].as_str(), Some(expected_link.as_str()));

    // 2. `corral list --fields ref,link --json` projects `link` cleanly.
    let projected = env.run_json(&["list", "--fresh", "--fields", "ref,link", "--json"]);
    assert_eq!(projected["ok"], true);
    let proj_sessions = projected["data"]["sessions"].as_array().unwrap();
    assert!(
        proj_sessions
            .iter()
            .any(|s| s["link"].as_str() == Some(expected_link.as_str())),
        "expected {expected_link} in projected={projected}"
    );

    // 3. `corral search --json` and `--format tsv` carry `link`.
    let searched = env.run_json(&["search", "DeepLinkBeacon99", "--fresh", "--json"]);
    assert_eq!(searched["ok"], true);
    assert_eq!(
        searched["data"]["sessions"][0]["link"].as_str(),
        Some(expected_link.as_str())
    );
    let search_tsv = env
        .cmd(&["search", "DeepLinkBeacon99", "--fresh", "--format", "tsv"])
        .output()
        .unwrap();
    assert!(search_tsv.status.success());
    let search_tsv_str = String::from_utf8_lossy(&search_tsv.stdout);
    assert!(search_tsv_str.contains(&expected_link), "{search_tsv_str}");

    // 4. `corral show --compact` includes `link`, and `corral show <corral://...>` unwraps deep links!
    let shown = env.run_json(&["show", &expected_link, "--compact"]);
    assert_eq!(shown["ok"], true);
    assert_eq!(shown["data"]["link"].as_str(), Some(expected_link.as_str()));

    let shown_text = env
        .cmd(&["show", &cid, "--format", "text"])
        .output()
        .unwrap();
    assert!(shown_text.status.success());
    let shown_text_str = String::from_utf8_lossy(&shown_text.stdout);
    assert!(
        shown_text_str.contains(&format!("link: {expected_link}")),
        "{shown_text_str}"
    );

    // 5. `corral link` (text, --no-host, --view terminal --split --json) & `corral open --dry-run`.
    let link_text = env.cmd(&["link", &cid]).output().unwrap();
    assert!(link_text.status.success());
    assert_eq!(
        String::from_utf8_lossy(&link_text.stdout).trim(),
        expected_link
    );

    let link_opts = env.run_json(&[
        "link",
        &cid,
        "--no-host",
        "--view",
        "terminal",
        "--split",
        "--json",
    ]);
    assert_eq!(link_opts["ok"], true);
    assert_eq!(
        link_opts["data"]["link"].as_str(),
        Some(format!("corral://session/{cid}?view=terminal&mode=split").as_str())
    );

    let opened_dry = env.run_json(&["open", &cid, "--dry-run", "--json"]);
    assert_eq!(opened_dry["ok"], true);
    assert_eq!(opened_dry["data"]["opened"], false);
    assert_eq!(opened_dry["data"]["dry_run"], true);
    assert_eq!(
        opened_dry["data"]["link"].as_str(),
        Some(expected_link.as_str())
    );

    // 6. `corral describe link` and `corral describe open` are documented.
    let desc_link = env.run_json(&["describe", "link", "--json"]);
    assert_eq!(desc_link["ok"], true);
    let desc_open = env.run_json(&["describe", "open", "--json"]);
    assert_eq!(desc_open["ok"], true);
}
