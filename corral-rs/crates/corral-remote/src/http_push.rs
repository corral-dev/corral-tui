//! Stateless encrypted HTTP Push Gateway client (`POST <gateway>/v2/push`).
//!
//! Allows the host to deliver end-to-end encrypted APNs push payloads in pure
//! P2P (`iroh`) or LAN mode without maintaining a persistent WebSocket relay
//! connection. Receipts returned by the gateway match `FRAME_PUSH_RECEIPT` and
//! feed directly back into `PushEngine::on_push_receipt`.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, watch, Semaphore};

const PUSH_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONCURRENT_HTTP_PUSHES: usize = 8;

/// Outbound stateless HTTP push delivery job.
#[derive(Clone, Debug)]
pub struct HttpPushJob {
    pub gateway_url: String,
    pub grant: String,
    pub token: String,
    pub env: String,
    pub payload: String,
    pub id: String,
    pub host_id: String,
}

/// Seals a push notification plaintext for a paired device using the single
/// authoritative `config::decode_pubkey_32` decoder (supporting both 43/44-char
/// Base64URL/Base64 keys created by `pair.claim` and legacy 64-char hex keys).
pub fn seal_for_paired_device(
    host_identity_private: &[u8; 32],
    device_public_key: &str,
    plaintext: &[u8],
) -> anyhow::Result<Vec<u8>> {
    let pk = crate::config::decode_pubkey_32(device_public_key).ok_or_else(|| {
        anyhow::anyhow!(
            "invalid device pubkey (len={})",
            device_public_key.trim().len()
        )
    })?;
    crate::crypto::seal_for_device(host_identity_private, &pk, plaintext)
}

/// Routes a prepared push frame through the stateless HTTP Push Gateway when
/// `gateway_url` and `grant` are populated, or falls back to the legacy
/// WebSocket `FRAME_PUSH` channel when `relay_ws_active` is true.
#[allow(clippy::too_many_arguments)]
pub fn dispatch_push_payload(
    gateway_url: &str,
    grant: &str,
    token: &str,
    env: &str,
    payload: &str,
    id: &str,
    host_id: &str,
    relay_ws_active: bool,
    http_tx: &mpsc::UnboundedSender<HttpPushJob>,
    legacy_ws_tx: &mpsc::UnboundedSender<Vec<u8>>,
    legacy_wire_json: impl FnOnce() -> anyhow::Result<Vec<u8>>,
) -> anyhow::Result<()> {
    if !gateway_url.is_empty() && !grant.is_empty() {
        return http_tx
            .send(HttpPushJob {
                gateway_url: gateway_url.to_string(),
                grant: grant.to_string(),
                token: token.to_string(),
                env: env.to_string(),
                payload: payload.to_string(),
                id: id.to_string(),
                host_id: host_id.to_string(),
            })
            .map_err(|e| anyhow::anyhow!("http push channel closed: {e}"));
    }
    if !relay_ws_active {
        return Err(anyhow::anyhow!("no push transport configured"));
    }
    let body = legacy_wire_json()?;
    legacy_ws_tx
        .send(body)
        .map_err(|e| anyhow::anyhow!("push channel closed: {e}"))
}

/// Validates and normalizes a stateless push gateway base URL.
///
/// Accepts `https://<host>...` for production gateways and `http://127.0.0.1...` /
/// `http://localhost...` / `http://[::1]...` for local loopback tests.
pub fn validate_push_gateway_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.len() > 256 {
        return None;
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("https://") {
        if rest.is_empty() || rest.starts_with('/') {
            return None;
        }
        return Some(trimmed.to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("http://") {
        let authority = rest.split('/').next().unwrap_or("");
        if authority == "127.0.0.1"
            || authority.starts_with("127.0.0.1:")
            || authority == "localhost"
            || authority.starts_with("localhost:")
            || authority == "[::1]"
            || authority.starts_with("[::1]:")
        {
            return Some(trimmed.to_string());
        }
    }
    None
}

/// Builds the shared HTTP client for stateless push delivery.
pub fn build_http_push_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(PUSH_HTTP_TIMEOUT)
        .connect_timeout(Duration::from_secs(6))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Delivers one encrypted push job to `POST <gateway_url>/v2/push` and returns
/// a `PushReceipt`-shaped JSON object.
pub async fn send_http_push(client: &reqwest::Client, job: &HttpPushJob) -> Value {
    let endpoint = format!("{}/v2/push", job.gateway_url.trim_end_matches('/'));
    let body = json!({
        "token": job.token,
        "env": job.env,
        "payload": job.payload,
        "id": job.id,
        "host_id": job.host_id,
    });
    let body_bytes = match serde_json::to_vec(&body) {
        Ok(b) => b,
        Err(e) => {
            return json!({
                "id": job.id,
                "ok": false,
                "code": "bad_request",
                "status": 0,
                "reason": format!("encode failed: {e}"),
                "apns_id": "",
            });
        }
    };

    let resp = match client
        .post(&endpoint)
        .header("authorization", format!("Bearer {}", job.grant))
        .header("content-type", "application/json")
        .body(body_bytes)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return json!({
                "id": job.id,
                "ok": false,
                "code": "transport",
                "status": 0,
                "reason": e.to_string(),
                "apns_id": "",
            });
        }
    };

    let status = resp.status().as_u16();
    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            return json!({
                "id": job.id,
                "ok": false,
                "code": "transport",
                "status": status,
                "reason": e.to_string(),
                "apns_id": "",
            });
        }
    };

    if let Ok(mut parsed) = serde_json::from_slice::<Value>(&bytes) {
        if parsed.is_object() {
            if parsed
                .get("id")
                .and_then(Value::as_str)
                .map(str::is_empty)
                .unwrap_or(true)
            {
                parsed["id"] = Value::String(job.id.clone());
            }
            return parsed;
        }
    }

    let code = match status {
        401 => "unauthorized",
        403 => "forbidden",
        429 => "throttled",
        503 => "no_push_config",
        _ => "transport",
    };
    let snippet = String::from_utf8_lossy(&bytes);
    json!({
        "id": job.id,
        "ok": false,
        "code": code,
        "status": status,
        "reason": snippet.trim().chars().take(240).collect::<String>(),
        "apns_id": "",
    })
}

/// Spawns the background stateless HTTP push worker loop.
///
/// Runs independently of the legacy WebSocket relay so pure P2P / LAN hosts
/// deliver E2EE APNs notifications with bounded concurrency and receipt feedback.
pub fn spawn_http_push_worker(
    mut rx: mpsc::UnboundedReceiver<HttpPushJob>,
    receipt_tx: mpsc::UnboundedSender<Value>,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let client = build_http_push_client();
        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_HTTP_PUSHES));
        loop {
            tokio::select! {
                maybe_job = rx.recv() => {
                    let Some(job) = maybe_job else { break; };
                    let Ok(permit) = sem.clone().acquire_owned().await else { break; };
                    let c = client.clone();
                    let rtx = receipt_tx.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let receipt = send_http_push(&c, &job).await;
                        let _ = rtx.send(receipt);
                    });
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn validate_gateway_url_rules() {
        assert_eq!(
            validate_push_gateway_url("https://push.example.com/"),
            Some("https://push.example.com".to_string())
        );
        assert_eq!(
            validate_push_gateway_url("http://127.0.0.1:8788/"),
            Some("http://127.0.0.1:8788".to_string())
        );
        assert_eq!(validate_push_gateway_url("http://example.com"), None);
        assert_eq!(validate_push_gateway_url("ftp://example.com"), None);
        assert_eq!(validate_push_gateway_url(""), None);
    }

    #[tokio::test]
    async fn send_http_push_delivers_and_returns_receipt() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(req.starts_with("POST /v2/push HTTP/1.1\r\n"));
            assert!(req
                .to_ascii_lowercase()
                .contains("authorization: bearer v1.fake.sig\r\n"));
            let resp_body = r#"{"id":"push-99","ok":true,"code":"ok","status":200,"reason":"","apns_id":"apns-ok-1"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let (tx, rx) = mpsc::unbounded_channel();
        let (rtx, mut rrx) = mpsc::unbounded_channel();
        let (sd_tx, sd_rx) = watch::channel(false);
        let worker = spawn_http_push_worker(rx, rtx, sd_rx);

        tx.send(HttpPushJob {
            gateway_url: format!("http://{addr}"),
            grant: "v1.fake.sig".into(),
            token: "ab".repeat(32),
            env: "production".into(),
            payload: "Y2lwaGVy".into(),
            id: "push-99".into(),
            host_id: "host-1".into(),
        })
        .unwrap();

        let receipt = tokio::time::timeout(Duration::from_secs(5), rrx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(receipt["id"], "push-99");
        assert_eq!(receipt["ok"], true);
        assert_eq!(receipt["code"], "ok");
        assert_eq!(receipt["apns_id"], "apns-ok-1");

        let _ = sd_tx.send(true);
        let _ = worker.await;
        let _ = server.await;
    }
}
