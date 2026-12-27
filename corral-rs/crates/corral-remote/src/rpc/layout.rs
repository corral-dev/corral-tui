//! Layout, projects, runtimes, and active runs RPC handlers.

use std::collections::{BTreeMap, HashMap};

use serde_json::{json, Value};

use crate::protocol::{err_response, ok_response};
use crate::rpc::{load_cached_or_fresh_snapshot, project_label_for_cwd};
use crate::worker::RpcContext;
use corral_core::control::{
    detect_installed_runtimes, installed_launch_runtime_descriptors, installed_runtime_descriptors,
};

fn load_group_updated_at_map(db_path: &std::path::Path) -> HashMap<String, f64> {
    let mut map = HashMap::new();
    let Ok(conn) =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return map;
    };
    let Ok(mut stmt) = conn.prepare("SELECT group_id, updated_at FROM split_group") else {
        return map;
    };
    if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))) {
        for (gid, ts) in rows.flatten() {
            map.insert(gid, ts);
        }
    }
    map
}

pub fn layout_wire_payload(snap: &corral_core::layout::LayoutSnapshot) -> Value {
    layout_wire_payload_with_db(
        snap,
        &corral_core::layout::LayoutStore::default_store().path,
    )
}

pub(crate) fn layout_wire_payload_with_db(
    snap: &corral_core::layout::LayoutSnapshot,
    db_path: &std::path::Path,
) -> Value {
    let updated_map = if snap.groups.is_empty() {
        HashMap::new()
    } else {
        load_group_updated_at_map(db_path)
    };
    let groups: Vec<Value> = snap
        .groups
        .iter()
        .map(|g| {
            let updated_at = updated_map.get(&g.group_id).copied().unwrap_or(0.0);
            json!({
                "id": g.group_id,
                "name": "",
                "project": g.project_cwd,
                "members": g.members,
                "focus": g.focus_key.clone().unwrap_or_default(),
                "collapsed": g.collapsed,
                "pinned": g.pinned_at.is_some(),
                "pinned_at": g.pinned_at.unwrap_or(0.0),
                "updated_at": updated_at,
            })
        })
        .collect();
    json!({
        "revision": snap.revision,
        "groups": groups,
        "pinned_sessions": snap.pinned_sessions,
    })
}

pub fn handles_layout_method(method: &str) -> bool {
    matches!(
        method,
        "runtimes.list"
            | "custom_runtimes.list"
            | "custom_runtimes.set"
            | "custom_runtimes.remove"
            | "runtime.models"
            | "runs.list"
            | "projects.list"
            | "layout.watch"
            | "layout.unwatch"
            | "session.pin"
            | "layout.pin"
            | "layout.pinGroup"
            | "layout.collapse"
            | "layout.setGroup"
            | "layout.removeSession"
            | "layout.setFocus"
            | "layout.focus"
    )
}

pub fn handle_layout_rpc(
    req_id: Value,
    method: &str,
    params: &Value,
    ctx: Option<&RpcContext>,
) -> Value {
    match method {
        "runtimes.list" => {
            let runtimes = installed_launch_runtime_descriptors();
            let custom_runtimes =
                corral_core::custom_runtimes::load_effective_custom_runtimes(None, None, false)
                    .unwrap_or_default();
            ok_response(
                req_id,
                json!({
                    "runtimes": runtimes,
                    "custom_runtimes": custom_runtimes,
                }),
            )
        }
        "custom_runtimes.list" => {
            let base_runtimes = installed_runtime_descriptors();
            let installed_map: HashMap<String, bool> = base_runtimes
                .iter()
                .map(|rt| (rt.id.clone(), rt.available))
                .collect();
            match corral_core::custom_runtimes::load_effective_custom_runtimes(
                None,
                Some(&installed_map),
                true,
            ) {
                Ok(custom_runtimes) => ok_response(
                    req_id,
                    json!({
                        "custom_runtimes": custom_runtimes,
                        "base_runtimes": base_runtimes,
                    }),
                ),
                Err(e) => err_response(req_id, "internal_error", &e.to_string()),
            }
        }
        "custom_runtimes.set" => {
            let id = params
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let base_runtime = params
                .get("base_runtime")
                .or_else(|| params.get("base"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let model = params
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string);
            let effort = params
                .get("effort")
                .and_then(Value::as_str)
                .map(str::to_string);
            let extra_args = params
                .get("extra_args")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let enabled = params
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let item = corral_core::custom_runtimes::CustomRuntime {
                id,
                name,
                base_runtime,
                model,
                effort,
                extra_args,
                enabled,
            };
            match corral_core::custom_runtimes::upsert_custom_runtime(None, item, true) {
                Ok(saved) => {
                    let custom_runtimes =
                        corral_core::custom_runtimes::load_effective_custom_runtimes(
                            None, None, true,
                        )
                        .unwrap_or_default();
                    ok_response(
                        req_id,
                        json!({
                            "custom_runtime": saved,
                            "custom_runtimes": custom_runtimes,
                        }),
                    )
                }
                Err(e) => err_response(req_id, "usage_error", &e.to_string()),
            }
        }
        "custom_runtimes.remove" => {
            let Some(id) = params
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: id");
            };
            match corral_core::custom_runtimes::remove_custom_runtime(None, id) {
                Ok(removed) => {
                    let custom_runtimes =
                        corral_core::custom_runtimes::load_effective_custom_runtimes(
                            None, None, true,
                        )
                        .unwrap_or_default();
                    ok_response(
                        req_id,
                        json!({
                            "id": id,
                            "removed": removed,
                            "custom_runtimes": custom_runtimes,
                        }),
                    )
                }
                Err(e) => err_response(req_id, "usage_error", &e.to_string()),
            }
        }
        "runtime.models" => {
            let Some(rt_raw) = params
                .get("runtime")
                .or_else(|| params.get("base_runtime"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return err_response(req_id, "usage_error", "missing required param: runtime");
            };
            let Some(canonical) = corral_core::direct_launch::canonical_direct_runtime(rt_raw)
            else {
                return err_response(
                    req_id,
                    "usage_error",
                    &format!("unsupported runtime: {rt_raw}"),
                );
            };
            let allow_blocking = params
                .get("refresh")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let data = corral_core::model_switch::discover_runtime_models(
                canonical,
                None,
                None,
                allow_blocking,
            );
            ok_response(req_id, data)
        }
        "runs.list" => {
            let runs = corral_core::control::load_active_runs();
            let items: Vec<_> = runs.into_values().collect();
            ok_response(req_id, json!({ "runs": items }))
        }
        "projects.list" => {
            let installed = detect_installed_runtimes();
            let snap = load_cached_or_fresh_snapshot(200);
            let mut by_cwd: BTreeMap<String, (usize, f64)> = BTreeMap::new();
            for s in snap
                .sessions
                .values()
                .flatten()
                .filter(|s| installed.get(&s.source) == Some(&true))
            {
                let cwd = s.cwd.trim();
                if cwd.is_empty() {
                    continue;
                }
                let entry = by_cwd.entry(cwd.to_string()).or_insert((0, 0.0));
                entry.0 += 1;
                if s.effective_mtime() > entry.1 {
                    entry.1 = s.effective_mtime();
                }
            }
            let mut projects: Vec<Value> = by_cwd
                .into_iter()
                .map(|(cwd, (count, mtime))| {
                    let label = project_label_for_cwd(&cwd);
                    json!({
                        "cwd": cwd,
                        "path": cwd,
                        "label": label,
                        "name": label,
                        "count": count,
                        "mtime": mtime,
                    })
                })
                .collect();
            if projects.is_empty() {
                let state = crate::config::load_state_from(&crate::config::remote_dir());
                let fallbacks: Vec<String> = if !state.cwd_whitelist.is_empty() {
                    state.cwd_whitelist
                } else {
                    vec![corral_core::paths::home_dir().display().to_string()]
                };
                for cwd in fallbacks {
                    let label = project_label_for_cwd(&cwd);
                    projects.push(json!({
                        "cwd": cwd,
                        "path": cwd,
                        "label": label,
                        "name": label,
                        "count": 0,
                        "mtime": 0.0,
                    }));
                }
            }
            projects.sort_by(|a, b| {
                b["mtime"]
                    .as_f64()
                    .unwrap_or(0.0)
                    .total_cmp(&a["mtime"].as_f64().unwrap_or(0.0))
            });
            ok_response(req_id, json!({ "projects": projects }))
        }
        "layout.unwatch" => {
            if let Some(c) = ctx {
                c.hub.unwatch_layout(&c.channel_id);
            }
            ok_response(req_id, json!({ "ok": true }))
        }
        "layout.watch" => {
            let snap = corral_core::layout::LayoutStore::default_store().read_snapshot();
            let payload = layout_wire_payload(&snap);
            if let Some(c) = ctx {
                c.hub.watch_layout(&c.channel_id, snap.revision);
            }
            ok_response(req_id, payload)
        }
        "session.pin" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            match corral_core::layout::LayoutStore::default_store().toggle_pin_session(key) {
                Ok(snap) => {
                    if let Some(c) = ctx {
                        c.hub
                            .broadcast_layout(snap.revision, layout_wire_payload(&snap));
                    }
                    ok_response(
                        req_id,
                        json!({ "pinned": snap.pinned_sessions.contains_key(key) }),
                    )
                }
                Err(e) => err_response(req_id, "unavailable", &e.to_string()),
            }
        }
        "layout.pin" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            match corral_core::layout::LayoutStore::default_store().toggle_pin_session(key) {
                Ok(snap) => {
                    let payload = layout_wire_payload(&snap);
                    if let Some(c) = ctx {
                        c.hub.broadcast_layout(snap.revision, payload.clone());
                    }
                    ok_response(req_id, payload)
                }
                Err(e) => err_response(req_id, "unavailable", &e.to_string()),
            }
        }
        "layout.pinGroup" => {
            let Some(gid) = params.get("group_id").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: group_id");
            };
            match corral_core::layout::LayoutStore::default_store().toggle_pin_group(gid) {
                Ok(snap) => {
                    let payload = layout_wire_payload(&snap);
                    if let Some(c) = ctx {
                        c.hub.broadcast_layout(snap.revision, payload.clone());
                    }
                    ok_response(req_id, payload)
                }
                Err(e) => err_response(req_id, "unavailable", &e.to_string()),
            }
        }
        "layout.collapse" => {
            let Some(gid) = params.get("group_id").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: group_id");
            };
            let collapsed = params
                .get("collapsed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match corral_core::layout::LayoutStore::default_store()
                .set_group_collapsed(gid, collapsed)
            {
                Ok(snap) => {
                    let payload = layout_wire_payload(&snap);
                    if let Some(c) = ctx {
                        c.hub.broadcast_layout(snap.revision, payload.clone());
                    }
                    ok_response(req_id, payload)
                }
                Err(e) => err_response(req_id, "unavailable", &e.to_string()),
            }
        }
        "layout.setGroup" => {
            let project = params.get("project").and_then(Value::as_str).unwrap_or("");
            let raw_focus = params.get("focus").and_then(Value::as_str);
            let raw_keys: Vec<String> = params
                .get("keys")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            // Canonicalize any provisional keys that already resolved on the host so split groups
            // never store stale provisional identities once the canonical session exists.
            let aliases =
                corral_core::scanner::resolve_hosted_aliases(&load_cached_or_fresh_snapshot(200));
            let mut keys: Vec<String> = Vec::with_capacity(raw_keys.len());
            for k in raw_keys {
                let resolved = aliases.get(&k).cloned().unwrap_or(k);
                if !keys.contains(&resolved) {
                    keys.push(resolved);
                }
            }
            let focus_owned =
                raw_focus.map(|f| aliases.get(f).cloned().unwrap_or_else(|| f.to_string()));
            match corral_core::layout::LayoutStore::default_store().set_split_group(
                project,
                &keys,
                focus_owned.as_deref(),
            ) {
                Ok(snap) => {
                    let payload = layout_wire_payload(&snap);
                    if let Some(c) = ctx {
                        c.hub.broadcast_layout(snap.revision, payload.clone());
                    }
                    ok_response(req_id, payload)
                }
                Err(e) => err_response(req_id, "unavailable", &e.to_string()),
            }
        }
        "layout.removeSession" => {
            let Some(key) = params.get("key").and_then(Value::as_str) else {
                return err_response(req_id, "usage_error", "missing required param: key");
            };
            match corral_core::layout::LayoutStore::default_store().remove_session(key) {
                Ok(snap) => {
                    let payload = layout_wire_payload(&snap);
                    if let Some(c) = ctx {
                        c.hub.broadcast_layout(snap.revision, payload.clone());
                    }
                    ok_response(req_id, payload)
                }
                Err(e) => err_response(req_id, "unavailable", &e.to_string()),
            }
        }
        "layout.setFocus" | "layout.focus" => {
            let store = corral_core::layout::LayoutStore::default_store();
            let focus_key = params
                .get("key")
                .or_else(|| params.get("focus"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let group_id = params
                .get("group_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut snap = store.read_snapshot();
            if let Some(fk) = focus_key {
                if let Some(grp) = snap.groups.iter().find(|g| {
                    group_id.is_some_and(|gid| g.group_id == gid)
                        || g.members.iter().any(|m| m == fk)
                }) {
                    if let Ok(updated) =
                        store.set_split_group(&grp.project_cwd, &grp.members, Some(fk))
                    {
                        snap = updated;
                    }
                }
            }
            let payload = layout_wire_payload(&snap);
            if let Some(c) = ctx {
                c.hub.broadcast_layout(snap.revision, payload.clone());
            }
            ok_response(req_id, payload)
        }
        other => err_response(req_id, "not_found", &format!("unknown method: {other}")),
    }
}

#[cfg(test)]
mod custom_runtime_rpc_tests {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    struct ScopedXdgConfig {
        prev: Option<std::ffi::OsString>,
        dir: std::path::PathBuf,
    }

    impl ScopedXdgConfig {
        fn new(label: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "corral-rpc-custom-rt-{label}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let prev = std::env::var_os("XDG_CONFIG_HOME");
            std::env::set_var("XDG_CONFIG_HOME", &dir);
            Self { prev, dir }
        }
    }

    impl Drop for ScopedXdgConfig {
        fn drop(&mut self) {
            match self.prev.take() {
                Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn custom_runtimes_crud_and_runtimes_list_and_readonly_gate() {
        let _guard = ENV_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _xdg = ScopedXdgConfig::new("crud");

        // Write via custom_runtimes.set
        let set_resp = handle_layout_rpc(
            json!(1),
            "custom_runtimes.set",
            &json!({
                "id": "ds",
                "name": "DeepSeek Flash",
                "base_runtime": "pi",
                "model": "subswap-opencode-go/deepseek-v4.1-flash",
                "effort": "max",
                "extra_args": ["--no-skills"],
                "enabled": true
            }),
            None,
        );
        assert_eq!(set_resp["ok"], true, "{set_resp}");
        assert_eq!(set_resp["d"]["custom_runtime"]["id"], "ds");

        // List via custom_runtimes.list
        let list_resp = handle_layout_rpc(json!(2), "custom_runtimes.list", &json!({}), None);
        assert_eq!(list_resp["ok"], true);
        let items = list_resp["d"]["custom_runtimes"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["id"], "ds");
        assert_eq!(items[0]["model"], "subswap-opencode-go/deepseek-v4.1-flash");

        // Check runtimes.list includes custom_runtimes array (and launch descriptor if pi installed)
        let rt_list = handle_layout_rpc(json!(3), "runtimes.list", &json!({}), None);
        assert_eq!(rt_list["ok"], true);
        assert!(rt_list["d"]["custom_runtimes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["id"] == "ds"));

        // Readonly gate allows list/models and blocks set/remove
        assert!(crate::rpc::is_readonly_rpc_method("custom_runtimes.list"));
        assert!(crate::rpc::is_readonly_rpc_method("runtime.models"));
        assert!(!crate::rpc::is_readonly_rpc_method("custom_runtimes.set"));
        assert!(!crate::rpc::is_readonly_rpc_method(
            "custom_runtimes.remove"
        ));

        // Remove via custom_runtimes.remove
        let rm_resp = handle_layout_rpc(
            json!(4),
            "custom_runtimes.remove",
            &json!({ "id": "ds" }),
            None,
        );
        assert_eq!(rm_resp["ok"], true);
        assert_eq!(rm_resp["d"]["removed"], true);
        assert!(rm_resp["d"]["custom_runtimes"]
            .as_array()
            .unwrap()
            .is_empty());
    }
}
