//! Remote RPC endpoints for Coco's daemon-owned personal memory (`coco.memory.*`).

use corral_core::coco_memory::{CocoMemoryStore, MemoryKind, MemoryListFilter, MemoryUpsert};
use serde_json::{json, Value};

use crate::protocol::{err_response, ok_response};
use crate::worker::RpcContext;

pub fn handles_coco_memory_method(method: &str) -> bool {
    matches!(
        method,
        "coco.memory.list"
            | "coco.memory.search"
            | "coco.memory.upsert"
            | "coco.memory.delete"
            | "coco.memory.audit"
    )
}

pub fn handle_coco_memory_rpc(
    req_id: Value,
    method: &str,
    params: &Value,
    ctx: Option<&RpcContext>,
) -> Value {
    if !corral_core::coco_frontoffice::coco_enabled() {
        return err_response(req_id, "feature_disabled", "Coco is disabled in Settings.");
    }
    match method {
        "coco.memory.list" => {
            let kind = match params
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => match MemoryKind::parse(raw) {
                    Ok(k) => Some(k),
                    Err(e) => return err_response(req_id, "usage_error", &e.to_string()),
                },
                None => None,
            };
            let pinned_only = params
                .get("pinned_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let include_deleted = params
                .get("include_deleted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 500));

            let store = match CocoMemoryStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            match store.list(&MemoryListFilter {
                kind,
                pinned_only,
                include_deleted,
                include_expired: false,
                limit,
            }) {
                Ok(memories) => ok_response(
                    req_id,
                    json!({
                        "count": memories.len(),
                        "memories": memories,
                    }),
                ),
                Err(e) => err_response(req_id, "internal_error", &e.to_string()),
            }
        }
        "coco.memory.search" => {
            let query = params
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let kind = match params
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => match MemoryKind::parse(raw) {
                    Ok(k) => Some(k),
                    Err(e) => return err_response(req_id, "usage_error", &e.to_string()),
                },
                None => None,
            };
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 100))
                .unwrap_or(20);

            let store = match CocoMemoryStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            match store.search(query, kind, limit) {
                Ok(memories) => ok_response(
                    req_id,
                    json!({
                        "query": query,
                        "count": memories.len(),
                        "memories": memories,
                    }),
                ),
                Err(e) => err_response(req_id, "internal_error", &e.to_string()),
            }
        }
        "coco.memory.upsert" => {
            let content = params
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if content.is_empty() {
                return err_response(req_id, "usage_error", "missing required param: content");
            }
            let id = params
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let kind = match params
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => match MemoryKind::parse(raw) {
                    Ok(k) => k,
                    Err(e) => return err_response(req_id, "usage_error", &e.to_string()),
                },
                None => MemoryKind::Fact,
            };
            let pinned = params.get("pinned").and_then(Value::as_bool);
            let expires_at = params.get("expires_at").and_then(Value::as_i64);
            let expected_revision = params.get("expected_revision").and_then(Value::as_i64);
            let tags: Vec<String> = params
                .get("tags")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let actor = rpc_actor(ctx);

            let mut store = match CocoMemoryStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            match store.upsert(MemoryUpsert {
                id,
                kind,
                pinned,
                content,
                tags,
                source: "user".to_string(),
                actor,
                expires_at,
                expected_revision,
            }) {
                Ok(memory) => ok_response(req_id, json!({ "memory": memory })),
                Err(e) => err_response(req_id, "usage_error", &e.to_string()),
            }
        }
        "coco.memory.delete" => {
            let id = params
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if id.is_empty() {
                return err_response(req_id, "usage_error", "missing required param: id");
            }
            let actor = rpc_actor(ctx);
            let mut store = match CocoMemoryStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            match store.delete(id, &actor) {
                Ok(deleted) => ok_response(req_id, json!({ "id": id, "deleted": deleted })),
                Err(e) => err_response(req_id, "usage_error", &e.to_string()),
            }
        }
        "coco.memory.audit" => {
            let id = params
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 200))
                .unwrap_or(50);
            let store = match CocoMemoryStore::open_default() {
                Ok(s) => s,
                Err(e) => return err_response(req_id, "internal_error", &e.to_string()),
            };
            match store.audit_log(id, limit) {
                Ok(entries) => ok_response(
                    req_id,
                    json!({
                        "count": entries.len(),
                        "entries": entries,
                    }),
                ),
                Err(e) => err_response(req_id, "internal_error", &e.to_string()),
            }
        }
        _ => err_response(req_id, "not_found", &format!("unknown method: {method}")),
    }
}

fn rpc_actor(ctx: Option<&RpcContext>) -> String {
    ctx.map(|c| {
        if let Some(pk) = c.device_pubkey {
            let mut hex = String::with_capacity(12);
            for b in &pk[..6] {
                hex.push_str(&format!("{b:02x}"));
            }
            format!("rpc:{hex}")
        } else {
            let mut hex = String::with_capacity(12);
            for b in &c.channel_id[..6] {
                hex.push_str(&format!("{b:02x}"));
            }
            format!("rpc-ch:{hex}")
        }
    })
    .unwrap_or_else(|| "rpc-client".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RestoreCocoEnv(Option<std::ffi::OsString>);

    impl Drop for RestoreCocoEnv {
        fn drop(&mut self) {
            match self.0.take() {
                Some(v) => std::env::set_var("CORRAL_COCO_ENABLED", v),
                None => std::env::remove_var("CORRAL_COCO_ENABLED"),
            }
        }
    }

    #[test]
    fn disabled_coco_gates_memory_list() {
        let _lock = crate::rpc::coco_timeline::COCO_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _guard = RestoreCocoEnv(std::env::var_os("CORRAL_COCO_ENABLED"));
        std::env::set_var("CORRAL_COCO_ENABLED", "0");

        let resp = handle_coco_memory_rpc(json!(1), "coco.memory.list", &json!({}), None);
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["e"]["code"], "feature_disabled");
    }
}
