//! Layout, projects, runtimes, and active runs RPC handlers.

use std::collections::{BTreeMap, HashMap};

use serde_json::{json, Value};

use crate::protocol::{err_response, ok_response};
use crate::rpc::{load_cached_or_fresh_snapshot, project_label_for_cwd};
use crate::worker::RpcContext;
use corral_core::control::{detect_installed_runtimes, installed_runtime_descriptors};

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
            let runtimes = installed_runtime_descriptors();
            ok_response(req_id, json!({ "runtimes": runtimes }))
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
