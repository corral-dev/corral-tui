//! Live connection status, LAN address discovery, and `remote-status.json` builder.

use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::{find_device_by_pubkey_bytes, load_state_from, remote_dir};
use crate::protocol::ChannelId;

fn now_unix_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn hex_channel_id(ch: &ChannelId) -> String {
    let mut s = String::with_capacity(ch.len() * 2);
    for b in ch {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Discovers non-loopback, non-link-local, non-TUN LAN IPv4 addresses on this host.
pub fn discover_lan_ipv4_addrs() -> Vec<String> {
    let mut seen = HashSet::new();
    let mut addrs = Vec::new();

    if let Ok(out) = Command::new("/sbin/ifconfig").output() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let trimmed = line.trim();
                // Skip point-to-point / utun / proxy tunnel interfaces (`inet 198.18.0.1 --> ...`)
                if !trimmed.starts_with("inet ") || trimmed.contains("-->") {
                    continue;
                }
                let Some(ip_str) = trimmed.split_whitespace().nth(1) else {
                    continue;
                };
                let Ok(ip) = ip_str.parse::<Ipv4Addr>() else {
                    continue;
                };
                if !is_usable_lan_ipv4(ip) {
                    continue;
                }
                let s = ip.to_string();
                if seen.insert(s.clone()) {
                    addrs.push(s);
                }
            }
        }
    }

    addrs
}

pub fn is_usable_lan_ipv4(ip: Ipv4Addr) -> bool {
    if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_broadcast() {
        return false;
    }
    let octets = ip.octets();
    // Skip RFC 2544 benchmark range (198.18.0.0/15), commonly used by macOS proxy TUNs
    if octets[0] == 198 && (octets[1] == 18 || octets[1] == 19) {
        return false;
    }
    // Skip CGNAT / Tailscale-only if needed? No, 100.64.0.0/10 (Tailscale) is actually useful for remote LAN!
    true
}

/// Builds `local_hints` containing loopback + all discovered LAN IPv4 addresses.
pub fn build_local_hints(port: u16) -> Vec<String> {
    let mut hints = Vec::new();
    hints.push(format!("127.0.0.1:{port}"));
    for ip in discover_lan_ipv4_addrs() {
        let hint = format!("{ip}:{port}");
        if !hints.contains(&hint) {
            hints.push(hint);
        }
    }
    hints
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConnectedClientRecord {
    pub id: String,
    pub name: String,
    pub transport: String,
    pub connected_at: f64,
    pub last_seen_at: f64,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub channel: String,
}

#[derive(Clone, Debug, Default)]
struct TrackerInner {
    online: HashMap<String, ConnectedClientRecord>,
    recent: Vec<ConnectedClientRecord>,
    relay_online: bool,
    relay_connected_at: f64,
    relay_error: String,
    p2p_online: bool,
    p2p_endpoint_id: String,
    p2p_relay_url: String,
    p2p_error: String,
    push_last_error: String,
    push_seal_errors: u64,
}

/// Thread-safe shared status tracker updated by the local UDS worker and relay client,
/// and serialized periodically to `~/.local/state/corral/remote/remote-status.json`.
#[derive(Clone, Debug, Default)]
pub struct RemoteStatusTracker {
    inner: Arc<Mutex<TrackerInner>>,
}

impl RemoteStatusTracker {
    pub fn new() -> Self {
        Self::default()
    }

    fn resolve_device_identity(device_pubkey: Option<&[u8; 32]>) -> (String, String) {
        let Some(pk) = device_pubkey else {
            return ("local".to_string(), "Local Client".to_string());
        };
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        let pk_b64 = URL_SAFE_NO_PAD.encode(pk);
        let state = load_state_from(&remote_dir());
        if let Some(dev) = find_device_by_pubkey_bytes(&state, pk) {
            let name = if dev.name.trim().is_empty() {
                dev.id.clone()
            } else {
                dev.name.clone()
            };
            return (dev.id.clone(), name);
        }
        let short: String = pk_b64.chars().take(10).collect();
        (short.clone(), format!("Device {short}"))
    }

    pub fn mark_channel_connected(
        &self,
        ch: &ChannelId,
        transport: &str,
        device_pubkey: Option<&[u8; 32]>,
    ) {
        let ch_hex = hex_channel_id(ch);
        let (dev_id, dev_name) = Self::resolve_device_identity(device_pubkey);
        let now = now_unix_f64();
        let rec = ConnectedClientRecord {
            id: dev_id,
            name: dev_name,
            transport: transport.to_string(),
            connected_at: now,
            last_seen_at: now,
            channel: ch_hex.clone(),
        };
        if let Ok(mut guard) = self.inner.lock() {
            guard.online.insert(ch_hex, rec);
        }
    }

    pub fn update_channel_name(&self, ch: &ChannelId, name: &str) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return;
        }
        let ch_hex = hex_channel_id(ch);
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(rec) = guard.online.get_mut(&ch_hex) {
                rec.name = trimmed.to_string();
                rec.last_seen_at = now_unix_f64();
            }
        }
    }

    pub fn touch_channel(&self, ch: &ChannelId) {
        let ch_hex = hex_channel_id(ch);
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(rec) = guard.online.get_mut(&ch_hex) {
                rec.last_seen_at = now_unix_f64();
            }
        }
    }

    pub fn mark_channel_disconnected(&self, ch: &ChannelId) {
        let ch_hex = hex_channel_id(ch);
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(mut rec) = guard.online.remove(&ch_hex) {
                rec.last_seen_at = now_unix_f64();
                guard.recent.retain(|r| r.id != rec.id);
                guard.recent.insert(0, rec);
                if guard.recent.len() > 20 {
                    guard.recent.truncate(20);
                }
            }
        }
    }

    pub fn set_relay_online(&self, online: bool, error: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.relay_online = online;
            if online {
                guard.relay_connected_at = now_unix_f64();
                guard.relay_error.clear();
            } else {
                guard.relay_error = error.to_string();
            }
        }
    }

    pub fn set_p2p_status(&self, online: bool, endpoint_id: &str, relay_url: &str, error: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.p2p_online = online;
            if !endpoint_id.is_empty() {
                guard.p2p_endpoint_id = endpoint_id.to_string();
            }
            guard.p2p_relay_url = relay_url.to_string();
            guard.p2p_error = error.to_string();
        }
    }

    pub fn record_push_seal_error(&self, device_id: &str, error: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.push_seal_errors = guard.push_seal_errors.saturating_add(1);
            guard.push_last_error = format!("seal({device_id}): {error}");
        }
    }

    pub fn record_push_receipt_outcome(&self, ok: bool, code: &str, reason: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            if ok {
                guard.push_last_error.clear();
            } else if !code.is_empty() {
                guard.push_last_error = if reason.is_empty() {
                    code.to_string()
                } else {
                    format!("{code}: {reason}")
                };
            }
        }
    }

    pub fn p2p_relay_url(&self) -> String {
        self.inner
            .lock()
            .map(|g| g.p2p_relay_url.clone())
            .unwrap_or_default()
    }

    pub fn online_count(&self) -> usize {
        self.inner.lock().map(|g| g.online.len()).unwrap_or(0)
    }

    pub fn snapshot_json(
        &self,
        version: &str,
        bind_port: u16,
        mdns_active: bool,
        relay_enabled: bool,
    ) -> Value {
        let now = now_unix_f64();
        let (
            online,
            recent,
            relay_online,
            relay_connected_at,
            relay_error,
            p2p_online,
            p2p_endpoint_id,
            p2p_relay_url,
            p2p_error,
            push_last_error,
            push_seal_errors,
        ) = self
            .inner
            .lock()
            .map(|g| {
                let mut on: Vec<ConnectedClientRecord> = g.online.values().cloned().collect();
                on.sort_by(|a, b| b.connected_at.total_cmp(&a.connected_at));
                (
                    on,
                    g.recent.clone(),
                    g.relay_online,
                    g.relay_connected_at,
                    g.relay_error.clone(),
                    g.p2p_online,
                    g.p2p_endpoint_id.clone(),
                    g.p2p_relay_url.clone(),
                    g.p2p_error.clone(),
                    g.push_last_error.clone(),
                    g.push_seal_errors,
                )
            })
            .unwrap_or_default();

        let local_hints = build_local_hints(bind_port);

        json!({
            "updated_at": now,
            "version": version,
            "implementation": "rust",
            "online": online,
            "recent": recent,
            "relay_online": relay_enabled && relay_online,
            "relay_connected_at": if relay_enabled && relay_online { relay_connected_at } else { 0.0 },
            "relay_error": if relay_enabled { relay_error } else { String::new() },
            "p2p_online": p2p_online,
            "p2p_endpoint_id": p2p_endpoint_id,
            "p2p_relay_url": p2p_relay_url,
            "p2p_error": p2p_error,
            "push_last_error": push_last_error,
            "push_seal_errors": push_seal_errors,
            "local_port": bind_port,
            "local_hints": local_hints,
            "mdns": mdns_active,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usable_lan_ipv4_filters_loopback_link_local_and_tun() {
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(127, 0, 0, 1)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(169, 254, 1, 10)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(198, 19, 1, 2)));
        assert!(is_usable_lan_ipv4(Ipv4Addr::new(192, 168, 1, 42)));
        assert!(is_usable_lan_ipv4(Ipv4Addr::new(10, 10, 10, 4)));
    }

    #[test]
    fn tracker_records_online_and_recent_lifecycle() {
        let tracker = RemoteStatusTracker::new();
        let ch = [0xab; 16];
        tracker.mark_channel_connected(&ch, "local", None);
        tracker.update_channel_name(&ch, "MacBook Pro");
        let snap1 = tracker.snapshot_json("0.1.0", 8737, true, false);
        assert_eq!(snap1["online"].as_array().unwrap().len(), 1);
        assert_eq!(snap1["online"][0]["name"], "MacBook Pro");
        assert!(snap1["local_hints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some("127.0.0.1:8737")));

        tracker.mark_channel_disconnected(&ch);
        let snap2 = tracker.snapshot_json("0.1.0", 8737, true, false);
        assert_eq!(snap2["online"].as_array().unwrap().len(), 0);
        assert_eq!(snap2["recent"].as_array().unwrap().len(), 1);
        assert_eq!(snap2["recent"][0]["name"], "MacBook Pro");
    }
}
