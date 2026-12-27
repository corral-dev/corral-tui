//! Plugin lifecycle RPCs (`plugin.*`) and dynamic stdio RPC forwarding for enabled
//! plugin namespaces (`smartlist.*`, `quotas.*`, etc.).

use std::sync::{Arc, OnceLock, RwLock};

type QuotasSnapshotObserver = Arc<dyn Fn(&Value) + Send + Sync>;
static QUOTAS_OBSERVER: OnceLock<RwLock<Option<QuotasSnapshotObserver>>> = OnceLock::new();

pub fn set_quotas_snapshot_observer(observer: QuotasSnapshotObserver) {
    let lock = QUOTAS_OBSERVER.get_or_init(|| RwLock::new(None));
    if let Ok(mut guard) = lock.write() {
        *guard = Some(observer);
    }
}

fn notify_quotas_observer(payload: &Value) {
    if let Some(lock) = QUOTAS_OBSERVER.get() {
        if let Ok(guard) = lock.read() {
            if let Some(ref obs) = *guard {
                obs(payload);
            }
        }
    }
}

use std::collections::HashSet;
use std::path::Path;

use corral_core::paths::plugins_dir;
use corral_core::plugins::{
    bundle_fingerprint_of, bundled_official_plugin_info, doctor_plugins_in, format_doctor_issue,
    install_plugin_spec, load_plugin_index_from, rebuild_plugin_index_in, remove_plugin_in,
    repair_plugins_in, set_plugin_enabled_in, upgrade_plugin_in, PluginDoctorEntry,
};
use serde_json::{json, Value};

use crate::plugin_rpc::{
    global_plugin_rpc_manager, plugin_watch_channel_for_method, DEFAULT_CALL_TIMEOUT,
};
use crate::protocol::{err_response, ok_response};
use crate::rpc::now_unix_f64;
use crate::worker::RpcContext;

struct OfficialCatalogSpec {
    name: &'static str,
    latest_version: &'static str,
    description: &'static str,
    commands: &'static [&'static str],
}

const OFFICIAL_CATALOG: &[OfficialCatalogSpec] = &[
    OfficialCatalogSpec {
        name: "smartlist",
        latest_version: "0.2.0",
        description: "LLM-powered active work-domain grouping and recent smart session list.",
        commands: &["smartlist", "sl"],
    },
    OfficialCatalogSpec {
        name: "subswap",
        latest_version: "0.1.1",
        description: "Read-only Subswap quota monitoring for Mac, iPhone, and CLI.",
        commands: &["quotas"],
    },
    OfficialCatalogSpec {
        name: "a2a",
        latest_version: "0.1.0",
        description: "Peer session messaging and multi-agent A2A guardrails.",
        commands: &["peers", "send", "a2a"],
    },
    OfficialCatalogSpec {
        name: "planner",
        latest_version: "0.1.0",
        description: "Upfront DAG task planning, ATDD/E2E verification, and context-isolated long-running agent execution.",
        commands: &["planner"],
    },
];

const RESERVED_PATH_COMMANDS: &[&str] = &["tcc", "remote", "daemon", "worker", "gateway"];

fn discover_path_plugins() -> Vec<Value> {
    let Some(path_var) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for dir in std::env::split_paths(&path_var) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let Some(name) = fname.to_str() else {
                continue;
            };
            let Some(cmd) = name.strip_prefix("corral-") else {
                continue;
            };
            if cmd.is_empty()
                || RESERVED_PATH_COMMANDS.contains(&cmd)
                || !cmd
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                continue;
            }
            if !seen.insert(cmd.to_string()) {
                continue;
            }
            let p = entry.path();
            if p.is_file() {
                out.push(json!({
                    "command": cmd,
                    "entrypoint": p.to_string_lossy(),
                }));
            }
        }
    }
    out
}

fn doctor_issue_summary(doc: &PluginDoctorEntry) -> Option<String> {
    if doc.ok {
        return None;
    }
    let mut parts = Vec::new();
    if !doc.entrypoint_exists {
        parts.push(format!("entrypoint missing ({})", doc.entrypoint));
    } else if !doc.entrypoint_executable {
        parts.push("entrypoint is not executable".to_string());
    }
    if !doc.missing_dependencies.is_empty() {
        parts.push(format!(
            "missing dependencies: {}",
            doc.missing_dependencies.join(", ")
        ));
    }
    Some(parts.join("; "))
}

/// Builds a `HostPluginsSnapshot` payload compatible with Apple `PluginModels.swift`.
pub fn build_plugins_snapshot() -> Value {
    let root = plugins_dir();
    let idx = load_plugin_index_from(&root);
    let docs = doctor_plugins_in(&root);
    let doc_map: std::collections::HashMap<String, PluginDoctorEntry> =
        docs.into_iter().map(|d| (d.name.clone(), d)).collect();

    let mut healthy = true;
    let mut plugins = Vec::new();
    for (name, entry) in &idx.plugins {
        let doc = doc_map.get(name);
        let is_ok = doc.map(|d| d.ok).unwrap_or(true);
        if entry.enabled && !is_ok {
            healthy = false;
        }
        let issue = doc.and_then(doctor_issue_summary);
        let status = if is_ok { "ready" } else { "unhealthy" };
        let update_available =
            bundled_official_plugin_info(name).and_then(|(_src, manifest, fp)| {
                let fp_differs = bundle_fingerprint_of(entry) != Some(fp.as_str());
                let ver_differs = !manifest.version.is_empty() && manifest.version != entry.version;
                if fp_differs || ver_differs {
                    Some(Value::String(if manifest.version.is_empty() {
                        entry.version.clone()
                    } else {
                        manifest.version
                    }))
                } else {
                    None
                }
            });
        plugins.push(json!({
            "name": name,
            "version": entry.version,
            "description": entry.description,
            "enabled": entry.enabled,
            "commands": entry.commands,
            "runtime": if entry.runtime.is_empty() { "executable" } else { &entry.runtime },
            "status": status,
            "issue": issue,
            "update_available": update_available,
            "remote_namespaces": entry.remote_namespaces,
            "skills": [],
            "operation": Value::Null,
        }));
    }

    let catalog: Vec<Value> = OFFICIAL_CATALOG
        .iter()
        .map(|spec| {
            let latest_version = bundled_official_plugin_info(spec.name)
                .map(|(_src, manifest, _fp)| manifest.version)
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| spec.latest_version.to_string());
            json!({
                "name": spec.name,
                "latest_version": latest_version,
                "description": spec.description,
                "installed": idx.plugins.contains_key(spec.name),
                "commands": spec.commands,
            })
        })
        .collect();

    let version = if idx.generated_at.is_empty() {
        format!("{:.2}", now_unix_f64())
    } else {
        idx.generated_at
    };

    json!({
        "version": version,
        "healthy": healthy,
        "skill_sync_backend": Value::Null,
        "plugins": plugins,
        "catalog": catalog,
        "path_plugins": discover_path_plugins(),
    })
}

fn broadcast_plugin_state_change(ctx: Option<&RpcContext>) {
    if let Some(c) = ctx {
        c.hub.broadcast_plugins_snapshot(build_plugins_snapshot());
        c.hub
            .broadcast_capabilities_changed(global_plugin_rpc_manager().capabilities_plugins());
    }
}

pub fn handle_plugin_management_rpc(
    req_id: Value,
    method: &str,
    params: &Value,
    ctx: Option<&RpcContext>,
) -> Option<Value> {
    let readonly = ctx.is_some_and(|c| c.readonly);
    match method {
        "plugin.list" => Some(ok_response(req_id, build_plugins_snapshot())),
        "plugin.watch" => {
            if let Some(c) = ctx {
                c.hub.watch_plugins(&c.channel_id);
            }
            Some(ok_response(req_id, build_plugins_snapshot()))
        }
        "plugin.unwatch" => {
            if let Some(c) = ctx {
                c.hub.unwatch_plugins(&c.channel_id);
            }
            Some(ok_response(req_id, json!({ "ok": true })))
        }
        "plugin.set_enabled" => {
            if readonly {
                return Some(err_response(
                    req_id,
                    "forbidden",
                    "read-only pairing cannot modify plugin state",
                ));
            }
            let Some(name) = params.get("name").and_then(Value::as_str).map(str::trim) else {
                return Some(err_response(
                    req_id,
                    "usage_error",
                    "missing required param: name",
                ));
            };
            let Some(enabled) = params.get("enabled").and_then(Value::as_bool) else {
                return Some(err_response(
                    req_id,
                    "usage_error",
                    "missing required param: enabled",
                ));
            };
            let root = plugins_dir();
            match set_plugin_enabled_in(&root, name, enabled) {
                Ok(entry) => {
                    if !enabled {
                        global_plugin_rpc_manager().stop_plugin(name);
                    }
                    let caps = global_plugin_rpc_manager().capabilities_plugins();
                    broadcast_plugin_state_change(ctx);
                    Some(ok_response(
                        req_id,
                        json!({
                            "plugin": {
                                "name": name,
                                "version": entry.version,
                                "description": entry.description,
                                "enabled": entry.enabled,
                                "commands": entry.commands,
                                "runtime": entry.runtime,
                                "remote_namespaces": entry.remote_namespaces,
                            },
                            "capabilities_plugins": caps,
                            "snapshot": build_plugins_snapshot(),
                        }),
                    ))
                }
                Err(e) => {
                    let msg = e.to_string();
                    let code = if msg.contains("not found") {
                        "not_found"
                    } else {
                        "internal_error"
                    };
                    Some(err_response(req_id, code, &msg))
                }
            }
        }
        "plugin.install" => {
            if readonly {
                return Some(err_response(
                    req_id,
                    "forbidden",
                    "read-only pairing cannot install plugins",
                ));
            }
            let Some(spec) = params
                .get("spec")
                .or_else(|| params.get("path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Some(err_response(
                    req_id,
                    "usage_error",
                    "missing required param: spec",
                ));
            };
            let name_override = params.get("name").and_then(Value::as_str);
            let root = plugins_dir();
            match install_plugin_spec(spec, &root, name_override) {
                Ok((name, entry)) => {
                    if !entry.external_dependencies.is_empty() {
                        corral_core::plugins::spawn_enabled_plugin_dependency_recovery();
                    }
                    let op_id = format!("install-{name}-{}", now_unix_f64() as u64);
                    broadcast_plugin_state_change(ctx);
                    Some(ok_response(
                        req_id,
                        json!({
                            "op_id": op_id,
                            "name": name,
                            "state": "ready",
                            "capabilities_plugins": global_plugin_rpc_manager().capabilities_plugins(),
                        }),
                    ))
                }
                Err(e) => Some(err_response(req_id, "usage_error", &e.to_string())),
            }
        }
        "plugin.upgrade" => {
            if readonly {
                return Some(err_response(
                    req_id,
                    "forbidden",
                    "read-only pairing cannot upgrade plugins",
                ));
            }
            let target = params
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let root = plugins_dir();
            if let Some(name) = target {
                global_plugin_rpc_manager().stop_plugin(name);
                if let Err(e) = upgrade_plugin_in(&root, name) {
                    let msg = e.to_string();
                    let code = if msg.contains("not installed") {
                        "not_found"
                    } else {
                        "unavailable"
                    };
                    return Some(err_response(req_id, code, &msg));
                }
            } else {
                global_plugin_rpc_manager().stop_all();
                let idx = load_plugin_index_from(&root);
                for name in idx.plugins.keys() {
                    let _ = upgrade_plugin_in(&root, name);
                }
            }
            match rebuild_plugin_index_in(&root) {
                Ok(_) => {
                    let op_id = format!(
                        "upgrade-{}-{}",
                        target.unwrap_or("all"),
                        now_unix_f64() as u64
                    );
                    broadcast_plugin_state_change(ctx);
                    let names_to_rewatch: Vec<String> = if let Some(name) = target {
                        vec![name.to_string()]
                    } else {
                        load_plugin_index_from(&root)
                            .plugins
                            .keys()
                            .cloned()
                            .collect()
                    };
                    let _ = std::thread::Builder::new()
                        .name("corral-plugin-upgrade-rewatch".into())
                        .spawn(move || {
                            let mgr = global_plugin_rpc_manager();
                            for name in names_to_rewatch {
                                mgr.rewatch_if_subscribed(&name);
                            }
                        });
                    Some(ok_response(
                        req_id,
                        json!({
                            "op_id": op_id,
                            "name": target,
                            "state": "ready",
                        }),
                    ))
                }
                Err(e) => Some(err_response(req_id, "internal_error", &e.to_string())),
            }
        }
        "plugin.remove" => {
            if readonly {
                return Some(err_response(
                    req_id,
                    "forbidden",
                    "read-only pairing cannot remove plugins",
                ));
            }
            let Some(name) = params.get("name").and_then(Value::as_str).map(str::trim) else {
                return Some(err_response(
                    req_id,
                    "usage_error",
                    "missing required param: name",
                ));
            };
            let purge_state = params
                .get("purge_state")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            global_plugin_rpc_manager().stop_plugin(name);
            let root = plugins_dir();
            match remove_plugin_in(&root, name) {
                Ok(true) => {
                    if purge_state && !name.contains('/') && !name.contains("..") {
                        let st = corral_core::paths::config_dir().join(name);
                        let _ = std::fs::remove_dir_all(st);
                    }
                    let caps = global_plugin_rpc_manager().capabilities_plugins();
                    broadcast_plugin_state_change(ctx);
                    Some(ok_response(
                        req_id,
                        json!({
                            "removed": name,
                            "capabilities_plugins": caps,
                            "snapshot": build_plugins_snapshot(),
                        }),
                    ))
                }
                Ok(false) => Some(err_response(
                    req_id,
                    "not_found",
                    &format!("plugin not found: {name}"),
                )),
                Err(e) => Some(err_response(req_id, "usage_error", &e.to_string())),
            }
        }
        "plugin.doctor" => {
            let fix = params.get("fix").and_then(Value::as_bool).unwrap_or(false);
            if fix && readonly {
                return Some(err_response(
                    req_id,
                    "forbidden",
                    "read-only pairing cannot run plugin.doctor with fix=true",
                ));
            }
            let root = plugins_dir();
            let (checks, repaired, issues) = if fix {
                let res = repair_plugins_in(&root);
                broadcast_plugin_state_change(ctx);
                res
            } else {
                let checks = doctor_plugins_in(&root);
                let issues = checks
                    .iter()
                    .filter(|c| c.enabled && !c.ok)
                    .filter_map(|c| format_doctor_issue(c).map(|msg| format!("{}: {msg}", c.name)))
                    .collect();
                (checks, Vec::new(), issues)
            };
            let healthy = checks.iter().all(|c| !c.enabled || c.ok);
            Some(ok_response(
                req_id,
                json!({
                    "healthy": healthy,
                    "checks": checks,
                    "repaired": repaired,
                    "issues": issues,
                }),
            ))
        }
        _ => None,
    }
}

/// Forwards dynamic plugin namespace RPCs (`smartlist.*`, `quotas.*`, etc.)
/// through `PluginRpcManager`, falling back gracefully when a known plugin is not enabled.
pub fn handle_plugin_namespace_rpc(
    req_id: Value,
    method: &str,
    params: &Value,
    ctx: Option<&RpcContext>,
) -> Option<Value> {
    let mgr = global_plugin_rpc_manager();
    let readonly = ctx.is_some_and(|c| c.readonly);

    if mgr.handles(method) {
        if let (Some(c), Some(ch)) = (ctx, plugin_watch_channel_for_method(method, params)) {
            if method.ends_with(".watch") || method.ends_with(".subscribe") {
                c.hub.watch_plugin_channel(&c.channel_id, ch);
            } else if method.ends_with(".unwatch") || method.ends_with(".unsubscribe") {
                c.hub.unwatch_plugin_channel(&c.channel_id, &ch);
                // Only forward unwatch to the plugin process when the last subscriber
                // across ALL attached hubs (LAN + Relay) leaves.
                if c.hub.has_plugin_channel_subscribers(&ch)
                    || mgr.has_any_plugin_channel_subscribers(&ch)
                {
                    return Some(ok_response(req_id, json!({ "ok": true })));
                }
            }
        }
        let is_sync_smartlist_refresh = method == "smartlist.refresh"
            && params.get("async").and_then(Value::as_bool) != Some(true)
            && params.get("wait").and_then(Value::as_bool) != Some(false);
        let timeout = if is_sync_smartlist_refresh {
            std::time::Duration::from_secs(180)
        } else {
            DEFAULT_CALL_TIMEOUT
        };
        return Some(match mgr.call(method, params.clone(), readonly, timeout) {
            Ok(data) => ok_response(req_id, data),
            Err(e) => err_response(req_id, e.code, &e.message),
        });
    }

    // CLI-mode `subswap` plugin (declares `remote_namespaces: ["quotas."]` without `rpc_args`)
    if matches!(method, "quotas.snapshot" | "quotas.watch") {
        if method == "quotas.watch" {
            if let Some(c) = ctx {
                c.hub.watch_plugin_channel(&c.channel_id, "quotas");
            }
        }
        let refresh = params.get("refresh").and_then(Value::as_bool) == Some(true);
        let payload = fetch_quotas_snapshot(refresh);
        if let Some(c) = ctx {
            if refresh && payload.get("available").and_then(Value::as_bool) == Some(true) {
                c.hub.record_and_broadcast_quotas(payload.clone());
            } else if method == "quotas.watch" {
                c.hub.record_quotas_snapshot(&payload);
            }
        }
        return Some(ok_response(req_id, payload));
    }

    // Graceful degradation when optional plugins are not installed/enabled on this host
    match method {
        "quotas.unwatch" | "smartlist.unwatch" => {
            if let (Some(c), Some(ch)) = (ctx, plugin_watch_channel_for_method(method, params)) {
                c.hub.unwatch_plugin_channel(&c.channel_id, &ch);
            }
            Some(ok_response(req_id, json!({ "ok": true })))
        }
        m if m.starts_with("smartlist.") => Some(err_response(
            req_id,
            "unavailable",
            "smartlist plugin is not installed or enabled on this host",
        )),
        _ => None,
    }
}

/// Fetches a read-only quota snapshot from the installed `quotas.` plugin (e.g. `subswap`)
/// wrapped in the Apple `HostQuotaResponse` wire schema (`{ available, snapshot, fetched_at }`).
pub fn fetch_quotas_snapshot(refresh: bool) -> Value {
    let root = plugins_dir();
    let Some((_name, entry)) =
        corral_core::plugins::resolve_remote_namespace_plugin_in(&root, "quotas.snapshot")
    else {
        return json!({
            "available": false,
            "reason": "plugin_disabled",
            "error": "Subswap plugin is not installed or enabled on this host.",
            "fetched_at": now_unix_f64(),
        });
    };

    if entry.entrypoint.is_empty() || !Path::new(&entry.entrypoint).is_file() {
        return json!({
            "available": false,
            "reason": "plugin_disabled",
            "error": "Subswap plugin entrypoint is missing on this host.",
            "fetched_at": now_unix_f64(),
        });
    }

    let mut cmd = std::process::Command::new(&entry.entrypoint);
    cmd.arg("quotas").arg("--json");
    if refresh {
        cmd.arg("--refresh");
    }
    corral_core::shell_env::apply_to_command(&mut cmd);
    let dep_vars =
        corral_core::external_deps::dependency_env_vars(&entry.external_dependencies, refresh);
    let dep_unhealthy = dep_vars.iter().any(|(k, _)| k.ends_with("_ERROR"));
    if dep_unhealthy && !refresh {
        corral_core::plugins::spawn_enabled_plugin_dependency_recovery();
    }
    for (k, v) in dep_vars {
        cmd.env(k, v);
    }

    let out = match cmd.output() {
        Ok(out) => out,
        Err(err) => {
            return json!({
                "available": false,
                "reason": "error",
                "error": format!("Failed to invoke subswap plugin: {err}"),
                "fetched_at": now_unix_f64(),
            });
        }
    };

    let parsed: Value = match serde_json::from_slice(&out.stdout) {
        Ok(val) => val,
        Err(err) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let detail = if stderr.is_empty() {
                format!("Invalid JSON from subswap plugin: {err}")
            } else {
                stderr
            };
            return json!({
                "available": false,
                "reason": "error",
                "error": detail,
                "fetched_at": now_unix_f64(),
            });
        }
    };

    if parsed.get("ok").and_then(Value::as_bool) == Some(true) {
        let snapshot = parsed.get("data").cloned().unwrap_or_else(|| json!({}));
        let out_payload = json!({
            "available": true,
            "snapshot": snapshot,
            "fetched_at": now_unix_f64(),
        });
        notify_quotas_observer(&out_payload);
        return out_payload;
    }

    let reason = parsed
        .pointer("/error/code")
        .and_then(Value::as_str)
        .unwrap_or("error");
    let msg = parsed
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("Subswap quota snapshot unavailable.");
    json!({
        "available": false,
        "reason": reason,
        "error": msg,
        "fetched_at": now_unix_f64(),
    })
}
