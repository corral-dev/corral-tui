//! Persistent command idempotency receipts (`command.status` and
//! `session.new` `client_request_id`), matching legacy Python
//! `corral.remote.command_receipts` and Apple `HostModels.swift`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const RECEIPT_TTL_SECS: f64 = 24.0 * 3600.0;
const MAX_RECEIPTS: usize = 512;

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ReceiptRecord {
    command_id: String,
    method: String,
    key: String,
    status: String,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    result: Option<Value>,
    updated_at: f64,
}

#[derive(Clone, Debug)]
pub enum ReceiptBegin {
    New,
    Duplicate(Value),
    InFlight,
}

pub struct CommandReceipts {
    path: PathBuf,
    records: Mutex<BTreeMap<String, ReceiptRecord>>,
}

impl CommandReceipts {
    pub fn open(path: PathBuf) -> Self {
        let records = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<BTreeMap<String, ReceiptRecord>>(&s).ok())
            .unwrap_or_default();
        Self {
            path,
            records: Mutex::new(records),
        }
    }

    fn persist_locked(&self, map: &mut BTreeMap<String, ReceiptRecord>) {
        let cutoff = now_unix() - RECEIPT_TTL_SECS;
        map.retain(|_, rec| rec.updated_at >= cutoff);
        while map.len() > MAX_RECEIPTS {
            let oldest_key = map
                .iter()
                .min_by(|a, b| a.1.updated_at.total_cmp(&b.1.updated_at))
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest_key {
                map.remove(&k);
            } else {
                break;
            }
        }
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec(map) {
            let tmp = self.path.with_extension("json.tmp");
            if fs::write(&tmp, bytes).is_ok() {
                let _ = fs::rename(&tmp, &self.path);
            }
        }
    }

    pub fn begin(&self, command_id: &str, method: &str, key: &str) -> ReceiptBegin {
        let cid = command_id.trim();
        if cid.is_empty() {
            return ReceiptBegin::New;
        }
        let Ok(mut map) = self.records.lock() else {
            return ReceiptBegin::New;
        };
        if let Some(existing) = map.get(cid) {
            if existing.status == "dispatching" || existing.status == "in_flight" {
                return ReceiptBegin::InFlight;
            }
            if let Some(val) = &existing.result {
                return ReceiptBegin::Duplicate(val.clone());
            }
            return ReceiptBegin::Duplicate(json!({
                "ok": existing.status == "delivered",
                "command_id": cid,
                "status": existing.status,
                "detail": existing.detail,
            }));
        }
        map.insert(
            cid.to_string(),
            ReceiptRecord {
                command_id: cid.to_string(),
                method: method.to_string(),
                key: key.to_string(),
                status: "dispatching".to_string(),
                detail: None,
                result: None,
                updated_at: now_unix(),
            },
        );
        self.persist_locked(&mut map);
        ReceiptBegin::New
    }

    pub fn complete(&self, command_id: &str, result: &Value) {
        let cid = command_id.trim();
        if cid.is_empty() {
            return;
        }
        let Ok(mut map) = self.records.lock() else {
            return;
        };
        let status = result
            .get("status")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("delivered")
            .to_string();
        if let Some(rec) = map.get_mut(cid) {
            rec.status = status;
            rec.detail = None;
            rec.result = Some(result.clone());
            rec.updated_at = now_unix();
        } else {
            map.insert(
                cid.to_string(),
                ReceiptRecord {
                    command_id: cid.to_string(),
                    method: String::new(),
                    key: String::new(),
                    status,
                    detail: None,
                    result: Some(result.clone()),
                    updated_at: now_unix(),
                },
            );
        }
        self.persist_locked(&mut map);
    }

    pub fn fail(&self, command_id: &str, code: &str, msg: &str) {
        self.record_terminal_error(command_id, "rejected", code, msg);
    }

    pub fn mark_uncertain(&self, command_id: &str, code: &str, msg: &str) {
        self.record_terminal_error(command_id, "unknown", code, msg);
    }

    fn record_terminal_error(&self, command_id: &str, status: &str, code: &str, msg: &str) {
        let cid = command_id.trim();
        if cid.is_empty() {
            return;
        }
        let Ok(mut map) = self.records.lock() else {
            return;
        };
        let detail = if msg.is_empty() {
            code.to_string()
        } else {
            msg.to_string()
        };
        if let Some(rec) = map.get_mut(cid) {
            rec.status = status.to_string();
            rec.detail = Some(detail);
            rec.updated_at = now_unix();
        }
        self.persist_locked(&mut map);
    }

    pub fn status(&self, command_id: &str) -> Value {
        let cid = command_id.trim();
        let Ok(map) = self.records.lock() else {
            return json!({ "command_id": cid, "status": "unseen" });
        };
        if let Some(rec) = map.get(cid) {
            let mut out = json!({
                "command_id": rec.command_id,
                "status": rec.status,
            });
            if let Some(detail) = &rec.detail {
                out["detail"] = json!(detail);
            }
            if let Some(res) = &rec.result {
                out["result"] = res.clone();
            }
            out
        } else {
            json!({
                "command_id": cid,
                "status": "unseen",
            })
        }
    }
}

pub fn default_receipts_path() -> PathBuf {
    corral_core::paths::config_state_dir().join("command-receipts.json")
}

pub fn global_receipts() -> &'static CommandReceipts {
    static STORE: OnceLock<CommandReceipts> = OnceLock::new();
    STORE.get_or_init(|| CommandReceipts::open(default_receipts_path()))
}

pub fn open_receipts_in(dir: &Path) -> CommandReceipts {
    CommandReceipts::open(dir.join("command-receipts.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipts_idempotency_lifecycle() {
        let tmp = std::env::temp_dir().join(format!("corral-receipts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let store = open_receipts_in(&tmp);
        assert_eq!(store.status("cmd-1")["status"], "unseen");
        assert!(matches!(
            store.begin("cmd-1", "input.text", "claude:a"),
            ReceiptBegin::New
        ));
        assert_eq!(store.status("cmd-1")["status"], "dispatching");
        assert!(matches!(
            store.begin("cmd-1", "input.text", "claude:a"),
            ReceiptBegin::InFlight
        ));
        store.complete("cmd-1", &json!({ "ok": true, "status": "delivered" }));
        assert_eq!(store.status("cmd-1")["status"], "delivered");
        match store.begin("cmd-1", "input.text", "claude:a") {
            ReceiptBegin::Duplicate(v) => assert_eq!(v["status"], "delivered"),
            other => panic!("expected duplicate, got {other:?}"),
        }
        assert!(matches!(
            store.begin("cmd-2", "input.text", "claude:a"),
            ReceiptBegin::New
        ));
        store.fail("cmd-2", "unavailable", "boom");
        assert_eq!(store.status("cmd-2")["status"], "rejected");
        assert!(matches!(
            store.begin("cmd-3", "input.text", "claude:a"),
            ReceiptBegin::New
        ));
        store.mark_uncertain("cmd-3", "uncertain_delivery", "pane exited");
        assert_eq!(store.status("cmd-3")["status"], "unknown");
        let _ = fs::remove_dir_all(&tmp);
    }
}
