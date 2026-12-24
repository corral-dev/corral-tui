//! Shared OpenAI-compatible LLM gateway client for Corral core, daemon, CLI, and TUI.
//!
//! Reads `~/.config/corral/llm-gateway.json` (or `CORRAL_LLM_GATEWAY_CONFIG` /
//! `CORRAL_LLM_GATEWAY_URL` / `CORRAL_LLM_GATEWAY_KEY`). Never passes API keys
//! or user prompts in process argv — all sensitive data flows over curl stdin (`-K -`).

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::paths::{config_dir, corral_env};

const MODEL_CACHE_TTL: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LlmGatewayConfig {
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub model: String,
}

impl LlmGatewayConfig {
    pub fn load() -> Option<Self> {
        let cfg_path = corral_env("LLM_GATEWAY_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|| config_dir().join("llm-gateway.json"));

        let mut cfg = fs::read_to_string(&cfg_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<LlmGatewayConfig>(&raw).ok())
            .unwrap_or_default();

        if let Some(url) = corral_env("LLM_GATEWAY_URL") {
            cfg.base_url = url.trim().to_string();
        }
        if let Some(key) = corral_env("LLM_GATEWAY_KEY") {
            cfg.api_key = key.trim().to_string();
        }
        if let Some(model) = corral_env("TITLE_MODEL") {
            let trimmed = model.trim();
            if !trimmed.is_empty() {
                cfg.model = trimmed.to_string();
            }
        }

        cfg.base_url = cfg.base_url.trim_end_matches('/').to_string();
        if cfg.base_url.is_empty() || cfg.api_key.is_empty() {
            return None;
        }
        if cfg.model.is_empty() {
            cfg.model = "budget-chat".to_string();
        }
        Some(cfg)
    }

    /// Resolves the model alias for Coco's fast front-office loop.
    /// Priority: `CORRAL_COCO_MODEL` env -> `coco.json` `model` -> explicitly configured
    /// `cfg.model` (unless empty or `"budget-chat"`) -> preferred gateway alias from `/models`.
    pub fn resolve_coco_model(&self, timeout_secs: u64) -> String {
        if let Some(explicit) = corral_env("COCO_MODEL") {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        if let Some(settings_model) = crate::coco_frontoffice::load_coco_settings()
            .model
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            return settings_model;
        }
        let configured = self.model.trim();
        if !configured.is_empty() && !configured.eq_ignore_ascii_case("budget-chat") {
            return configured.to_string();
        }
        let available = resolve_gateway_models_cached(self, timeout_secs);
        select_best_coco_model(&available, configured)
    }
}

/// Preferred deterministic, fast tool-calling aliases for Coco front-office in priority order.
pub const COCO_PREFERRED_MODEL_ALIASES: &[&str] = &[
    "chat-fast",
    "chat",
    "default-chat",
    "gemini-4-hydrogen",
    "gemini-3.8-flash",
    "claude-chat",
];

/// Selects the best front-office model from the gateway's live `/models` list,
/// strictly avoiding `openrouter-chat` (`openrouter/auto`) and `budget-chat` when better
/// aliases exist.
pub fn select_best_coco_model(available: &[String], fallback: &str) -> String {
    for preferred in COCO_PREFERRED_MODEL_ALIASES {
        if let Some(found) = available
            .iter()
            .find(|id| id.trim().eq_ignore_ascii_case(preferred))
        {
            return found.trim().to_string();
        }
    }
    if let Some(non_openrouter) = available.iter().find(|id| {
        let t = id.trim();
        !t.is_empty()
            && !t.eq_ignore_ascii_case("openrouter-chat")
            && !t.eq_ignore_ascii_case("budget-chat")
            && !t.to_ascii_lowercase().starts_with("openrouter/")
            && !t.eq_ignore_ascii_case("speech")
    }) {
        return non_openrouter.trim().to_string();
    }
    if !fallback.trim().is_empty() {
        fallback.trim().to_string()
    } else {
        "chat-fast".to_string()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GatewayChatResult {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub model: Option<String>,
}

struct ModelCacheEntry {
    base_url: String,
    models: Vec<String>,
    fetched_at: Instant,
}

static MODEL_CACHE: OnceLock<Mutex<Option<ModelCacheEntry>>> = OnceLock::new();

pub fn resolve_gateway_models_cached(cfg: &LlmGatewayConfig, timeout_secs: u64) -> Vec<String> {
    let cache = MODEL_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some(entry) = guard.as_ref() {
            if entry.base_url == cfg.base_url && entry.fetched_at.elapsed() < MODEL_CACHE_TTL {
                return entry.models.clone();
            }
        }
    }
    let models = probe_gateway_models(cfg, timeout_secs);
    if let Ok(mut guard) = cache.lock() {
        *guard = Some(ModelCacheEntry {
            base_url: cfg.base_url.clone(),
            models: models.clone(),
            fetched_at: Instant::now(),
        });
    }
    models
}

pub fn resolve_gateway_model_cached(cfg: &LlmGatewayConfig, timeout_secs: u64) -> String {
    if cfg.model != "budget-chat" && !cfg.model.trim().is_empty() {
        return cfg.model.clone();
    }
    let models = resolve_gateway_models_cached(cfg, timeout_secs);
    models.first().cloned().unwrap_or_else(|| cfg.model.clone())
}

fn probe_gateway_models(cfg: &LlmGatewayConfig, timeout_secs: u64) -> Vec<String> {
    let url = format!("{}/models", cfg.base_url);
    let mut child = match Command::new("/usr/bin/curl")
        .args([
            "-sS",
            "--max-time",
            &timeout_secs.min(5).to_string(),
            "-K",
            "-",
            "-H",
            "Accept: application/json",
            &url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    if let Some(mut stdin) = child.stdin.take() {
        let escaped_key = cfg.api_key.replace('\\', "\\\\").replace('"', "\\\"");
        let _ = writeln!(stdin, "header = \"Authorization: Bearer {escaped_key}\"");
    }
    if let Ok(out) = child.wait_with_output() {
        if out.status.success() {
            if let Ok(val) = serde_json::from_slice::<Value>(&out.stdout) {
                if let Some(data) = val.get("data").and_then(Value::as_array) {
                    return data
                        .iter()
                        .filter_map(|m| m.get("id").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                        .map(ToString::to_string)
                        .collect();
                }
            }
        }
    }
    Vec::new()
}

/// Simple single-turn chat completion helper returning text content.
pub fn call_gateway_chat(
    cfg: &LlmGatewayConfig,
    prompt: &str,
    timeout_secs: u64,
) -> Option<String> {
    let model = resolve_gateway_model_cached(cfg, timeout_secs);
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "temperature": 0,
        "max_tokens": 2048,
        "stream": false,
    });
    let res = post_chat_completions(cfg, &body, timeout_secs).ok()?;
    res.content
}

/// Multi-turn chat completion with optional OpenAI-compatible function tools.
pub fn call_gateway_chat_tools(
    cfg: &LlmGatewayConfig,
    model: &str,
    messages: &[Value],
    tools: &[Value],
    max_tokens: u32,
    timeout_secs: u64,
) -> Result<GatewayChatResult, String> {
    let mut body = json!({
        "model": model,
        "messages": messages,
        "temperature": 0.2,
        "max_tokens": max_tokens,
        "stream": false,
    });
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools.to_vec());
        body["tool_choice"] = json!("auto");
    }
    post_chat_completions(cfg, &body, timeout_secs)
}

fn post_chat_completions(
    cfg: &LlmGatewayConfig,
    body: &Value,
    timeout_secs: u64,
) -> Result<GatewayChatResult, String> {
    let body_str = serde_json::to_string(body).map_err(|e| e.to_string())?;
    let url = format!("{}/chat/completions", cfg.base_url);
    let mut child = Command::new("/usr/bin/curl")
        .args([
            "-sS",
            "--max-time",
            &timeout_secs.to_string(),
            "-K",
            "-",
            "-H",
            "Accept: application/json",
            "-H",
            "Content-Type: application/json",
            "--write-out",
            "\\n%{http_code}",
            &url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("gateway curl spawn failed: {:?}", e.kind()))?;
    if let Some(mut stdin) = child.stdin.take() {
        let escaped_key = cfg.api_key.replace('\\', "\\\\").replace('"', "\\\"");
        writeln!(stdin, "header = \"Authorization: Bearer {escaped_key}\"")
            .map_err(|e| e.to_string())?;
        let escaped_body = serde_json::to_string(&body_str).map_err(|e| e.to_string())?;
        writeln!(stdin, "data = {escaped_body}").map_err(|e| e.to_string())?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("gateway curl wait failed: {:?}", e.kind()))?;
    if !out.status.success() {
        return Err(format!("gateway curl exit: {:?}", out.status.code()));
    }
    let raw = std::str::from_utf8(&out.stdout).map_err(|e| e.to_string())?;
    let (resp_body, status_str) = raw
        .rsplit_once('\n')
        .ok_or_else(|| "gateway missing HTTP status".to_string())?;
    let status = status_str
        .trim()
        .parse::<u16>()
        .map_err(|_| "gateway invalid HTTP status".to_string())?;
    if !(200..300).contains(&status) {
        let err_msg = serde_json::from_str::<Value>(resp_body)
            .ok()
            .and_then(|v| {
                v.pointer("/error/message")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            })
            .unwrap_or_else(|| format!("HTTP {status}"));
        return Err(format!("gateway HTTP {status}: {err_msg}"));
    }
    parse_chat_completion_json(resp_body)
}

/// Parses an OpenAI-compatible `/chat/completions` JSON response into text + tool calls.
pub fn parse_chat_completion_json(resp_body: &str) -> Result<GatewayChatResult, String> {
    let resp: Value =
        serde_json::from_str(resp_body).map_err(|e| format!("gateway invalid JSON: {e}"))?;
    let model = resp.get("model").and_then(Value::as_str).map(String::from);
    let msg = resp
        .pointer("/choices/0/message")
        .ok_or_else(|| "gateway response missing choices[0].message".to_string())?;
    let content = match msg.get("content") {
        Some(Value::String(s)) => {
            if s.is_empty() {
                None
            } else {
                Some(s.clone())
            }
        }
        Some(Value::Array(arr)) => {
            let joined: String = arr
                .iter()
                .filter_map(|item| {
                    item.as_str()
                        .or_else(|| item.get("text").and_then(Value::as_str))
                })
                .collect();
            if joined.is_empty() {
                None
            } else {
                Some(joined)
            }
        }
        _ => None,
    };
    let mut tool_calls = Vec::new();
    if let Some(arr) = msg.get("tool_calls").and_then(Value::as_array) {
        for (idx, tc) in arr.iter().enumerate() {
            let name = tc
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if name.is_empty() {
                continue;
            }
            let id = tc
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("call_{idx}"));
            let arguments = match tc.pointer("/function/arguments") {
                Some(Value::String(s)) => s.clone(),
                Some(v) => v.to_string(),
                None => "{}".to_string(),
            };
            tool_calls.push(ToolCall {
                id,
                name: name.to_string(),
                arguments,
            });
        }
    }
    Ok(GatewayChatResult {
        content,
        tool_calls,
        model,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_text_and_tool_calls_from_completion_json() {
        let raw = r#"{
            "model": "openrouter-auto",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Let me check that in the background.",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "spawn_background_job",
                            "arguments": "{\"title\":\"Check quotas\",\"prompt\":\"inspect\"}"
                        }
                    }]
                }
            }]
        }"#;
        let parsed = parse_chat_completion_json(raw).unwrap();
        assert_eq!(parsed.model.as_deref(), Some("openrouter-auto"));
        assert_eq!(
            parsed.content.as_deref(),
            Some("Let me check that in the background.")
        );
        assert_eq!(parsed.tool_calls.len(), 1);
        assert_eq!(parsed.tool_calls[0].id, "call_1");
        assert_eq!(parsed.tool_calls[0].name, "spawn_background_job");
    }

    #[test]
    fn parses_array_content_segments() {
        let raw = r#"{
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": [{"type":"text","text":"Hi "},{"text":"Max"}]
                }
            }]
        }"#;
        let parsed = parse_chat_completion_json(raw).unwrap();
        assert_eq!(parsed.content.as_deref(), Some("Hi Max"));
        assert!(parsed.tool_calls.is_empty());
    }

    #[test]
    fn select_best_coco_model_skips_openrouter_and_budget() {
        let models = vec![
            "openrouter-chat".to_string(),
            "openrouter/auto".to_string(),
            "budget-chat".to_string(),
            "chat".to_string(),
            "chat-fast".to_string(),
        ];
        assert_eq!(
            select_best_coco_model(&models, "openrouter-chat"),
            "chat-fast"
        );

        let without_fast = vec!["openrouter-chat".to_string(), "chat".to_string()];
        assert_eq!(select_best_coco_model(&without_fast, "budget-chat"), "chat");
    }

    #[test]
    fn resolve_coco_model_respects_explicitly_configured_gateway_model() {
        let cfg = LlmGatewayConfig {
            base_url: "http://127.0.0.1:9999/v1".to_string(),
            api_key: "test".to_string(),
            model: "openrouter-chat".to_string(),
        };
        assert_eq!(cfg.resolve_coco_model(1), "openrouter-chat");
    }
}
