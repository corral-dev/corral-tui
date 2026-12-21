//! Cross-repo Wire JSON contract & state-machine invariant regression tests.
//!
//! Guards the three core invariants across `corral-core` / `corral-remote` and
//! validates the shared `wire_contract_v1.json` fixture consumed by `Corral/apple`:
//! 1. Alias mutual-exclusion invariant (`resolve_hosted_aliases_with`)
//! 2. Model-effort consistency invariant (`normalize_selection` across runtimes)
//! 3. Wire JSON contract snapshot (`sessions_list`, `session_messages`, `kind: "model"` push)

use std::collections::BTreeMap;

use corral_core::model_switch::{normalize_selection, ModelOption};
use corral_core::scanner::resolve_hosted_aliases_with;
use corral_core::snapshot::{SidebarSnapshot, SnapshotSession};
use corral_remote::protocol::ChannelId;
use corral_remote::push::SubscriptionHub;
use corral_remote::rpc::session_list::build_session_summary_payload;
use serde_json::{json, Value};
use tokio::sync::mpsc;

fn make_session(
    source: &str,
    id: &str,
    keepalive_ident: Option<&str>,
    time_source: &str,
    path: &str,
    size_kb: f64,
    title: &str,
) -> SnapshotSession {
    SnapshotSession {
        source: source.into(),
        id: id.into(),
        short_id: id.chars().take(8).collect(),
        keepalive_name: keepalive_ident.map(|ident| format!("corral-{source}-{ident}")),
        path: path.into(),
        cwd: "/tmp/proj".into(),
        cwd_display: "/tmp/proj".into(),
        mtime: 1_796_500_000.0,
        display_time: "just now".into(),
        time_source: time_source.into(),
        event_time: Some(1_796_500_000.0),
        file_mtime: 1_796_500_000.0,
        size_bytes: (size_kb * 1024.0) as u64,
        size_kb,
        native_title: Some(title.into()),
        fallback_title: title.into(),
        status_tag: "✅已完成".into(),
        completion_id: format!("{source}:done:turn-1"),
        terminal_error_kind: None,
        terminal_error_retryable: None,
        superseded_by: None,
        live: keepalive_ident.is_some(),
        pid: keepalive_ident.map(|_| 12345),
        pid_started_at: None,
        first_user_msg: "hello".into(),
        last_user_msg: "hello".into(),
        last_agent_msg: "done".into(),
        last_msg_role: Some("assistant".into()),
        loop_count: Some(1),
        viewed_at: None,
    }
}

fn model_opt(id: &str, label: &str, efforts: &[&str]) -> ModelOption {
    ModelOption {
        id: id.into(),
        label: label.into(),
        efforts: efforts.iter().map(|s| (*s).into()).collect(),
        provider: None,
        default_effort: efforts.first().map(|s| (*s).into()),
        variant_ids: BTreeMap::new(),
        cacheable: None,
    }
}

#[test]
fn invariant_alias_mutual_exclusion_never_aliases_an_active_snapshot_key() {
    let canonical = make_session(
        "antigravity",
        "769a1150-ed3d-4e59-824b-58f839ebd08b",
        Some("8616f7a7"),
        "event",
        "/tmp/769a1150.jsonl",
        400.0,
        "Contract Canonical Session",
    );
    let provisional_alive = make_session(
        "antigravity",
        "8616f7a7",
        Some("8616f7a7"),
        "provisional",
        "",
        0.0,
        "Antigravity · 新会话",
    );

    // When both keys are alive in the same snapshot, `8616f7a7` must NEVER be emitted as an alias.
    let mut both = BTreeMap::new();
    both.insert(
        "antigravity".to_string(),
        vec![canonical.clone(), provisional_alive],
    );
    let snap_both = SidebarSnapshot {
        version: 2,
        order: vec!["antigravity".into()],
        sessions: both,
    };
    let aliases_both = resolve_hosted_aliases_with(&snap_both, &[]);
    assert!(
        !aliases_both.contains_key("antigravity:8616f7a7"),
        "active snapshot key must never appear as an alias source: {aliases_both:?}"
    );

    // When the provisional key is no longer an independent session in the snapshot,
    // the promotion alias `antigravity:8616f7a7 -> antigravity:769a1150-...` is emitted.
    let mut promoted_only = BTreeMap::new();
    promoted_only.insert("antigravity".to_string(), vec![canonical]);
    let snap_promoted = SidebarSnapshot {
        version: 2,
        order: vec!["antigravity".into()],
        sessions: promoted_only,
    };
    let aliases_promoted = resolve_hosted_aliases_with(&snap_promoted, &[]);
    assert_eq!(
        aliases_promoted
            .get("antigravity:8616f7a7")
            .map(String::as_str),
        Some("antigravity:769a1150-ed3d-4e59-824b-58f839ebd08b")
    );
}

#[test]
fn invariant_model_effort_consistency_across_all_runtimes() {
    let agy_catalog = vec![
        model_opt("gemini-pro-orchestrator-neon", "Orchestrator (Neon)", &[]),
        model_opt("gemini-4-neon", "Gemini 4 Neon", &["low", "medium", "high"]),
    ];
    assert_eq!(
        normalize_selection(
            "antigravity",
            Some("gemini-pro-orchestrator-neon"),
            Some("high"),
            &agy_catalog
        ),
        (Some("gemini-pro-orchestrator-neon".into()), None)
    );
    assert_eq!(
        normalize_selection(
            "antigravity",
            Some("gemini-4-neon"),
            Some("ultra"),
            &agy_catalog
        ),
        (Some("gemini-4-neon".into()), None)
    );
    assert_eq!(
        normalize_selection(
            "antigravity",
            Some("gemini-4-neon"),
            Some("high"),
            &agy_catalog
        ),
        (Some("gemini-4-neon".into()), Some("high".into()))
    );

    // Pi runtime must also sanitize efforts against catalog (both full provider/id and short id).
    let pi_catalog = vec![
        model_opt("openai/gpt-5-nano", "GPT-5 Nano", &[]),
        model_opt("anthropic/claude-opus", "Claude Opus", &["off", "high"]),
    ];
    assert_eq!(
        normalize_selection("pi", Some("openai/gpt-5-nano:high"), None, &pi_catalog),
        (Some("openai/gpt-5-nano".into()), None)
    );
    assert_eq!(
        normalize_selection("pi", Some("claude-opus:ultra"), None, &pi_catalog),
        (Some("anthropic/claude-opus".into()), None)
    );
    assert_eq!(
        normalize_selection("pi", Some("claude-opus:high"), None, &pi_catalog),
        (Some("anthropic/claude-opus".into()), Some("high".into()))
    );

    // Codex / Claude / OpenCode / Cursor generic path must enforce the same invariant.
    let codex_catalog = vec![
        model_opt("gpt-5.4", "GPT-5.4", &["low", "medium", "high"]),
        model_opt("gpt-5-mini", "GPT-5 Mini", &[]),
    ];
    for rt in ["codex", "claude", "opencode", "cursor"] {
        assert_eq!(
            normalize_selection(rt, Some("gpt-5-mini"), Some("high"), &codex_catalog),
            (Some("gpt-5-mini".into()), None),
            "runtime {rt} must clear effort for effortless model"
        );
        assert_eq!(
            normalize_selection(rt, Some("gpt-5.4"), Some("max"), &codex_catalog),
            (Some("gpt-5.4".into()), None),
            "runtime {rt} must clear unsupported effort"
        );
        assert_eq!(
            normalize_selection(rt, Some("gpt-5.4"), Some("high"), &codex_catalog),
            (Some("gpt-5.4".into()), Some("high".into())),
            "runtime {rt} must preserve supported effort"
        );
    }
}

#[test]
fn wire_json_contract_v1_matches_rust_wire_emitters() {
    let fixture_raw = include_str!("fixtures/wire_contract_v1.json");
    let contract: Value = serde_json::from_str(fixture_raw).expect("valid wire_contract_v1.json");
    assert_eq!(contract["schema_version"], 1);

    // 1. Validate `sessions_list` summary keys produced by `build_session_summary_payload`.
    let canonical = make_session(
        "antigravity",
        "769a1150-ed3d-4e59-824b-58f839ebd08b",
        Some("deadbeef"),
        "event",
        "/tmp/769a1150.jsonl",
        400.0,
        "Contract Canonical Session",
    );
    let emitted_summary = build_session_summary_payload(&canonical);
    let fixture_summary = &contract["sessions_list"]["sessions"][0];
    for required_key in [
        "key",
        "id",
        "short_id",
        "runtime",
        "title",
        "cwd",
        "live",
        "hosted",
        "status_tag",
        "completion_id",
        "size_kb",
    ] {
        assert!(
            emitted_summary.get(required_key).is_some(),
            "Rust emitter missing required summary key `{required_key}`"
        );
        assert!(
            fixture_summary.get(required_key).is_some(),
            "Contract fixture missing required summary key `{required_key}`"
        );
    }
    assert_eq!(emitted_summary["key"], fixture_summary["key"]);
    assert_eq!(emitted_summary["runtime"], fixture_summary["runtime"]);

    // 2. Validate `aliases` emitted by `resolve_hosted_aliases_with`.
    let mut map = BTreeMap::new();
    map.insert("antigravity".to_string(), vec![canonical]);
    let snap = SidebarSnapshot {
        version: 2,
        order: vec!["antigravity".into()],
        sessions: map,
    };
    let emitted_aliases = resolve_hosted_aliases_with(&snap, &[]);
    assert_eq!(
        serde_json::to_value(&emitted_aliases).unwrap(),
        contract["sessions_list"]["aliases"]
    );

    // 3. Validate `kind: "model"` push event emitted by `SubscriptionHub::push_session_model`.
    let hub = SubscriptionHub::new();
    let ch: ChannelId = [9u8; 16];
    let (tx, mut rx) = mpsc::unbounded_channel();
    hub.register_channel(ch, tx);
    hub.watch_session(
        &ch,
        "antigravity:769a1150-ed3d-4e59-824b-58f839ebd08b".into(),
        0,
        0,
        1,
        true,
        "done".into(),
        "none".into(),
    );

    let catalog = contract["model_push_event"]["model_catalog"].clone();
    hub.push_session_model(
        &ch,
        "antigravity:769a1150-ed3d-4e59-824b-58f839ebd08b",
        Some("gemini-pro-orchestrator-neon"),
        None,
        Some(&catalog),
    );
    let frame_json: Value = rx.try_recv().expect("expected model push frame");
    assert_eq!(frame_json["t"], "evt");
    assert_eq!(
        frame_json["c"],
        "session:antigravity:769a1150-ed3d-4e59-824b-58f839ebd08b"
    );
    assert_eq!(frame_json["d"], contract["model_push_event"]);

    // 4. Validate `session_messages` carries explicit model/reasoning_level/model_catalog keys.
    let msg = &contract["session_messages"];
    assert_eq!(msg["kind"], "snapshot");
    assert_eq!(msg["model"], json!("gemini-pro-orchestrator-neon"));
    assert!(msg["reasoning_level"].is_null());
    assert_eq!(msg["model_catalog"]["runtime"], "antigravity");
}
