//! Read-only Subswap quota snapshot loader, SWR disk cache, and presentation helpers.
//!
//! Strictly decoupled from plugin internals: `corral-tui` probes `quotas.` namespace
//! availability via `corral_core::plugins`, invokes the resolved plugin entrypoint
//! (`corral-subswap quotas --json [--refresh]`) on a background blocking thread, and
//! mirrors `SubswapQuotaCore` ordering/remaining-percentage semantics.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

fn default_schema_version() -> u32 {
    1
}

fn default_stale_after_ms() -> u64 {
    300_000
}

fn default_warn_pct() -> f64 {
    90.0
}

fn default_exhausted_pct() -> f64 {
    100.0
}

fn default_threshold() -> f64 {
    0.99
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AutoSwapStatus {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_threshold")]
    pub threshold: f64,
}

impl Default for AutoSwapStatus {
    fn default() -> Self {
        Self {
            enabled: false,
            threshold: default_threshold(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaSeverity {
    Ok,
    Warn,
    Exhausted,
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    #[serde(default, deserialize_with = "null_as_default")]
    pub provider: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub account_id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub window: String,
    #[serde(default)]
    pub used: f64,
    #[serde(default)]
    pub limit: f64,
    #[serde(default)]
    pub reset_at: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub status: String,
    #[serde(default)]
    pub note: Option<String>,
}

impl QuotaWindow {
    pub fn used_fraction(&self) -> Option<f64> {
        if self.limit <= 0.0 || !self.used.is_finite() || !self.limit.is_finite() {
            return None;
        }
        Some((self.used / self.limit).clamp(0.0, 1.0))
    }

    /// Remaining fraction (`0.0..=1.0`), matching `SubswapQuotaCore.remainingFraction`.
    pub fn remaining_fraction(&self) -> Option<f64> {
        if self.status == "unknown" || self.window == "reset_credits" {
            return None;
        }
        self.used_fraction().map(|u| (1.0 - u).clamp(0.0, 1.0))
    }

    pub fn remaining_pct(&self) -> Option<u8> {
        self.remaining_fraction()
            .map(|f| (f * 100.0).round().clamp(0.0, 100.0) as u8)
    }

    pub fn severity(&self, warn_pct: f64, exhausted_pct: f64) -> QuotaSeverity {
        if self.status == "unknown" || self.window == "reset_credits" {
            return QuotaSeverity::Unknown;
        }
        if self.status == "exhausted" {
            return QuotaSeverity::Exhausted;
        }
        if let Some(u) = self.used_fraction() {
            let pct = u * 100.0;
            if pct >= exhausted_pct {
                return QuotaSeverity::Exhausted;
            }
            if self.status == "warn" || pct >= warn_pct {
                return QuotaSeverity::Warn;
            }
            return QuotaSeverity::Ok;
        }
        match self.status.as_str() {
            "warn" => QuotaSeverity::Warn,
            "ok" => QuotaSeverity::Ok,
            _ => QuotaSeverity::Unknown,
        }
    }

    pub fn reset_datetime(&self) -> Option<DateTime<Utc>> {
        let raw = self.reset_at.as_deref()?.trim();
        if raw.is_empty() {
            return None;
        }
        DateTime::parse_from_rfc3339(raw)
            .ok()
            .map(|dt| dt.with_timezone(&Utc))
    }

    pub fn is_reset_due(&self, now: DateTime<Utc>) -> bool {
        self.reset_datetime().is_some_and(|dt| dt <= now)
    }

    pub fn format_reset_countdown(&self, now: DateTime<Utc>) -> Option<String> {
        let dt = self.reset_datetime()?;
        let secs = (dt - now).num_seconds();
        if secs <= 0 {
            return None;
        }
        if secs < 60 {
            return Some("↻ <1m".to_string());
        }
        if secs >= 86_400 {
            let days = secs / 86_400;
            let hours = (secs % 86_400) / 3_600;
            if hours > 0 {
                return Some(format!("↻ {days}d {hours}h"));
            }
            return Some(format!("↻ {days}d"));
        }
        let hours = secs / 3_600;
        let mins = (secs % 3_600) / 60;
        if hours > 0 && mins > 0 {
            Some(format!("↻ {hours}h {mins}m"))
        } else if hours > 0 {
            Some(format!("↻ {hours}h"))
        } else {
            Some(format!("↻ {mins}m"))
        }
    }

    fn note_pool_name(&self) -> Option<String> {
        let raw = self.note.as_deref()?.trim();
        let (group, _) = raw.split_once(" · ")?;
        let trimmed = group.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    pub fn pool_key(&self) -> Option<String> {
        if self.window == "reset_credits" {
            return None;
        }
        if let Some((pool, _)) = pool_components(&self.window) {
            return Some(pool);
        }
        self.note_pool_name().map(|n| n.to_lowercase())
    }

    pub fn pool_display_name(&self) -> Option<String> {
        if self.window == "reset_credits" {
            return None;
        }
        if let Some(name) = self.note_pool_name() {
            return Some(name);
        }
        let (pool, _) = pool_components(&self.window)?;
        Some(capitalize_ascii(&pool))
    }

    pub fn short_window_label(&self) -> String {
        let token = pool_components(&self.window)
            .map(|(_, t)| t)
            .unwrap_or_else(|| self.window.clone());
        short_label_for_token(&token)
    }

    pub fn sort_key(&self) -> (u8, u64) {
        if let Some(secs) = duration_seconds(&self.window)
            .or_else(|| pool_components(&self.window).and_then(|(_, t)| duration_seconds(&t)))
        {
            (0, secs)
        } else {
            (1, 0)
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AccountQuota {
    #[serde(default, deserialize_with = "null_as_default")]
    pub id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub provider: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub provider_display_name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub display_label: String,
    #[serde(default)]
    pub active: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    pub billing: String,
    #[serde(default)]
    pub manual_only: bool,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub fetch_state: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub cached_at: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub quotas: Vec<QuotaWindow>,
}

impl AccountQuota {
    pub fn label(&self) -> &str {
        if !self.display_label.trim().is_empty() {
            self.display_label.trim()
        } else {
            self.id.trim()
        }
    }

    pub fn is_metered(&self) -> bool {
        self.billing.eq_ignore_ascii_case("metered")
    }

    pub fn is_failed(&self) -> bool {
        self.fetch_state.eq_ignore_ascii_case("failed")
    }

    pub fn cached_datetime(&self) -> Option<DateTime<Utc>> {
        let raw = self.cached_at.as_deref()?.trim();
        if raw.is_empty() {
            return None;
        }
        DateTime::parse_from_rfc3339(raw)
            .ok()
            .map(|dt| dt.with_timezone(&Utc))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SubswapSnapshot {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub generated_at: Option<String>,
    #[serde(default)]
    pub daemon_running: bool,
    #[serde(default = "default_stale_after_ms")]
    pub stale_after_ms: u64,
    #[serde(default)]
    pub auto_swap: AutoSwapStatus,
    #[serde(default = "default_warn_pct")]
    pub warn_pct: f64,
    #[serde(default = "default_exhausted_pct")]
    pub exhausted_pct: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub provider_order: Vec<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub accounts: Vec<AccountQuota>,
}

impl SubswapSnapshot {
    pub fn visible_providers(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut ordered = Vec::new();
        for prov in self
            .provider_order
            .iter()
            .chain(self.accounts.iter().map(|a| &a.provider))
        {
            if !seen.insert(prov.clone()) {
                continue;
            }
            if self.accounts.iter().any(|a| a.provider == *prov) {
                ordered.push(prov.clone());
            }
        }
        ordered
    }

    /// Returns accounts for `provider` ordered active-first then label-ascending,
    /// with each account's windows sorted by duration and expired reset windows pruned.
    pub fn accounts_for_provider(&self, provider: &str, now: DateTime<Utc>) -> Vec<AccountQuota> {
        let mut list: Vec<AccountQuota> = self
            .accounts
            .iter()
            .filter(|a| a.provider == provider)
            .cloned()
            .map(|mut acct| {
                acct.quotas.retain(|q| !q.is_reset_due(now));
                let mut indexed: Vec<(usize, QuotaWindow)> =
                    acct.quotas.into_iter().enumerate().collect();
                indexed.sort_by_key(|(idx, q)| (q.sort_key(), *idx));
                acct.quotas = indexed.into_iter().map(|(_, q)| q).collect();
                acct
            })
            .collect();
        list.sort_by(|a, b| {
            b.active
                .cmp(&a.active)
                .then_with(|| a.label().to_lowercase().cmp(&b.label().to_lowercase()))
        });
        list
    }

    pub fn latest_updated_at(&self) -> Option<DateTime<Utc>> {
        if let Some(max_cached) = self
            .accounts
            .iter()
            .filter_map(AccountQuota::cached_datetime)
            .max()
        {
            return Some(max_cached);
        }
        let raw = self.generated_at.as_deref()?.trim();
        DateTime::parse_from_rfc3339(raw)
            .ok()
            .map(|dt| dt.with_timezone(&Utc))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum QuotaFetchResult {
    Ready(SubswapSnapshot),
    Unavailable { reason: String, message: String },
}

pub const SUBSWAP_INSTALL_CMD: &str = "brew install x0c/tap/subswap";

pub fn provider_display_name(provider: &str, fallback: &str) -> String {
    match provider.to_ascii_lowercase().as_str() {
        "antigravity" => "Antigravity".to_string(),
        "claude" => "Claude".to_string(),
        "codex" => "Codex".to_string(),
        "opencode" => "OpenCode".to_string(),
        "cursor" => "Cursor".to_string(),
        "pi" => "Pi".to_string(),
        _ => {
            let trimmed = fallback.trim();
            if !trimmed.is_empty() {
                trimmed
                    .split(" / ")
                    .next()
                    .unwrap_or(trimmed)
                    .trim()
                    .to_string()
            } else {
                capitalize_ascii(provider)
            }
        }
    }
}

fn capitalize_ascii(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn duration_seconds(window: &str) -> Option<u64> {
    match window {
        "five_hour" => Some(18_000),
        "seven_day" => Some(604_800),
        "month" => Some(2_592_000),
        _ => parse_duration_token(window),
    }
}

fn parse_duration_token(token: &str) -> Option<u64> {
    let unit = token.chars().last()?;
    let num_str = &token[..token.len().checked_sub(unit.len_utf8())?];
    let val: u64 = num_str.parse().ok()?;
    if val == 0 {
        return None;
    }
    let mult = match unit {
        'd' => 86_400,
        'h' => 3_600,
        'm' => 60,
        's' => 1,
        _ => return None,
    };
    val.checked_mul(mult)
}

fn pool_components(window: &str) -> Option<(String, String)> {
    if duration_seconds(window).is_some() {
        return None;
    }
    for known_suffix in ["five_hour", "seven_day", "month"] {
        let suffix = format!("_{known_suffix}");
        if let Some(prefix) = window.strip_suffix(&suffix) {
            if !prefix.is_empty() {
                return Some((prefix.to_ascii_lowercase(), known_suffix.to_string()));
            }
        }
    }
    let (prefix, token) = window.rsplit_once('_')?;
    if prefix.is_empty() || duration_seconds(token).is_none() {
        return None;
    }
    Some((prefix.to_ascii_lowercase(), token.to_string()))
}

fn short_label_for_token(token: &str) -> String {
    match token {
        "five_hour" => "5h".to_string(),
        "seven_day" => "7d".to_string(),
        "month" => "30d".to_string(),
        "reset_credits" => "credits".to_string(),
        other => other.to_string(),
    }
}

/// Checks whether an enabled plugin provides the `quotas.` RPC namespace (e.g., `subswap`).
pub fn is_quotas_available() -> bool {
    corral_core::plugins::resolve_remote_namespace_plugin("quotas.").is_some()
}

fn cached_quotas_path() -> PathBuf {
    corral_core::paths::cache_dir().join("subswap-tui-snapshot.json")
}

/// Loads the last persisted `SubswapSnapshot` for instant frame-0 SWR hydration.
pub fn load_cached_quotas() -> Option<SubswapSnapshot> {
    let bytes = std::fs::read(cached_quotas_path()).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Atomically persists the latest `SubswapSnapshot` for frame-0 hydration on next open.
pub fn save_cached_quotas(snapshot: &SubswapSnapshot) {
    let path = cached_quotas_path();
    let Some(dir) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(snapshot) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Invokes the enabled `quotas.` plugin entrypoint (`corral-subswap quotas --json [--refresh]`)
/// and parses the envelope into a typed `QuotaFetchResult`.
pub fn fetch_quotas_snapshot(refresh: bool) -> QuotaFetchResult {
    let root = corral_core::paths::plugins_dir();
    let Some((_name, entry)) =
        corral_core::plugins::resolve_remote_namespace_plugin_in(&root, "quotas.snapshot")
    else {
        return QuotaFetchResult::Unavailable {
            reason: "plugin_disabled".to_string(),
            message: "Subswap plugin is not installed or enabled.".to_string(),
        };
    };

    if entry.entrypoint.is_empty() || !Path::new(&entry.entrypoint).is_file() {
        return QuotaFetchResult::Unavailable {
            reason: "plugin_disabled".to_string(),
            message: "Subswap plugin entrypoint is missing.".to_string(),
        };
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
            return QuotaFetchResult::Unavailable {
                reason: "error".to_string(),
                message: format!("Failed to invoke subswap plugin: {err}"),
            };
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
            return QuotaFetchResult::Unavailable {
                reason: "error".to_string(),
                message: detail,
            };
        }
    };

    if parsed.get("ok").and_then(Value::as_bool) == Some(true) {
        let data = parsed.get("data").cloned().unwrap_or(Value::Null);
        match serde_json::from_value::<SubswapSnapshot>(data) {
            Ok(snapshot) => {
                save_cached_quotas(&snapshot);
                return QuotaFetchResult::Ready(snapshot);
            }
            Err(err) => {
                return QuotaFetchResult::Unavailable {
                    reason: "error".to_string(),
                    message: format!("Failed to parse subswap snapshot: {err}"),
                };
            }
        }
    }

    let reason = parsed
        .pointer("/error/code")
        .and_then(Value::as_str)
        .unwrap_or("error")
        .to_string();
    let message = parsed
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("Subswap quota snapshot unavailable.")
        .to_string();
    QuotaFetchResult::Unavailable { reason, message }
}

/// Synthetic privacy-safe Subswap snapshot for `--demo` mode and deterministic tests.
pub fn demo_quotas_snapshot() -> SubswapSnapshot {
    let now = Utc::now();
    let in_4h = (now + chrono::Duration::minutes(252)).to_rfc3339();
    let in_5d = (now + chrono::Duration::hours(138)).to_rfc3339();
    let in_2h = (now + chrono::Duration::minutes(115)).to_rfc3339();
    let in_12d = (now + chrono::Duration::days(12)).to_rfc3339();
    let cached = (now - chrono::Duration::seconds(25)).to_rfc3339();

    SubswapSnapshot {
        schema_version: 1,
        generated_at: Some(cached.clone()),
        daemon_running: true,
        stale_after_ms: 300_000,
        auto_swap: AutoSwapStatus {
            enabled: true,
            threshold: 0.99,
        },
        warn_pct: 90.0,
        exhausted_pct: 100.0,
        provider_order: vec![
            "antigravity".into(),
            "claude".into(),
            "codex".into(),
            "opencode".into(),
        ],
        accounts: vec![
            AccountQuota {
                id: "dev@example.com".into(),
                provider: "antigravity".into(),
                provider_display_name: "Antigravity / Gemini".into(),
                display_label: "dev@example.com".into(),
                active: true,
                billing: "flat".into(),
                manual_only: false,
                endpoint: None,
                model: None,
                fetch_state: "ready".into(),
                error: None,
                cached_at: Some(cached.clone()),
                quotas: vec![
                    QuotaWindow {
                        provider: "antigravity".into(),
                        account_id: "dev@example.com".into(),
                        window: "gemini_5h".into(),
                        used: 7.0,
                        limit: 100.0,
                        reset_at: Some(in_4h.clone()),
                        status: "ok".into(),
                        note: Some("Gemini · Five Hour Limit Remaining".into()),
                    },
                    QuotaWindow {
                        provider: "antigravity".into(),
                        account_id: "dev@example.com".into(),
                        window: "gemini_7d".into(),
                        used: 57.0,
                        limit: 100.0,
                        reset_at: Some(in_5d.clone()),
                        status: "ok".into(),
                        note: Some("Gemini · Weekly Limit Remaining".into()),
                    },
                    QuotaWindow {
                        provider: "antigravity".into(),
                        account_id: "dev@example.com".into(),
                        window: "claude_5h".into(),
                        used: 0.0,
                        limit: 100.0,
                        reset_at: None,
                        status: "ok".into(),
                        note: Some("Claude/GPT · Five Hour Limit Remaining".into()),
                    },
                    QuotaWindow {
                        provider: "antigravity".into(),
                        account_id: "dev@example.com".into(),
                        window: "claude_7d".into(),
                        used: 96.0,
                        limit: 100.0,
                        reset_at: Some(in_5d.clone()),
                        status: "warn".into(),
                        note: Some("Claude/GPT · Weekly Limit Remaining".into()),
                    },
                ],
            },
            AccountQuota {
                id: "deepseek".into(),
                provider: "claude".into(),
                provider_display_name: "Claude / Anthropic".into(),
                display_label: "DeepSeek".into(),
                active: true,
                billing: "metered".into(),
                manual_only: true,
                endpoint: None,
                model: Some("deepseek-flash[1m]".into()),
                fetch_state: "stale".into(),
                error: None,
                cached_at: Some(cached.clone()),
                quotas: Vec::new(),
            },
            AccountQuota {
                id: "primary@example.com".into(),
                provider: "codex".into(),
                provider_display_name: "Codex / ChatGPT".into(),
                display_label: "primary@example.com".into(),
                active: true,
                billing: "flat".into(),
                manual_only: false,
                endpoint: None,
                model: None,
                fetch_state: "ready".into(),
                error: None,
                cached_at: Some(cached.clone()),
                quotas: vec![
                    QuotaWindow {
                        provider: "codex".into(),
                        account_id: "primary@example.com".into(),
                        window: "five_hour".into(),
                        used: 3.0,
                        limit: 100.0,
                        reset_at: Some(in_4h),
                        status: "ok".into(),
                        note: None,
                    },
                    QuotaWindow {
                        provider: "codex".into(),
                        account_id: "primary@example.com".into(),
                        window: "seven_day".into(),
                        used: 64.0,
                        limit: 100.0,
                        reset_at: Some(in_5d.clone()),
                        status: "ok".into(),
                        note: None,
                    },
                ],
            },
            AccountQuota {
                id: "backup@example.com".into(),
                provider: "codex".into(),
                provider_display_name: "Codex / ChatGPT".into(),
                display_label: "backup@example.com".into(),
                active: false,
                billing: "flat".into(),
                manual_only: false,
                endpoint: None,
                model: None,
                fetch_state: "ready".into(),
                error: None,
                cached_at: Some(cached.clone()),
                quotas: vec![
                    QuotaWindow {
                        provider: "codex".into(),
                        account_id: "backup@example.com".into(),
                        window: "five_hour".into(),
                        used: 100.0,
                        limit: 100.0,
                        reset_at: Some(in_2h),
                        status: "exhausted".into(),
                        note: None,
                    },
                    QuotaWindow {
                        provider: "codex".into(),
                        account_id: "backup@example.com".into(),
                        window: "seven_day".into(),
                        used: 91.0,
                        limit: 100.0,
                        reset_at: Some(in_5d),
                        status: "warn".into(),
                        note: None,
                    },
                ],
            },
            AccountQuota {
                id: "team@example.com".into(),
                provider: "opencode".into(),
                provider_display_name: "OpenCode".into(),
                display_label: "team@example.com".into(),
                active: true,
                billing: "flat".into(),
                manual_only: false,
                endpoint: None,
                model: None,
                fetch_state: "ready".into(),
                error: None,
                cached_at: Some(cached),
                quotas: vec![
                    QuotaWindow {
                        provider: "opencode".into(),
                        account_id: "team@example.com".into(),
                        window: "five_hour".into(),
                        used: 0.0,
                        limit: 100.0,
                        reset_at: None,
                        status: "ok".into(),
                        note: None,
                    },
                    QuotaWindow {
                        provider: "opencode".into(),
                        account_id: "team@example.com".into(),
                        window: "month".into(),
                        used: 100.0,
                        limit: 100.0,
                        reset_at: Some(in_12d),
                        status: "exhausted".into(),
                        note: None,
                    },
                ],
            },
        ],
    }
}
