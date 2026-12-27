//! Shared OpenAI-compatible LLM gateway client for Corral core, daemon, CLI, and TUI.
//!
//! Reads `~/.config/corral/llm-gateway.json` (or `CORRAL_LLM_GATEWAY_CONFIG` /
//! `CORRAL_LLM_GATEWAY_URL` / `CORRAL_LLM_GATEWAY_KEY`). Never passes API keys
//! or user prompts in process argv — all sensitive data flows over curl stdin (`-K -`).

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::paths::{config_dir, corral_env};

const MODEL_CACHE_TTL: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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
        let settings_model = crate::coco_frontoffice::load_coco_settings().model;
        self.resolve_coco_model_with_settings(settings_model.as_deref(), timeout_secs)
    }

    pub fn resolve_coco_model_with_settings(
        &self,
        settings_model: Option<&str>,
        timeout_secs: u64,
    ) -> String {
        if let Some(explicit) = corral_env("COCO_MODEL") {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        if let Some(model) = settings_model.map(str::trim).filter(|s| !s.is_empty()) {
            return model.to_string();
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

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayTokenUsage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GatewayChatResult {
    pub content: Option<String>,
    pub reasoning_content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub model: Option<String>,
    pub finish_reason: Option<String>,
    pub usage: Option<GatewayTokenUsage>,
}

pub const SUBSWAP_OPENCODE_GO_PREFIX: &str = "subswap-opencode-go/";
pub const SUBSWAP_VOLCENGINE_PREFIX: &str = "subswap-volcengine/";
pub const SUBSWAP_OPENCODE_GO_DEFAULT_MODEL: &str = "deepseek-v4.1-flash";
pub const SUBSWAP_VOLCENGINE_DEFAULT_MODEL: &str = "deepseek-v4-1-flash";
const OPENCODE_GO_DEFAULT_ROOT: &str = "https://opencode.ai/inference/go";
const VOLCENGINE_DEFAULT_ENDPOINT: &str = "https://ark.cn-beijing.volces.com/api/coding/v3";
const SUBSWAP_STATUS_CACHE_TTL: Duration = Duration::from_secs(60);
const SUBSWAP_COOLDOWN_SECS: u64 = 180;
const SUBSWAP_USER_AGENT: &str = "pi-agent/1.12";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SubswapPiKind {
    OpenCodeGo,
    Volcengine,
}

impl SubswapPiKind {
    pub fn provider_prefix(self) -> &'static str {
        match self {
            Self::OpenCodeGo => "subswap-opencode-go",
            Self::Volcengine => "subswap-volcengine",
        }
    }

    pub fn default_deepseek_model(self) -> &'static str {
        match self {
            Self::OpenCodeGo => SUBSWAP_OPENCODE_GO_DEFAULT_MODEL,
            Self::Volcengine => SUBSWAP_VOLCENGINE_DEFAULT_MODEL,
        }
    }

    pub fn companion(self) -> Self {
        match self {
            Self::OpenCodeGo => Self::Volcengine,
            Self::Volcengine => Self::OpenCodeGo,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubswapPiAccount {
    pub id: String,
    pub kind: SubswapPiKind,
    pub base_url: String,
    pub exhausted: bool,
    pub max_usage_pct: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CocoLlmRoute {
    SubswapPi {
        primary: SubswapPiKind,
        primary_model: String,
        fallback: Option<(SubswapPiKind, String)>,
    },
    Gateway {
        cfg: LlmGatewayConfig,
        model: String,
    },
}

impl CocoLlmRoute {
    pub fn display_model(&self) -> String {
        match self {
            Self::SubswapPi {
                primary,
                primary_model,
                ..
            } => format!("{}/{}", primary.provider_prefix(), primary_model),
            Self::Gateway { model, .. } => model.clone(),
        }
    }
}

struct SubswapStatusCache {
    accounts: Vec<SubswapPiAccount>,
    fetched_at: Instant,
}

static SUBSWAP_STATUS_CACHE: OnceLock<Mutex<Option<SubswapStatusCache>>> = OnceLock::new();
static SUBSWAP_ACCOUNT_COOLDOWNS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

pub fn is_subswap_pi_model_spec(spec: &str) -> bool {
    let lower = spec.trim().to_ascii_lowercase();
    lower == "subswap-pi"
        || lower.starts_with(SUBSWAP_OPENCODE_GO_PREFIX)
        || lower.starts_with(SUBSWAP_VOLCENGINE_PREFIX)
}

fn strip_thinking_suffix(model: &str) -> &str {
    match model.rsplit_once(':') {
        Some((base, suffix))
            if matches!(
                suffix.to_ascii_lowercase().as_str(),
                "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
            ) =>
        {
            base
        }
        _ => model,
    }
}

fn build_subswap_pi_route(spec: &str) -> CocoLlmRoute {
    let trimmed = spec.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix(SUBSWAP_OPENCODE_GO_PREFIX) {
        let model = strip_thinking_suffix(trimmed[trimmed.len() - rest.len()..].trim());
        let primary_model = if model.is_empty() {
            SUBSWAP_OPENCODE_GO_DEFAULT_MODEL.to_string()
        } else {
            model.to_string()
        };
        return CocoLlmRoute::SubswapPi {
            primary: SubswapPiKind::OpenCodeGo,
            primary_model,
            fallback: Some((
                SubswapPiKind::Volcengine,
                SUBSWAP_VOLCENGINE_DEFAULT_MODEL.to_string(),
            )),
        };
    }
    if let Some(rest) = lower.strip_prefix(SUBSWAP_VOLCENGINE_PREFIX) {
        let model = strip_thinking_suffix(trimmed[trimmed.len() - rest.len()..].trim());
        let primary_model = if model.is_empty() {
            SUBSWAP_VOLCENGINE_DEFAULT_MODEL.to_string()
        } else {
            model.to_string()
        };
        return CocoLlmRoute::SubswapPi {
            primary: SubswapPiKind::Volcengine,
            primary_model,
            fallback: Some((
                SubswapPiKind::OpenCodeGo,
                SUBSWAP_OPENCODE_GO_DEFAULT_MODEL.to_string(),
            )),
        };
    }
    CocoLlmRoute::SubswapPi {
        primary: SubswapPiKind::OpenCodeGo,
        primary_model: SUBSWAP_OPENCODE_GO_DEFAULT_MODEL.to_string(),
        fallback: Some((
            SubswapPiKind::Volcengine,
            SUBSWAP_VOLCENGINE_DEFAULT_MODEL.to_string(),
        )),
    }
}

fn is_openrouter_or_budget_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower.is_empty()
        || lower == "budget-chat"
        || lower == "openrouter-chat"
        || lower.starts_with("openrouter/")
}

fn subswap_auto_discovery_allowed() -> bool {
    if corral_env("COCO_DISABLE_SUBSWAP")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        return false;
    }
    if cfg!(test) && corral_env("SUBSWAP_BIN").is_none() {
        return false;
    }
    if corral_env("LLM_GATEWAY_CONFIG").is_some() || corral_env("LLM_GATEWAY_URL").is_some() {
        return false;
    }
    true
}

fn find_subswap_binary() -> Option<PathBuf> {
    if let Some(explicit) = corral_env("SUBSWAP_BIN") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join("subswap");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let local_bin = home.join(".local").join("bin").join("subswap");
        if local_bin.is_file() {
            return Some(local_bin);
        }
    }
    for fixed in ["/opt/homebrew/bin/subswap", "/usr/local/bin/subswap"] {
        let p = PathBuf::from(fixed);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn normalize_opencode_go_base_url(raw: Option<&str>) -> String {
    let trimmed = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(OPENCODE_GO_DEFAULT_ROOT)
        .trim_end_matches('/');
    if trimmed.ends_with("/openai/v1") || trimmed.ends_with("/v1") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/openai/v1")
    }
}

fn normalize_volcengine_base_url(raw: Option<&str>) -> String {
    let trimmed = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(VOLCENGINE_DEFAULT_ENDPOINT)
        .trim_end_matches('/');
    if trimmed.ends_with("/api/coding") {
        format!("{trimmed}/v3")
    } else {
        trimmed.to_string()
    }
}

fn parse_rfc3339_ms(raw: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

pub fn parse_subswap_pi_accounts(status_json: &str, now_ms: i64) -> Vec<SubswapPiAccount> {
    let Ok(val) = serde_json::from_str::<Value>(status_json) else {
        return Vec::new();
    };
    let Some(accounts) = val.get("accounts").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for acc in accounts {
        let provider = acc.get("provider").and_then(Value::as_str).unwrap_or("");
        if !provider.eq_ignore_ascii_case("pi") {
            continue;
        }
        let Some(id) = acc
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let channel = acc
            .get("channel")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let endpoint = acc
            .get("endpoint")
            .and_then(Value::as_str)
            .or_else(|| acc.get("base_url").and_then(Value::as_str));

        let (kind, base_url) = if channel == "opencode-go" || channel.starts_with("opencode-go:") {
            (
                SubswapPiKind::OpenCodeGo,
                normalize_opencode_go_base_url(endpoint),
            )
        } else if channel == "volcengine" || channel.starts_with("volcengine:") {
            (
                SubswapPiKind::Volcengine,
                normalize_volcengine_base_url(endpoint),
            )
        } else {
            continue;
        };

        let mut exhausted = false;
        let mut max_usage_pct: u32 = 0;
        if let Some(quotas) = acc.get("quotas").and_then(Value::as_array) {
            for q in quotas {
                let reset_passed = q
                    .get("reset_at")
                    .and_then(Value::as_str)
                    .and_then(parse_rfc3339_ms)
                    .is_some_and(|reset_ms| reset_ms <= now_ms);
                if reset_passed {
                    continue;
                }
                let status = q.get("status").and_then(Value::as_str).unwrap_or("");
                let used = q.get("used").and_then(Value::as_f64);
                let limit = q.get("limit").and_then(Value::as_f64);
                if status.eq_ignore_ascii_case("exhausted")
                    || used.zip(limit).is_some_and(|(u, l)| l > 0.0 && u >= l)
                {
                    exhausted = true;
                }
                if let Some(u) = used {
                    max_usage_pct = max_usage_pct.max(u.clamp(0.0, 100.0) as u32);
                }
            }
        }

        out.push(SubswapPiAccount {
            id: id.to_string(),
            kind,
            base_url,
            exhausted,
            max_usage_pct,
        });
    }
    out.sort_by(|a, b| {
        a.exhausted
            .cmp(&b.exhausted)
            .then_with(|| a.max_usage_pct.cmp(&b.max_usage_pct))
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

fn discover_subswap_pi_accounts_cached() -> Vec<SubswapPiAccount> {
    let cache = SUBSWAP_STATUS_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some(entry) = guard.as_ref() {
            if entry.fetched_at.elapsed() < SUBSWAP_STATUS_CACHE_TTL {
                return entry.accounts.clone();
            }
        }
    }
    let accounts = probe_subswap_pi_accounts();
    if let Ok(mut guard) = cache.lock() {
        *guard = Some(SubswapStatusCache {
            accounts: accounts.clone(),
            fetched_at: Instant::now(),
        });
    }
    accounts
}

fn probe_subswap_pi_accounts() -> Vec<SubswapPiAccount> {
    let Some(bin) = find_subswap_binary() else {
        return Vec::new();
    };
    let out = match Command::new(bin)
        .args(["status", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return Vec::new(),
    };
    let Ok(text) = std::str::from_utf8(&out.stdout) else {
        return Vec::new();
    };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    parse_subswap_pi_accounts(text, now_ms)
}

fn fetch_subswap_secret(account_id: &str) -> Result<String, String> {
    let bin = find_subswap_binary().ok_or_else(|| "subswap binary not found".to_string())?;
    let target = format!("pi/{account_id}");
    let out = Command::new(bin)
        .args(["auth", &target])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .map_err(|_| "subswap auth spawn failed".to_string())?;
    if !out.status.success() {
        return Err(format!("subswap auth failed for {account_id}"));
    }
    let val: Value = serde_json::from_slice(&out.stdout)
        .map_err(|_| "subswap auth returned invalid JSON".to_string())?;
    let secret = val
        .get("secret")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("subswap auth returned empty secret for {account_id}"))?;
    Ok(secret.to_string())
}

fn mark_subswap_account_cooldown(account_id: &str) {
    let map = SUBSWAP_ACCOUNT_COOLDOWNS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = map.lock() {
        guard.insert(
            account_id.to_string(),
            Instant::now() + Duration::from_secs(SUBSWAP_COOLDOWN_SECS),
        );
    }
}

fn is_subswap_account_cooling(account_id: &str) -> bool {
    let map = SUBSWAP_ACCOUNT_COOLDOWNS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = map.lock() {
        if let Some(until) = guard.get(account_id) {
            return Instant::now() < *until;
        }
    }
    false
}

pub fn is_subswap_failover_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    if [
        "http 401",
        "http 402",
        "http 429",
        "http 500",
        "http 502",
        "http 503",
        "http 504",
        "http 529",
        "curl exit",
        "accountquotaexceeded",
        "gousagelimiterr",
        "go_usage_limit",
        "usage limit",
        "rate limit",
        "rate_limit",
        "too many requests",
        "quota",
        "overloaded",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return true;
    }
    if lower.contains("http 403") {
        return [
            "quota",
            "credit",
            "billing",
            "balance",
            "budget",
            "rate",
            "unauthorized",
            "forbidden",
            "invalid",
        ]
        .iter()
        .any(|needle| lower.contains(needle));
    }
    false
}

/// Resolves Coco's active LLM route (shared across front-office, proactive triage,
/// sleep consolidation, and `corral coco status`).
///
/// Priority:
/// 1. Explicit `CORRAL_COCO_MODEL` env var
/// 2. Explicit `~/.config/corral/coco.json` `model`
/// 3. Explicit non-OpenRouter/non-budget `llm-gateway.json` `model`
/// 4. Local Subswap flat-rate Pi DeepSeek pools (`subswap-opencode-go` -> `subswap-volcengine`)
/// 5. Configured `llm-gateway.json` fallback
pub fn resolve_coco_route(timeout_secs: u64) -> Option<CocoLlmRoute> {
    let explicit = corral_env("COCO_MODEL")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            crate::coco_frontoffice::load_coco_settings()
                .model
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });

    if let Some(spec) = explicit {
        if is_subswap_pi_model_spec(&spec) {
            return Some(build_subswap_pi_route(&spec));
        }
        return LlmGatewayConfig::load().map(|cfg| CocoLlmRoute::Gateway { cfg, model: spec });
    }

    let gateway_cfg = LlmGatewayConfig::load();
    if let Some(ref cfg) = gateway_cfg {
        let configured = cfg.model.trim();
        if !is_openrouter_or_budget_model(configured) {
            return Some(CocoLlmRoute::Gateway {
                cfg: cfg.clone(),
                model: configured.to_string(),
            });
        }
    }

    if subswap_auto_discovery_allowed() {
        let accounts = discover_subswap_pi_accounts_cached();
        let has_opencode = accounts.iter().any(|a| a.kind == SubswapPiKind::OpenCodeGo);
        let has_volc = accounts.iter().any(|a| a.kind == SubswapPiKind::Volcengine);
        if has_opencode {
            return Some(CocoLlmRoute::SubswapPi {
                primary: SubswapPiKind::OpenCodeGo,
                primary_model: SUBSWAP_OPENCODE_GO_DEFAULT_MODEL.to_string(),
                fallback: has_volc.then(|| {
                    (
                        SubswapPiKind::Volcengine,
                        SUBSWAP_VOLCENGINE_DEFAULT_MODEL.to_string(),
                    )
                }),
            });
        }
        if has_volc {
            return Some(CocoLlmRoute::SubswapPi {
                primary: SubswapPiKind::Volcengine,
                primary_model: SUBSWAP_VOLCENGINE_DEFAULT_MODEL.to_string(),
                fallback: None,
            });
        }
    }

    gateway_cfg.map(|cfg| {
        let model = cfg.resolve_coco_model(timeout_secs);
        CocoLlmRoute::Gateway { cfg, model }
    })
}

/// Returns true when any Coco LLM route (local Subswap Pi pool or configured gateway) is available.
pub fn coco_llm_available() -> bool {
    resolve_coco_route(2).is_some()
}

/// Returns the human-readable resolved model identifier for Coco status reporting.
pub fn resolve_coco_llm_display(timeout_secs: u64) -> Option<String> {
    resolve_coco_route(timeout_secs).map(|r| r.display_model())
}

/// Resolves ordered `--model` specs for Coco background `pi` workers.
/// When Coco uses Subswap Pi DeepSeek pools (or `CORRAL_COCO_WORKER_MODEL` is set),
/// pins `pi` to `subswap-opencode-go/deepseek-v4.1-flash:max` with failover to
/// `subswap-volcengine/deepseek-v4-1-flash:max` instead of inheriting Pi's global default.
pub fn resolve_coco_pi_worker_models() -> Vec<String> {
    if let Some(explicit) = corral_env("COCO_WORKER_MODEL") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let mut out = vec![trimmed.to_string()];
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with(SUBSWAP_OPENCODE_GO_PREFIX) {
                out.push(format!(
                    "{}/{}:max",
                    SubswapPiKind::Volcengine.provider_prefix(),
                    SUBSWAP_VOLCENGINE_DEFAULT_MODEL
                ));
            } else if lower.starts_with(SUBSWAP_VOLCENGINE_PREFIX) {
                out.push(format!(
                    "{}/{}:max",
                    SubswapPiKind::OpenCodeGo.provider_prefix(),
                    SUBSWAP_OPENCODE_GO_DEFAULT_MODEL
                ));
            }
            return out;
        }
    }
    match resolve_coco_route(2) {
        Some(CocoLlmRoute::SubswapPi {
            primary,
            primary_model,
            fallback,
        }) => {
            let mut out = vec![format!(
                "{}/{}:max",
                primary.provider_prefix(),
                primary_model
            )];
            if let Some((fb_kind, fb_model)) = fallback {
                out.push(format!("{}/{}:max", fb_kind.provider_prefix(), fb_model));
            }
            out
        }
        _ => Vec::new(),
    }
}

fn ordered_subswap_candidates(
    accounts: &[SubswapPiAccount],
    primary: SubswapPiKind,
    primary_model: &str,
    fallback: Option<(SubswapPiKind, &str)>,
) -> Vec<(SubswapPiAccount, String)> {
    let mut pools: Vec<(SubswapPiKind, String)> = vec![(primary, primary_model.to_string())];
    if let Some((fb_kind, fb_model)) = fallback {
        if fb_kind != primary {
            pools.push((fb_kind, fb_model.to_string()));
        }
    }
    let mut ready = Vec::new();
    let mut cooling = Vec::new();
    for (kind, model) in pools {
        for acc in accounts.iter().filter(|a| a.kind == kind) {
            if is_subswap_account_cooling(&acc.id) {
                cooling.push((acc.clone(), model.clone()));
            } else {
                ready.push((acc.clone(), model.clone()));
            }
        }
    }
    ready.extend(cooling);
    ready
}

/// Calls Coco's resolved LLM backend (Subswap Pi DeepSeek pools with failover, or gateway)
/// with OpenAI-compatible SSE streaming and tool calling.
#[allow(clippy::too_many_arguments)]
pub fn call_coco_chat_tools_stream<F>(
    route: &CocoLlmRoute,
    messages: &[Value],
    tools: &[Value],
    max_tokens: u32,
    timeout_secs: u64,
    session_id: &str,
    cancel: Option<&Arc<AtomicBool>>,
    mut on_text_delta: F,
) -> Result<GatewayChatResult, String>
where
    F: FnMut(&str),
{
    match route {
        CocoLlmRoute::Gateway { cfg, model } => {
            match call_gateway_chat_tools_stream(
                cfg,
                model,
                messages,
                tools,
                max_tokens,
                timeout_secs,
                cancel,
                &mut on_text_delta,
            ) {
                Err(err)
                    if err.contains("HTTP 403")
                        && !cfg.model.trim().is_empty()
                        && !model.eq_ignore_ascii_case(cfg.model.trim()) =>
                {
                    call_gateway_chat_tools_stream(
                        cfg,
                        cfg.model.trim(),
                        messages,
                        tools,
                        max_tokens,
                        timeout_secs,
                        cancel,
                        &mut on_text_delta,
                    )
                }
                other => other,
            }
        }
        CocoLlmRoute::SubswapPi {
            primary,
            primary_model,
            fallback,
        } => {
            let accounts = discover_subswap_pi_accounts_cached();
            let candidates = ordered_subswap_candidates(
                &accounts,
                *primary,
                primary_model,
                fallback.as_ref().map(|(k, m)| (*k, m.as_str())),
            );
            if candidates.is_empty() {
                return Err("no Subswap Pi DeepSeek accounts found".to_string());
            }
            let session_header = format!("coco-{session_id}");
            let mut last_err = String::new();
            for (acc, model) in candidates {
                if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
                    return Err("canceled".to_string());
                }
                let secret = match fetch_subswap_secret(&acc.id) {
                    Ok(s) => s,
                    Err(e) => {
                        mark_subswap_account_cooldown(&acc.id);
                        last_err = e;
                        continue;
                    }
                };
                let temp_cfg = LlmGatewayConfig {
                    base_url: acc.base_url.clone(),
                    api_key: secret,
                    model: model.clone(),
                };
                let mut body = json!({
                    "model": model,
                    "messages": messages,
                    "temperature": 0.2,
                    "max_tokens": max_tokens,
                    "stream": true,
                    "stream_options": { "include_usage": true },
                });
                if !tools.is_empty() {
                    body["tools"] = Value::Array(tools.to_vec());
                    body["tool_choice"] = json!("auto");
                }
                let mut extra_headers: Vec<(&str, &str)> = vec![("User-Agent", SUBSWAP_USER_AGENT)];
                if acc.kind == SubswapPiKind::OpenCodeGo {
                    extra_headers.push(("x-opencode-session", &session_header));
                }
                let mut emitted_any = false;
                let res = post_chat_completions_stream_with_headers(
                    &temp_cfg,
                    &body,
                    &extra_headers,
                    timeout_secs,
                    cancel,
                    &mut |delta| {
                        emitted_any = true;
                        on_text_delta(delta);
                    },
                );
                match res {
                    Ok(mut ok) => {
                        if ok.model.as_deref().is_none_or(|m| m.trim().is_empty()) {
                            ok.model = Some(format!("{}/{}", acc.kind.provider_prefix(), model));
                        }
                        return Ok(ok);
                    }
                    Err(err) => {
                        if err == "canceled" {
                            return Err(err);
                        }
                        if !emitted_any && is_subswap_failover_error(&err) {
                            mark_subswap_account_cooldown(&acc.id);
                            last_err = err;
                            continue;
                        }
                        return Err(err);
                    }
                }
            }
            Err(if last_err.is_empty() {
                "all Subswap Pi DeepSeek candidates failed".to_string()
            } else {
                last_err
            })
        }
    }
}

/// Single-turn text completion using Coco's resolved LLM backend (Subswap Pi DeepSeek pools
/// or gateway), used by daemon proactive triage, sleep consolidation, and digest polishing.
pub fn call_coco_chat_with_budget(
    prompt: &str,
    max_tokens: u32,
    timeout_secs: u64,
) -> Result<String, String> {
    let route = resolve_coco_route(timeout_secs)
        .ok_or_else(|| "Coco LLM backend is not configured".to_string())?;
    match route {
        CocoLlmRoute::Gateway { cfg, model } => {
            let body = json!({
                "model": model,
                "messages": [{"role": "user", "content": prompt}],
                "temperature": 0,
                "max_tokens": max_tokens,
                "stream": false,
            });
            let res = post_chat_completions(&cfg, &body, timeout_secs)?;
            match res.content.map(|s| s.trim().to_string()) {
                Some(text) if !text.is_empty() => Ok(text),
                _ => Err("empty_content".to_string()),
            }
        }
        CocoLlmRoute::SubswapPi {
            primary,
            primary_model,
            fallback,
        } => {
            let accounts = discover_subswap_pi_accounts_cached();
            let candidates = ordered_subswap_candidates(
                &accounts,
                primary,
                &primary_model,
                fallback.as_ref().map(|(k, m)| (*k, m.as_str())),
            );
            if candidates.is_empty() {
                return Err("no Subswap Pi DeepSeek accounts found".to_string());
            }
            let mut last_err = String::new();
            for (acc, model) in candidates {
                let secret = match fetch_subswap_secret(&acc.id) {
                    Ok(s) => s,
                    Err(e) => {
                        mark_subswap_account_cooldown(&acc.id);
                        last_err = e;
                        continue;
                    }
                };
                let temp_cfg = LlmGatewayConfig {
                    base_url: acc.base_url.clone(),
                    api_key: secret,
                    model: model.clone(),
                };
                let body = json!({
                    "model": model,
                    "messages": [{"role": "user", "content": prompt}],
                    "temperature": 0,
                    "max_tokens": max_tokens,
                    "stream": false,
                });
                let mut extra_headers: Vec<(&str, &str)> = vec![("User-Agent", SUBSWAP_USER_AGENT)];
                if acc.kind == SubswapPiKind::OpenCodeGo {
                    extra_headers.push(("x-opencode-session", "coco-daemon"));
                }
                match post_chat_completions_with_headers(
                    &temp_cfg,
                    &body,
                    &extra_headers,
                    timeout_secs,
                ) {
                    Ok(res) => match res.content.map(|s| s.trim().to_string()) {
                        Some(text) if !text.is_empty() => return Ok(text),
                        _ => {
                            last_err = "empty_content".to_string();
                            continue;
                        }
                    },
                    Err(err) => {
                        if is_subswap_failover_error(&err) {
                            mark_subswap_account_cooldown(&acc.id);
                            last_err = err;
                            continue;
                        }
                        return Err(err);
                    }
                }
            }
            Err(if last_err.is_empty() {
                "all Subswap Pi DeepSeek candidates failed".to_string()
            } else {
                last_err
            })
        }
    }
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

/// Single-turn chat completion helper with explicit token & timeout budgets,
/// returning a descriptive error on HTTP, timeout, or empty-content failures.
pub fn call_gateway_chat_with_budget(
    cfg: &LlmGatewayConfig,
    prompt: &str,
    max_tokens: u32,
    timeout_secs: u64,
) -> Result<String, String> {
    let model = resolve_gateway_model_cached(cfg, timeout_secs);
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "temperature": 0,
        "max_tokens": max_tokens,
        "stream": false,
    });
    let res = post_chat_completions(cfg, &body, timeout_secs)?;
    match res.content.map(|s| s.trim().to_string()) {
        Some(text) if !text.is_empty() => Ok(text),
        _ => Err("empty_content".to_string()),
    }
}

/// Simple single-turn chat completion helper returning text content.
pub fn call_gateway_chat(
    cfg: &LlmGatewayConfig,
    prompt: &str,
    timeout_secs: u64,
) -> Option<String> {
    call_gateway_chat_with_budget(cfg, prompt, 2048, timeout_secs).ok()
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

/// Multi-turn chat completion with OpenAI-compatible SSE streaming, live text
/// delta callbacks, token usage reporting, and immediate cancel termination.
#[allow(clippy::too_many_arguments)]
pub fn call_gateway_chat_tools_stream<F>(
    cfg: &LlmGatewayConfig,
    model: &str,
    messages: &[Value],
    tools: &[Value],
    max_tokens: u32,
    timeout_secs: u64,
    cancel: Option<&Arc<AtomicBool>>,
    mut on_text_delta: F,
) -> Result<GatewayChatResult, String>
where
    F: FnMut(&str),
{
    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err("canceled".to_string());
    }
    let mut body = json!({
        "model": model,
        "messages": messages,
        "temperature": 0.2,
        "max_tokens": max_tokens,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools.to_vec());
        body["tool_choice"] = json!("auto");
    }
    post_chat_completions_stream(cfg, &body, timeout_secs, cancel, &mut on_text_delta)
}

const HTTP_STATUS_MARKER: &str = "__CORRAL_HTTP_STATUS__:";

#[cfg(unix)]
fn force_kill_pid(pid: u32) {
    if pid > 0 {
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

#[cfg(not(unix))]
fn force_kill_pid(_pid: u32) {}

fn post_chat_completions_stream<F>(
    cfg: &LlmGatewayConfig,
    body: &Value,
    timeout_secs: u64,
    cancel: Option<&Arc<AtomicBool>>,
    on_text_delta: &mut F,
) -> Result<GatewayChatResult, String>
where
    F: FnMut(&str),
{
    post_chat_completions_stream_with_headers(cfg, body, &[], timeout_secs, cancel, on_text_delta)
}

fn post_chat_completions_stream_with_headers<F>(
    cfg: &LlmGatewayConfig,
    body: &Value,
    extra_headers: &[(&str, &str)],
    timeout_secs: u64,
    cancel: Option<&Arc<AtomicBool>>,
    on_text_delta: &mut F,
) -> Result<GatewayChatResult, String>
where
    F: FnMut(&str),
{
    let body_str = serde_json::to_string(body).map_err(|e| e.to_string())?;
    let url = format!("{}/chat/completions", cfg.base_url);
    let mut child = Command::new("/usr/bin/curl")
        .args([
            "-sS",
            "--no-buffer",
            "--max-time",
            &timeout_secs.to_string(),
            "-K",
            "-",
            "-H",
            "Accept: text/event-stream, application/json",
            "-H",
            "Content-Type: application/json",
            "--write-out",
            &format!("\\n{HTTP_STATUS_MARKER}%{{http_code}}"),
            &url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("gateway curl spawn failed: {:?}", e.kind()))?;

    let child_pid = child.id();
    let done = Arc::new(AtomicBool::new(false));
    let watcher = cancel.map(|c| {
        let cancel_flag = Arc::clone(c);
        let done_flag = Arc::clone(&done);
        std::thread::spawn(move || {
            while !done_flag.load(Ordering::SeqCst) {
                if cancel_flag.load(Ordering::SeqCst) {
                    force_kill_pid(child_pid);
                    break;
                }
                std::thread::sleep(Duration::from_millis(35));
            }
        })
    });

    if let Some(mut stdin) = child.stdin.take() {
        let escaped_key = cfg.api_key.replace('\\', "\\\\").replace('"', "\\\"");
        let _ = writeln!(stdin, "header = \"Authorization: Bearer {escaped_key}\"");
        for (name, value) in extra_headers {
            let escaped_val = value.replace('\\', "\\\\").replace('"', "\\\"");
            let _ = writeln!(stdin, "header = \"{name}: {escaped_val}\"");
        }
        if let Ok(escaped_body) = serde_json::to_string(&body_str) {
            let _ = writeln!(stdin, "data = {escaped_body}");
        }
    }

    let mut acc = SseStreamAccumulator::default();
    if let Some(stdout) = child.stdout.take() {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
                break;
            }
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => acc.feed_line(&line, on_text_delta),
                Err(_) => break,
            }
        }
    }

    // Stop watcher BEFORE `child.wait()` so the OS cannot reap & reuse `child_pid`.
    done.store(true, Ordering::SeqCst);
    if let Some(handle) = watcher {
        let _ = handle.join();
    }
    let status = child
        .wait()
        .map_err(|e| format!("gateway curl wait failed: {:?}", e.kind()))?;

    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err("canceled".to_string());
    }
    acc.finish(status.success(), status.code())
}

#[derive(Default)]
struct SseToolCallBuilder {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Default)]
struct SseStreamAccumulator {
    saw_sse: bool,
    http_status: Option<u16>,
    model: Option<String>,
    finish_reason: Option<String>,
    usage: Option<GatewayTokenUsage>,
    content: String,
    reasoning_content: String,
    tool_calls: BTreeMap<usize, SseToolCallBuilder>,
    non_sse_lines: Vec<String>,
}

impl SseStreamAccumulator {
    fn feed_line<F>(&mut self, raw_line: &str, on_text_delta: &mut F)
    where
        F: FnMut(&str),
    {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if let Some(code_str) = line.strip_prefix(HTTP_STATUS_MARKER) {
            self.http_status = code_str.trim().parse::<u16>().ok();
            return;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') {
            return;
        }
        if let Some(payload) = trimmed.strip_prefix("data:") {
            self.saw_sse = true;
            let data = payload.trim();
            if data.is_empty() || data == "[DONE]" {
                return;
            }
            let Ok(chunk) = serde_json::from_str::<Value>(data) else {
                return;
            };
            if self.model.is_none() {
                self.model = chunk
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
            }
            if let Some(u) = parse_token_usage(chunk.get("usage")) {
                self.usage = Some(u);
            }
            if let Some(fr) = chunk
                .pointer("/choices/0/finish_reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                self.finish_reason = Some(fr.to_string());
            }
            if let Some(delta) = chunk.pointer("/choices/0/delta") {
                match delta.get("content") {
                    Some(Value::String(s)) if !s.is_empty() => {
                        self.content.push_str(s);
                        on_text_delta(s);
                    }
                    Some(Value::Array(arr)) => {
                        for seg in arr {
                            if let Some(txt) = seg
                                .as_str()
                                .or_else(|| seg.get("text").and_then(Value::as_str))
                            {
                                if !txt.is_empty() {
                                    self.content.push_str(txt);
                                    on_text_delta(txt);
                                }
                            }
                        }
                    }
                    _ => {}
                }
                match delta.get("reasoning_content") {
                    Some(Value::String(s)) if !s.is_empty() => {
                        self.reasoning_content.push_str(s);
                    }
                    Some(Value::Array(arr)) => {
                        for seg in arr {
                            if let Some(txt) = seg
                                .as_str()
                                .or_else(|| seg.get("text").and_then(Value::as_str))
                            {
                                if !txt.is_empty() {
                                    self.reasoning_content.push_str(txt);
                                }
                            }
                        }
                    }
                    _ => {}
                }
                if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                    for (pos, tc) in tcs.iter().enumerate() {
                        let idx = tc
                            .get("index")
                            .and_then(Value::as_u64)
                            .map(|v| v as usize)
                            .unwrap_or(pos);
                        let entry = self.tool_calls.entry(idx).or_default();
                        if let Some(id) = tc
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            entry.id = id.to_string();
                        }
                        if let Some(name) = tc
                            .pointer("/function/name")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            entry.name.push_str(name);
                        }
                        if let Some(args) =
                            tc.pointer("/function/arguments").and_then(Value::as_str)
                        {
                            entry.arguments.push_str(args);
                        }
                    }
                }
            }
            return;
        }
        if !trimmed.starts_with("event:") && !trimmed.starts_with("id:") {
            self.non_sse_lines.push(line.to_string());
        }
    }

    fn finish(self, curl_ok: bool, exit_code: Option<i32>) -> Result<GatewayChatResult, String> {
        if !curl_ok {
            return Err(format!("gateway curl exit: {exit_code:?}"));
        }
        let non_sse_body = self.non_sse_lines.join("\n");
        if let Some(status) = self.http_status {
            if !(200..300).contains(&status) {
                let err_msg = serde_json::from_str::<Value>(&non_sse_body)
                    .ok()
                    .and_then(|v| {
                        v.pointer("/error/message")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                    })
                    .unwrap_or_else(|| format!("HTTP {status}"));
                return Err(format!("gateway HTTP {status}: {err_msg}"));
            }
        }
        if self.saw_sse {
            let mut tool_calls = Vec::new();
            for (idx, tc) in self.tool_calls {
                let name = tc.name.trim();
                if name.is_empty() {
                    continue;
                }
                let id = if tc.id.trim().is_empty() {
                    format!("call_{idx}")
                } else {
                    tc.id
                };
                let arguments = if tc.arguments.trim().is_empty() {
                    "{}".to_string()
                } else {
                    tc.arguments
                };
                tool_calls.push(ToolCall {
                    id,
                    name: name.to_string(),
                    arguments,
                });
            }
            let content = if self.content.is_empty() {
                None
            } else {
                Some(self.content)
            };
            let reasoning_content = if self.reasoning_content.is_empty() {
                None
            } else {
                Some(self.reasoning_content)
            };
            return Ok(GatewayChatResult {
                content,
                reasoning_content,
                tool_calls,
                model: self.model,
                finish_reason: self.finish_reason,
                usage: self.usage,
            });
        }
        parse_chat_completion_json(&non_sse_body)
    }
}

fn parse_token_usage(raw: Option<&Value>) -> Option<GatewayTokenUsage> {
    let obj = raw?.as_object()?;
    let prompt_tokens = obj
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let completion_tokens = obj
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_tokens = obj
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(prompt_tokens.saturating_add(completion_tokens));
    if prompt_tokens == 0 && completion_tokens == 0 && total_tokens == 0 {
        return None;
    }
    Some(GatewayTokenUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
    })
}

fn post_chat_completions(
    cfg: &LlmGatewayConfig,
    body: &Value,
    timeout_secs: u64,
) -> Result<GatewayChatResult, String> {
    post_chat_completions_with_headers(cfg, body, &[], timeout_secs)
}

fn post_chat_completions_with_headers(
    cfg: &LlmGatewayConfig,
    body: &Value,
    extra_headers: &[(&str, &str)],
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
        for (name, value) in extra_headers {
            let escaped_val = value.replace('\\', "\\\\").replace('"', "\\\"");
            writeln!(stdin, "header = \"{name}: {escaped_val}\"").map_err(|e| e.to_string())?;
        }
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
    let reasoning_content = match msg.get("reasoning_content") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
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
    let finish_reason = resp
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let usage = parse_token_usage(resp.get("usage"));
    Ok(GatewayChatResult {
        content,
        reasoning_content,
        tool_calls,
        model,
        finish_reason,
        usage,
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
        assert_eq!(
            cfg.resolve_coco_model_with_settings(None, 1),
            "openrouter-chat"
        );
        assert_eq!(
            cfg.resolve_coco_model_with_settings(
                Some("subswap-opencode-go/deepseek-v4.1-flash"),
                1
            ),
            "subswap-opencode-go/deepseek-v4.1-flash"
        );
    }

    #[test]
    fn sse_accumulator_parses_streamed_text_tool_calls_and_usage() {
        let lines = [
            r#"data: {"model":"chat-fast","choices":[{"index":0,"delta":{"role":"assistant","content":"好的，"}}]}"#,
            r#"data: {"model":"chat-fast","choices":[{"index":0,"delta":{"content":"马上查。"}}]}"#,
            r#"data: {"model":"chat-fast","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"tc_1","type":"function","function":{"name":"search_memory","arguments":"{\"query\":"}}]}}]}"#,
            r#"data: {"model":"chat-fast","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"Max\"}"}}]}}]}"#,
            r#"data: {"model":"chat-fast","choices":[],"usage":{"prompt_tokens":120,"completion_tokens":28,"total_tokens":148}}"#,
            "data: [DONE]",
            "__CORRAL_HTTP_STATUS__:200",
        ];
        let mut acc = SseStreamAccumulator::default();
        let mut deltas = Vec::new();
        for ln in lines {
            acc.feed_line(ln, &mut |d| deltas.push(d.to_string()));
        }
        let res = acc.finish(true, Some(0)).unwrap();
        assert_eq!(deltas, vec!["好的，", "马上查。"]);
        assert_eq!(res.content.as_deref(), Some("好的，马上查。"));
        assert_eq!(res.model.as_deref(), Some("chat-fast"));
        assert_eq!(res.tool_calls.len(), 1);
        assert_eq!(res.tool_calls[0].id, "tc_1");
        assert_eq!(res.tool_calls[0].name, "search_memory");
        assert_eq!(res.tool_calls[0].arguments, r#"{"query":"Max"}"#);
        let u = res.usage.unwrap();
        assert_eq!(u.prompt_tokens, 120);
        assert_eq!(u.completion_tokens, 28);
        assert_eq!(u.total_tokens, 148);
    }

    #[test]
    fn sse_accumulator_surfaces_http_403_errors_for_fallback() {
        let lines = [
            r#"{"error":{"message":"model not allowed for key"}}"#,
            "__CORRAL_HTTP_STATUS__:403",
        ];
        let mut acc = SseStreamAccumulator::default();
        for ln in lines {
            acc.feed_line(ln, &mut |_| {});
        }
        let err = acc.finish(true, Some(0)).unwrap_err();
        assert!(err.contains("HTTP 403"), "unexpected err: {err}");
        assert!(err.contains("model not allowed"));
    }

    #[test]
    fn sse_and_json_preserve_reasoning_content_for_deepseek_tool_loops() {
        let sse_lines = [
            r#"data: {"model":"deepseek-v4.1-flash","choices":[{"index":0,"delta":{"reasoning_content":"Think step 1. "}}]}"#,
            r#"data: {"model":"deepseek-v4.1-flash","choices":[{"index":0,"delta":{"reasoning_content":"Call tool."}}]}"#,
            r#"data: {"model":"deepseek-v4.1-flash","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"list_matters","arguments":"{}"}}]}}]}"#,
            "data: [DONE]",
            "__CORRAL_HTTP_STATUS__:200",
        ];
        let mut acc = SseStreamAccumulator::default();
        for ln in sse_lines {
            acc.feed_line(ln, &mut |_| {});
        }
        let res = acc.finish(true, Some(0)).unwrap();
        assert_eq!(
            res.reasoning_content.as_deref(),
            Some("Think step 1. Call tool.")
        );
        assert_eq!(res.tool_calls.len(), 1);

        let raw = r#"{
            "model": "deepseek-v4-1-flash",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "OK",
                    "reasoning_content": "Quick check."
                }
            }]
        }"#;
        let parsed = parse_chat_completion_json(raw).unwrap();
        assert_eq!(parsed.reasoning_content.as_deref(), Some("Quick check."));
        assert_eq!(parsed.content.as_deref(), Some("OK"));
    }

    #[test]
    fn parse_subswap_pi_accounts_orders_healthy_lowest_usage_and_normalizes_urls() {
        let status = r#"{
            "accounts": [
                {
                    "id": "pi-exhausted",
                    "provider": "pi",
                    "channel": "opencode-go",
                    "endpoint": "https://opencode.ai/inference/go",
                    "quotas": [{"window": "five_hour", "used": 100, "limit": 100, "status": "exhausted", "reset_at": "2099-01-01T00:00:00Z"}]
                },
                {
                    "id": "pi-busier",
                    "provider": "pi",
                    "channel": "opencode-go",
                    "endpoint": "https://opencode.ai/inference/go",
                    "quotas": [{"window": "seven_day", "used": 27, "limit": 100, "status": "ok"}]
                },
                {
                    "id": "pi-fresh",
                    "provider": "pi",
                    "channel": "opencode-go",
                    "endpoint": "https://opencode.ai/inference/go",
                    "quotas": [{"window": "seven_day", "used": 0, "limit": 100, "status": "ok"}]
                },
                {
                    "id": "pi-volc",
                    "provider": "pi",
                    "channel": "volcengine:https://ark.cn-beijing.volces.com/api/coding#kimi-k3.1-pro",
                    "endpoint": "https://ark.cn-beijing.volces.com/api/coding",
                    "quotas": [{"window": "month", "used": 42, "limit": 100, "status": "ok"}]
                },
                {
                    "id": "codex-ignore",
                    "provider": "codex",
                    "channel": "codex",
                    "quotas": []
                }
            ]
        }"#;
        let accounts = parse_subswap_pi_accounts(status, 1_798_000_000_000);
        let ids: Vec<&str> = accounts.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["pi-fresh", "pi-busier", "pi-volc", "pi-exhausted"]
        );
        assert_eq!(
            accounts[0].base_url,
            "https://opencode.ai/inference/go/openai/v1"
        );
        assert_eq!(
            accounts[2].base_url,
            "https://ark.cn-beijing.volces.com/api/coding/v3"
        );
        assert!(accounts[3].exhausted);

        let ordered = ordered_subswap_candidates(
            &accounts,
            SubswapPiKind::OpenCodeGo,
            "deepseek-v4.1-flash",
            Some((SubswapPiKind::Volcengine, "deepseek-v4-1-flash")),
        );
        let ordered_ids: Vec<(&str, &str)> = ordered
            .iter()
            .map(|(a, m)| (a.id.as_str(), m.as_str()))
            .collect();
        assert_eq!(
            ordered_ids,
            vec![
                ("pi-fresh", "deepseek-v4.1-flash"),
                ("pi-busier", "deepseek-v4.1-flash"),
                ("pi-exhausted", "deepseek-v4.1-flash"),
                ("pi-volc", "deepseek-v4-1-flash"),
            ]
        );
    }

    #[test]
    fn build_subswap_pi_route_sets_companion_failover_and_strips_thinking_suffix() {
        let route = build_subswap_pi_route("subswap-opencode-go/deepseek-v4.1-flash:max");
        assert_eq!(
            route.display_model(),
            "subswap-opencode-go/deepseek-v4.1-flash"
        );
        assert_eq!(
            route,
            CocoLlmRoute::SubswapPi {
                primary: SubswapPiKind::OpenCodeGo,
                primary_model: "deepseek-v4.1-flash".to_string(),
                fallback: Some((SubswapPiKind::Volcengine, "deepseek-v4-1-flash".to_string(),)),
            }
        );

        let volc = build_subswap_pi_route("subswap-volcengine/deepseek-v4-1-flash-economy");
        assert_eq!(
            volc.display_model(),
            "subswap-volcengine/deepseek-v4-1-flash-economy"
        );
    }
}
