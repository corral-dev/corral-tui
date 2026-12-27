//! User-defined custom runtimes (`~/.config/corral/custom-runtimes.json`).
//!
//! A custom runtime binds a short user-chosen ID to one of Corral's 6 active built-in
//! runtimes plus a pinned `model`, optional `effort`, and optional `extra_args`.
//! Custom runtimes expand strictly at launch/create/handoff time: spawned sessions,
//! tmux names, history scanning, and `session_ref` always stay on `base_runtime`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::direct_launch::{canonical_direct_runtime, DIRECT_LAUNCH_SUBCOMMANDS};

const SCHEMA_VERSION: u32 = 1;

/// Built-in runtime names, aliases, and special identities reserved from custom runtime IDs.
const RESERVED_RUNTIME_IDS: &[&str] = &[
    "claude",
    "claude-code",
    "codex",
    "opencode",
    "cursor",
    "cursor-agent",
    "agent",
    "pi",
    "agy",
    "antigravity",
    "kimi",
    "shell",
    "coco",
];

/// Built-in top-level CLI subcommands reserved from custom runtime IDs.
const RESERVED_CLI_SUBCOMMANDS: &[&str] = &[
    "version",
    "doctor",
    "scan",
    "peers",
    "list",
    "recall",
    "search",
    "show",
    "share",
    "export",
    "context",
    "describe",
    "diagnose",
    "run",
    "runs",
    "send",
    "a2a",
    "plugin",
    "memory",
    "coco",
    "flex",
    "internal",
    "control",
    "daemon",
    "gateway",
    "worker",
    "reclaim",
    "remote",
    "plan",
    "cache",
    "shim",
    "skills",
    "remote-status",
    "remote-pair",
    "serve",
    "tui",
    "login",
    "logout",
    "whoami",
    "handoff",
    "update",
    "models",
    "runtime",
    "runtimes",
    "help",
];

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

fn default_enabled() -> bool {
    true
}

/// Persisted custom runtime preset.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CustomRuntime {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub base_runtime: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

impl CustomRuntime {
    pub fn display_name(&self) -> String {
        self.name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.id)
            .to_string()
    }
}

/// Custom runtime enriched with whether its `base_runtime` is locally installed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EffectiveCustomRuntime {
    #[serde(flatten)]
    pub runtime: CustomRuntime,
    pub available: bool,
}

/// Target resolved by `resolve_runtime_target`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRuntimeTarget {
    pub requested_id: String,
    pub base_runtime: String,
    pub custom: Option<CustomRuntime>,
}

/// Fully expanded launch plan produced by `plan_runtime_create`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedRuntimeCreate {
    pub requested_id: String,
    pub base_runtime: String,
    pub custom_runtime: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub argv: Vec<String>,
}

/// Typed conflict error returned when `upsert_custom_runtime(..., allow_overwrite = false)`
/// encounters an existing ID.
#[derive(Debug)]
pub struct CustomRuntimeConflictError {
    pub id: String,
}

impl std::fmt::Display for CustomRuntimeConflictError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "custom runtime '{}' already exists (use --force or `corral runtime set` to overwrite)",
            self.id
        )
    }
}

impl std::error::Error for CustomRuntimeConflictError {}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CustomRuntimesFile {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
    #[serde(default)]
    runtimes: Vec<CustomRuntime>,
}

impl Default for CustomRuntimesFile {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            runtimes: Vec::new(),
        }
    }
}

/// Default config path: `$XDG_CONFIG_HOME/corral/custom-runtimes.json` or `~/.config/corral/custom-runtimes.json`.
pub fn default_config_path() -> PathBuf {
    crate::paths::config_dir().join("custom-runtimes.json")
}

fn normalize_id(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

fn is_valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

fn has_control_char(s: &str) -> bool {
    s.chars().any(|c| c.is_control())
}

pub fn validate_custom_runtime(rt: &CustomRuntime, check_plugins: bool) -> Result<CustomRuntime> {
    let id = normalize_id(&rt.id);
    if !is_valid_id(&id) {
        bail!(
            "invalid custom runtime id '{}'; use 1-32 lowercase ASCII chars matching ^[a-z0-9][a-z0-9_-]{{0,31}}$",
            rt.id.trim()
        );
    }
    if RESERVED_RUNTIME_IDS.contains(&id.as_str()) {
        bail!("custom runtime id '{id}' is reserved for a built-in runtime");
    }
    if RESERVED_CLI_SUBCOMMANDS.contains(&id.as_str()) {
        bail!("custom runtime id '{id}' conflicts with a built-in CLI command");
    }
    if check_plugins && crate::plugins::resolve_command_plugin(&id).is_some() {
        bail!("custom runtime id '{id}' conflicts with an installed plugin command");
    }

    let Some(base_runtime) = canonical_direct_runtime(&rt.base_runtime) else {
        bail!(
            "unsupported base_runtime '{}'; allowed active runtimes: {}",
            rt.base_runtime.trim(),
            DIRECT_LAUNCH_SUBCOMMANDS.join(", ")
        );
    };

    let model = rt.model.trim().to_string();
    if model.is_empty() {
        bail!("model must not be empty");
    }
    if model.starts_with('-') || has_control_char(&model) {
        bail!("invalid model '{model}'; must not start with '-' or contain control characters");
    }

    let effort = match rt
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => {
            if raw.starts_with('-') || raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
                bail!("invalid effort '{raw}'; must not start with '-' or contain whitespace");
            }
            Some(raw.to_string())
        }
        None => None,
    };

    let name = rt
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(ref n) = name {
        if has_control_char(n) {
            bail!("display name must not contain control characters");
        }
    }

    let mut extra_args = Vec::with_capacity(rt.extra_args.len());
    for arg in &rt.extra_args {
        if arg.is_empty() || arg.contains('\0') {
            bail!("extra_args entries must be non-empty and must not contain NUL bytes");
        }
        extra_args.push(arg.clone());
    }

    Ok(CustomRuntime {
        id,
        name,
        base_runtime: base_runtime.to_string(),
        model,
        effort,
        extra_args,
        enabled: rt.enabled,
    })
}

fn read_file(path: &Path) -> Result<CustomRuntimesFile> {
    if !path.exists() {
        return Ok(CustomRuntimesFile::default());
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read custom runtimes at {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(CustomRuntimesFile::default());
    }
    serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse custom runtimes JSON at {}", path.display()))
}

fn write_file(path: &Path, data: &CustomRuntimesFile) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(data)?;
    fs::write(&tmp, format!("{body}\n"))
        .with_context(|| format!("failed to write {}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path).with_context(|| {
        format!(
            "failed to replace {} with {}",
            path.display(),
            tmp.display()
        )
    })?;
    Ok(())
}

/// Returns a concise, valid, collision-free custom runtime short ID suggestion
/// of the form `<prefix>-<short-model-suffix>` (capped to 20 chars before dedup).
/// Returns an empty string if `model` has no usable identifier characters.
pub fn suggest_custom_runtime_id(
    base_runtime: &str,
    model: &str,
    effort: Option<&str>,
    existing_ids: &[String],
) -> String {
    let trimmed_model = model.trim();
    if trimmed_model.is_empty() {
        return String::new();
    }

    let prefix = match base_runtime.trim().to_ascii_lowercase().as_str() {
        "pi" => "pi".to_string(),
        "antigravity" | "agy" => "agy".to_string(),
        "opencode" => "oc".to_string(),
        "claude" | "claude-code" => "claude".to_string(),
        "codex" => "codex".to_string(),
        "cursor" | "cursor-agent" | "agent" => "cursor".to_string(),
        other => {
            let clean: String = other
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '-'
                    }
                })
                .collect();
            let clean = collapse_hyphens(&clean);
            if clean.is_empty() {
                "rt".to_string()
            } else {
                clean
            }
        }
    };

    let after_slash = trimmed_model.rsplit('/').next().unwrap_or(trimmed_model);
    let before_colon = after_slash.split(':').next().unwrap_or(after_slash);
    let before_colon_lower = before_colon.to_ascii_lowercase();
    let lowered = strip_trailing_date_stamp(&before_colon_lower);

    let noise = ["latest", "preview", "instruct", "chat", "exp", "it"];
    let generic_tiers = ["flash", "pro", "mini", "max", "lite", "turbo", "fast"];

    let mut tokens: Vec<String> = lowered
        .split(['-', '_'])
        .filter(|s| !s.is_empty())
        .map(normalize_model_token)
        .filter(|s| !s.is_empty() && !noise.contains(&s.as_str()))
        .collect();

    if tokens.len() > 1
        && ((prefix == "claude" && tokens[0] == "claude")
            || (prefix == "agy" && tokens[0] == "gemini"))
    {
        tokens.remove(0);
    }

    let Some(last) = tokens.last() else {
        return String::new();
    };

    let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let is_alpha = |s: &str| !s.is_empty() && s.bytes().any(|b| b.is_ascii_lowercase());

    let raw_suffix = if last.len() >= 2 && is_alpha(last) && !is_digits(last) {
        if generic_tiers.contains(&last.as_str()) {
            let prev = tokens[..tokens.len() - 1]
                .iter()
                .rev()
                .find(|t| is_alpha(t))
                .cloned();
            match prev {
                Some(p) => format!("{p}-{last}"),
                None => last.clone(),
            }
        } else {
            last.clone()
        }
    } else if is_digits(last) && last.len() >= 4 {
        last.clone()
    } else {
        let split_idx = tokens
            .iter()
            .rposition(|t| is_alpha(t) && !is_digits(t))
            .map(|i| i + 1)
            .unwrap_or(0);
        let compact_digits: String = tokens[split_idx..].iter().map(String::as_str).collect();
        if split_idx > 0 {
            let prev_alpha = &tokens[split_idx - 1];
            if compact_digits.is_empty() {
                prev_alpha.clone()
            } else {
                format!("{prev_alpha}{compact_digits}")
            }
        } else {
            compact_digits
        }
    };

    let suffix = collapse_hyphens(&raw_suffix);
    if suffix.is_empty() {
        return String::new();
    }

    let max_base_len: usize = 20;
    let combined = format!("{prefix}-{suffix}");
    let base_candidate = truncate_id(&combined, max_base_len);
    if base_candidate.is_empty() {
        return String::new();
    }

    let mut taken: std::collections::HashSet<String> = existing_ids
        .iter()
        .map(|s| normalize_id(s))
        .filter(|s| !s.is_empty())
        .collect();
    for r in RESERVED_RUNTIME_IDS {
        taken.insert((*r).to_string());
    }
    for r in RESERVED_CLI_SUBCOMMANDS {
        taken.insert((*r).to_string());
    }

    if !taken.contains(&base_candidate) {
        return base_candidate;
    }

    if let Some(eff) = effort.map(str::trim).filter(|s| !s.is_empty()) {
        let eff_clean = collapse_hyphens(
            &eff.to_ascii_lowercase()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect::<String>(),
        );
        if !eff_clean.is_empty() {
            let max_prefix = 32usize.saturating_sub(eff_clean.len() + 1);
            let stem = truncate_id(&base_candidate, max_prefix);
            let with_effort = format!("{stem}-{eff_clean}");
            if !taken.contains(&with_effort) {
                return with_effort;
            }
        }
    }

    for n in 2..=999 {
        let tag = format!("-{n}");
        let max_prefix = 32usize.saturating_sub(tag.len());
        let stem = truncate_id(&base_candidate, max_prefix);
        let candidate = format!("{stem}{tag}");
        if !taken.contains(&candidate) {
            return candidate;
        }
    }
    base_candidate
}

fn strip_trailing_date_stamp(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.len() > 9 {
        let sep = bytes[bytes.len() - 9];
        let tail = &bytes[bytes.len() - 8..];
        if (sep == b'-' || sep == b'_')
            && tail.starts_with(b"20")
            && tail.iter().all(|b| b.is_ascii_digit())
        {
            return &s[..bytes.len() - 9];
        }
    }
    s
}

fn normalize_model_token(tok: &str) -> String {
    let lower = tok.to_ascii_lowercase();
    if lower == "deepseek" {
        return "ds".to_string();
    }
    // Version token like `v4.1` -> `41`, `5.6` -> `56`
    let maybe_ver = lower
        .strip_prefix('v')
        .filter(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
        .unwrap_or(&lower);
    if maybe_ver.contains('.') && maybe_ver.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return maybe_ver.replace('.', "");
    }
    if lower.starts_with('v')
        && lower.len() > 1
        && lower.as_bytes()[1..].iter().all(|b| b.is_ascii_digit())
    {
        return lower[1..].to_string();
    }
    lower
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

fn collapse_hyphens(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_dash = false;
    for ch in s.chars() {
        let c = if ch.is_ascii_alphanumeric() {
            prev_dash = false;
            ch.to_ascii_lowercase()
        } else if !prev_dash && !out.is_empty() {
            prev_dash = true;
            '-'
        } else {
            continue;
        };
        out.push(c);
    }
    out.trim_matches('-').to_string()
}

fn truncate_id(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        return s.trim_matches('-').to_string();
    }
    s[..max_len].trim_matches('-').to_string()
}

/// Loads all configured custom runtimes (enabled and disabled).
pub fn load_custom_runtimes(config_path: Option<&Path>) -> Result<Vec<CustomRuntime>> {
    let owned = default_config_path();
    let path = config_path.unwrap_or(&owned);
    let file = read_file(path)?;
    let mut out = Vec::with_capacity(file.runtimes.len());
    for mut rt in file.runtimes {
        rt.id = normalize_id(&rt.id);
        if let Some(base) = canonical_direct_runtime(&rt.base_runtime) {
            rt.base_runtime = base.to_string();
            out.push(rt);
        }
    }
    Ok(out)
}

/// Loads custom runtimes enriched with local `base_runtime` availability.
pub fn load_effective_custom_runtimes(
    config_path: Option<&Path>,
    installed_map: Option<&HashMap<String, bool>>,
    include_unavailable: bool,
) -> Result<Vec<EffectiveCustomRuntime>> {
    let runtimes = load_custom_runtimes(config_path)?;
    let detected;
    let installed = match installed_map {
        Some(m) => m,
        None => {
            detected = crate::control::detect_installed_runtimes();
            &detected
        }
    };
    let mut out = Vec::new();
    for rt in runtimes {
        let available = installed.get(&rt.base_runtime).copied().unwrap_or(false);
        if include_unavailable || (available && rt.enabled) {
            out.push(EffectiveCustomRuntime {
                runtime: rt,
                available,
            });
        }
    }
    Ok(out)
}

/// Finds a configured custom runtime by ID (case-insensitive).
pub fn find_custom_runtime(config_path: Option<&Path>, id: &str) -> Result<Option<CustomRuntime>> {
    let target = normalize_id(id);
    if target.is_empty() {
        return Ok(None);
    }
    Ok(load_custom_runtimes(config_path)?
        .into_iter()
        .find(|rt| rt.id == target))
}

/// Creates or updates a custom runtime entry atomically (`0o600` on Unix).
pub fn upsert_custom_runtime(
    config_path: Option<&Path>,
    rt: CustomRuntime,
    allow_overwrite: bool,
) -> Result<CustomRuntime> {
    upsert_custom_runtime_with_options(config_path, rt, allow_overwrite, config_path.is_none())
}

pub fn upsert_custom_runtime_with_options(
    config_path: Option<&Path>,
    rt: CustomRuntime,
    allow_overwrite: bool,
    check_plugins: bool,
) -> Result<CustomRuntime> {
    let normalized = validate_custom_runtime(&rt, check_plugins)?;
    let owned = default_config_path();
    let path = config_path.unwrap_or(&owned);
    let mut file = read_file(path)?;
    if let Some(existing) = file
        .runtimes
        .iter_mut()
        .find(|r| normalize_id(&r.id) == normalized.id)
    {
        if !allow_overwrite {
            return Err(CustomRuntimeConflictError { id: normalized.id }.into());
        }
        *existing = normalized.clone();
    } else {
        file.runtimes.push(normalized.clone());
    }
    file.schema_version = SCHEMA_VERSION;
    write_file(path, &file)?;
    Ok(normalized)
}

/// Removes a custom runtime by ID. Returns `true` if an entry was removed.
pub fn remove_custom_runtime(config_path: Option<&Path>, id: &str) -> Result<bool> {
    let owned = default_config_path();
    let path = config_path.unwrap_or(&owned);
    if !path.exists() {
        return Ok(false);
    }
    let target = normalize_id(id);
    let mut file = read_file(path)?;
    let before = file.runtimes.len();
    file.runtimes.retain(|r| normalize_id(&r.id) != target);
    let removed = file.runtimes.len() < before;
    if removed {
        file.schema_version = SCHEMA_VERSION;
        write_file(path, &file)?;
    }
    Ok(removed)
}

/// Resolves a runtime token as either a built-in active runtime or an enabled custom runtime.
pub fn resolve_runtime_target(
    config_path: Option<&Path>,
    raw: &str,
) -> Result<ResolvedRuntimeTarget> {
    let trimmed = raw.trim();
    if let Some(base) = canonical_direct_runtime(trimmed) {
        return Ok(ResolvedRuntimeTarget {
            requested_id: base.to_string(),
            base_runtime: base.to_string(),
            custom: None,
        });
    }
    if let Some(custom) = find_custom_runtime(config_path, trimmed)? {
        if !custom.enabled {
            bail!(
                "custom runtime '{}' is disabled (re-enable with `corral runtime set {} --base {} --model {}`)",
                custom.id,
                custom.id,
                custom.base_runtime,
                custom.model
            );
        }
        return Ok(ResolvedRuntimeTarget {
            requested_id: custom.id.clone(),
            base_runtime: custom.base_runtime.clone(),
            custom: Some(custom),
        });
    }
    bail!(
        "unsupported runtime '{trimmed}' (active built-ins: {}; check configured aliases with `corral runtime list`)",
        DIRECT_LAUNCH_SUBCOMMANDS.join(", ")
    );
}

pub fn args_override_model(args: &[String]) -> bool {
    args.iter()
        .any(|a| a == "--model" || a == "-m" || a.starts_with("--model=") || a.starts_with("-m="))
}

pub fn args_override_effort(args: &[String]) -> bool {
    args.iter().any(|a| {
        a == "--effort"
            || a == "--thinking"
            || a.starts_with("--effort=")
            || a.starts_with("--thinking=")
            || a.contains("model_reasoning_effort=")
    })
}

/// Builds a complete create launch plan for either a built-in or custom runtime.
pub fn plan_runtime_create(
    config_path: Option<&Path>,
    target: &str,
    cwd: &str,
    override_model: Option<&str>,
    override_effort: Option<&str>,
    extra_args: &[String],
) -> Result<PlannedRuntimeCreate> {
    let resolved = resolve_runtime_target(config_path, target)?;
    let base_argv =
        crate::control::build_create_argv(&resolved.base_runtime, cwd).with_context(|| {
            format!(
                "runtime '{}' is not available on PATH",
                resolved.base_runtime
            )
        })?;

    let caller_model = override_model.map(str::trim).filter(|s| !s.is_empty());
    let caller_effort = override_effort.map(str::trim).filter(|s| !s.is_empty());

    let custom_model = resolved.custom.as_ref().map(|c| c.model.as_str());
    let custom_effort = resolved.custom.as_ref().and_then(|c| c.effort.as_deref());

    let mut eff_model = caller_model.or(custom_model);
    let mut eff_effort = caller_effort.or(custom_effort);

    if caller_model.is_none() && args_override_model(extra_args) {
        eff_model = None;
    }
    if caller_effort.is_none() && args_override_effort(extra_args) {
        eff_effort = None;
    }

    let model_flags = if resolved.base_runtime == "opencode" {
        // `model_switch::build_resume_extra_argv` intentionally excludes `opencode`
        // so live mid-session switching stays rejected, while fresh launch supports `--model`.
        eff_model
            .map(|m| vec!["--model".to_string(), m.to_string()])
            .unwrap_or_default()
    } else if eff_model.is_some() || eff_effort.is_some() {
        crate::model_switch::build_resume_extra_argv(&resolved.base_runtime, eff_model, eff_effort)
    } else {
        Vec::new()
    };

    let mut argv = crate::model_switch::apply_switch_argv_to_plan(
        &resolved.base_runtime,
        base_argv,
        &model_flags,
    );
    if let Some(ref custom) = resolved.custom {
        argv.extend(custom.extra_args.iter().cloned());
    }
    argv.extend(extra_args.iter().cloned());

    Ok(PlannedRuntimeCreate {
        requested_id: resolved.requested_id,
        base_runtime: resolved.base_runtime,
        custom_runtime: resolved.custom.as_ref().map(|c| c.id.clone()),
        model: eff_model.map(str::to_string),
        effort: eff_effort.map(str::to_string),
        argv,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_cfg_path(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "corral-custom-rt-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("custom-runtimes.json")
    }

    fn sample_rt() -> CustomRuntime {
        CustomRuntime {
            id: "DS".into(),
            name: Some("DeepSeek Flash".into()),
            base_runtime: "pi".into(),
            model: "subswap-opencode-go/deepseek-v4.1-flash".into(),
            effort: Some("max".into()),
            extra_args: vec!["--no-skills".into()],
            enabled: true,
        }
    }

    #[test]
    fn validates_ids_reserved_names_and_fields() {
        assert!(validate_custom_runtime(&sample_rt(), false).is_ok());

        for bad_id in [
            "", "-bad", "bad name", "claude", "agy", "kimi", "shell", "list", "runtime", "coco",
        ] {
            let mut rt = sample_rt();
            rt.id = bad_id.into();
            assert!(
                validate_custom_runtime(&rt, false).is_err(),
                "expected '{bad_id}' to be rejected"
            );
        }

        let mut bad_base = sample_rt();
        bad_base.base_runtime = "kimi".into();
        assert!(validate_custom_runtime(&bad_base, false).is_err());

        let mut bad_model = sample_rt();
        bad_model.model = "--evil".into();
        assert!(validate_custom_runtime(&bad_model, false).is_err());

        let mut bad_effort = sample_rt();
        bad_effort.effort = Some("high max".into());
        assert!(validate_custom_runtime(&bad_effort, false).is_err());
    }

    #[test]
    fn roundtrips_crud_conflict_and_resolution() {
        let cfg = temp_cfg_path("crud");

        let saved =
            upsert_custom_runtime_with_options(Some(&cfg), sample_rt(), false, false).unwrap();
        assert_eq!(saved.id, "ds");

        // Duplicate without overwrite returns typed conflict error
        let err =
            upsert_custom_runtime_with_options(Some(&cfg), sample_rt(), false, false).unwrap_err();
        assert!(err.downcast_ref::<CustomRuntimeConflictError>().is_some());

        // Overwrite succeeds
        let mut updated = sample_rt();
        updated.effort = Some("high".into());
        upsert_custom_runtime_with_options(Some(&cfg), updated, true, false).unwrap();

        let resolved = resolve_runtime_target(Some(&cfg), "DS").unwrap();
        assert_eq!(resolved.base_runtime, "pi");
        assert_eq!(resolved.custom.unwrap().effort.as_deref(), Some("high"));

        // Disabled entry fails resolution cleanly
        let mut disabled = sample_rt();
        disabled.enabled = false;
        upsert_custom_runtime_with_options(Some(&cfg), disabled, true, false).unwrap();
        assert!(resolve_runtime_target(Some(&cfg), "ds").is_err());

        // Builtin still resolves
        let builtin = resolve_runtime_target(Some(&cfg), "agy").unwrap();
        assert_eq!(builtin.base_runtime, "antigravity");
        assert!(builtin.custom.is_none());

        assert!(remove_custom_runtime(Some(&cfg), "ds").unwrap());
        assert!(!remove_custom_runtime(Some(&cfg), "ds").unwrap());
    }

    #[test]
    fn plan_runtime_create_expands_custom_and_respects_overrides() {
        let cfg = temp_cfg_path("plan");
        upsert_custom_runtime_with_options(Some(&cfg), sample_rt(), false, false).unwrap();

        let plan = plan_runtime_create(Some(&cfg), "ds", "/tmp", None, None, &[]).unwrap();
        assert_eq!(plan.base_runtime, "pi");
        assert_eq!(plan.custom_runtime.as_deref(), Some("ds"));
        assert!(plan
            .argv
            .windows(2)
            .any(|w| w == ["--model", "subswap-opencode-go/deepseek-v4.1-flash"]));
        assert!(plan.argv.windows(2).any(|w| w == ["--thinking", "max"]));
        assert!(plan.argv.iter().any(|a| a == "--no-skills"));

        // Caller --model suppresses custom.model injection
        let over = plan_runtime_create(
            Some(&cfg),
            "ds",
            "/tmp",
            None,
            None,
            &["--model".into(), "other/m".into()],
        )
        .unwrap();
        let model_count = over.argv.iter().filter(|a| a.as_str() == "--model").count();
        assert_eq!(model_count, 1);
        assert!(over.argv.windows(2).any(|w| w == ["--model", "other/m"]));
    }

    #[test]
    fn opencode_custom_runtime_passes_model_flag() {
        let cfg = temp_cfg_path("opencode");
        let rt = CustomRuntime {
            id: "oc5".into(),
            name: None,
            base_runtime: "opencode".into(),
            model: "openai/gpt-5".into(),
            effort: None,
            extra_args: vec![],
            enabled: true,
        };
        upsert_custom_runtime_with_options(Some(&cfg), rt, false, false).unwrap();
        let plan = plan_runtime_create(Some(&cfg), "oc5", "/tmp", None, None, &[]).unwrap();
        assert_eq!(plan.base_runtime, "opencode");
        assert!(plan
            .argv
            .windows(2)
            .any(|w| w == ["--model", "openai/gpt-5"]));
    }

    #[test]
    fn suggests_short_custom_runtime_ids() {
        assert_eq!(
            suggest_custom_runtime_id("pi", "subswap-opencode-go/deepseek-v4.1-flash", None, &[]),
            "pi-ds-flash"
        );
        assert_eq!(
            suggest_custom_runtime_id("pi", "openai/gpt-5.6-sol", None, &[]),
            "pi-sol"
        );
        assert_eq!(
            suggest_custom_runtime_id("pi", "llm-gateway/gemini-4-hydrogen", None, &[]),
            "pi-hydrogen"
        );
        assert_eq!(
            suggest_custom_runtime_id("claude", "claude-opus-4-6", None, &[]),
            "claude-opus46"
        );
        assert_eq!(
            suggest_custom_runtime_id("codex", "gpt-5.4-sol", None, &[]),
            "codex-sol"
        );
        assert_eq!(
            suggest_custom_runtime_id("antigravity", "gemini-neon", None, &[]),
            "agy-neon"
        );
        assert_eq!(
            suggest_custom_runtime_id("opencode", "openai/gpt-5", None, &[]),
            "oc-gpt5"
        );
        assert_eq!(
            suggest_custom_runtime_id("pi", "provider/model-1214", None, &[]),
            "pi-1214"
        );
        assert_eq!(
            suggest_custom_runtime_id(
                "pi",
                "subswap-opencode-go/deepseek-v4.1-flash",
                Some("max"),
                &["PI-DS-FLASH".into()]
            ),
            "pi-ds-flash-max"
        );
        assert_eq!(
            suggest_custom_runtime_id(
                "pi",
                "subswap-opencode-go/deepseek-v4.1-flash",
                Some("max"),
                &["pi-ds-flash".into(), "pi-ds-flash-max".into()]
            ),
            "pi-ds-flash-2"
        );
        assert_eq!(
            suggest_custom_runtime_id(
                "pi",
                "subswap-opencode-go/deepseek-v4.1-flash",
                None,
                &["pi-ds-flash".into()]
            ),
            "pi-ds-flash-2"
        );
        assert_eq!(
            suggest_custom_runtime_id("claude", "claude-sonnet-4-20250514", None, &[]),
            "claude-sonnet4"
        );
        assert_eq!(suggest_custom_runtime_id("pi", "", None, &[]), "");
    }
}
