//! Shared multi-dimensional model-specialty metadata catalog.
//!
//! Consumed by both `corral planner` and single-session delegation (`corral models`).
//! Combines machine-filterable hard dimensions (`runtime`, `model`, `effort`,
//! `cost_tier`, `speed_tier`, `enabled`) with semantic soft dimensions
//! (`strengths`, `avoid_for`, `preconditions`, `notes`) so planning agents can
//! route tasks accurately across locally installed runtimes.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::scanner::ACTIVE_RUNTIMES;

/// User-editable model profile entry persisted in `~/.config/corral/model-profiles.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelProfile {
    pub id: String,
    pub runtime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default = "default_cost_tier")]
    pub cost_tier: String,
    #[serde(default = "default_speed_tier")]
    pub speed_tier: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub strengths: Vec<String>,
    #[serde(default)]
    pub avoid_for: Vec<String>,
    #[serde(default)]
    pub preconditions: Vec<String>,
    #[serde(default)]
    pub notes: String,
}

fn default_cost_tier() -> String {
    "medium".to_string()
}

fn default_speed_tier() -> String {
    "medium".to_string()
}

fn default_enabled() -> bool {
    true
}

/// Merged baseline + user profile enriched with local availability and provenance.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EffectiveModelProfile {
    #[serde(flatten)]
    pub profile: ModelProfile,
    pub installed: bool,
    /// `"builtin" | "user_override" | "user_custom"`
    pub source: String,
}

/// Concrete execution target returned by `resolve_target`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResolvedModelTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    pub runtime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ModelProfilesFile {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
    #[serde(default)]
    profiles: Vec<ModelProfile>,
}

fn default_schema_version() -> u32 {
    1
}

/// Default config path: `$XDG_CONFIG_HOME/corral/model-profiles.json` or `~/.config/corral/model-profiles.json`.
pub fn default_config_path() -> PathBuf {
    crate::paths::config_dir().join("model-profiles.json")
}

/// Built-in baseline profiles across Corral's 6 active runtimes.
pub fn builtin_baseline_profiles() -> Vec<ModelProfile> {
    vec![
        ModelProfile {
            id: "claude-frontend".to_string(),
            runtime: "claude".to_string(),
            model: None,
            effort: None,
            cost_tier: "high".to_string(),
            speed_tier: "medium".to_string(),
            enabled: true,
            strengths: vec![
                "frontend".into(),
                "ui".into(),
                "ux".into(),
                "aesthetics".into(),
                "architecture".into(),
                "writing".into(),
            ],
            avoid_for: vec!["cheap-batch".into()],
            preconditions: vec!["Use for user-facing interfaces, polish, or complex architecture".into()],
            notes: "Strong frontend taste, natural prose, and multi-file refactoring.".to_string(),
        },
        ModelProfile {
            id: "codex-review".to_string(),
            runtime: "codex".to_string(),
            model: None,
            effort: None,
            cost_tier: "high".to_string(),
            speed_tier: "medium".to_string(),
            enabled: true,
            strengths: vec![
                "code-review".into(),
                "audit".into(),
                "security".into(),
                "3d".into(),
                "geometry".into(),
                "graphics".into(),
                "debugging".into(),
                "backend".into(),
            ],
            avoid_for: vec!["user-facing-chat".into(), "cheap-batch".into()],
            preconditions: vec!["Best with concrete diffs, tests, or reproduction steps".into()],
            notes: "Rigorous adversarial code review, 3D/geometric reasoning, and root-cause debugging.".to_string(),
        },
        ModelProfile {
            id: "antigravity-design".to_string(),
            runtime: "antigravity".to_string(),
            model: None,
            effort: None,
            cost_tier: "medium".to_string(),
            speed_tier: "medium".to_string(),
            enabled: true,
            strengths: vec![
                "ui".into(),
                "design".into(),
                "layout".into(),
                "motion".into(),
                "planning".into(),
                "visual-audit".into(),
            ],
            avoid_for: vec![],
            preconditions: vec!["Suitable for layout, visual design, and multi-step planning".into()],
            notes: "Default choice for visual, layout, and motion design tasks.".to_string(),
        },
        ModelProfile {
            id: "pi-cost-impl".to_string(),
            runtime: "pi".to_string(),
            model: None,
            effort: None,
            cost_tier: "low".to_string(),
            speed_tier: "fast".to_string(),
            enabled: true,
            strengths: vec![
                "backend".into(),
                "implementation".into(),
                "batch".into(),
                "cheap-batch".into(),
                "tests".into(),
                "cli".into(),
                "rust".into(),
                "refactor".into(),
            ],
            avoid_for: vec!["ui-design".into(), "aesthetics".into(), "open-ended-ui".into()],
            preconditions: vec!["Spec, file boundaries, and acceptance criteria should be explicit before dispatch".into()],
            notes: "Cost-effective execution for well-specified backend, CLI, test, and batch edits.".to_string(),
        },
        ModelProfile {
            id: "opencode-general".to_string(),
            runtime: "opencode".to_string(),
            model: None,
            effort: None,
            cost_tier: "low".to_string(),
            speed_tier: "fast".to_string(),
            enabled: true,
            strengths: vec![
                "implementation".into(),
                "backend".into(),
                "batch".into(),
                "scripts".into(),
                "tests".into(),
            ],
            avoid_for: vec!["open-ended-ui".into()],
            preconditions: vec!["Provide concrete task scope and verification commands".into()],
            notes: "Fast general-purpose executor; uses the runtime default model.".to_string(),
        },
        ModelProfile {
            id: "cursor-general".to_string(),
            runtime: "cursor".to_string(),
            model: None,
            effort: None,
            cost_tier: "medium".to_string(),
            speed_tier: "fast".to_string(),
            enabled: true,
            strengths: vec![
                "implementation".into(),
                "frontend".into(),
                "refactor".into(),
                "editing".into(),
            ],
            avoid_for: vec![],
            preconditions: vec!["Well suited for scoped multi-file code edits".into()],
            notes: "Fast IDE-oriented coding runtime.".to_string(),
        },
    ]
}

fn validate_profile(profile: &ModelProfile) -> Result<()> {
    let id = profile.id.trim();
    if id.is_empty() {
        bail!("profile id must not be empty");
    }
    let rt = profile.runtime.trim();
    if !ACTIVE_RUNTIMES.contains(&rt) {
        bail!(
            "unsupported runtime '{}'; allowed runtimes: {}",
            rt,
            ACTIVE_RUNTIMES.join(", ")
        );
    }
    if !matches!(profile.cost_tier.as_str(), "low" | "medium" | "high") {
        bail!(
            "invalid cost_tier '{}'; expected one of: low, medium, high",
            profile.cost_tier
        );
    }
    if !matches!(profile.speed_tier.as_str(), "fast" | "medium" | "slow") {
        bail!(
            "invalid speed_tier '{}'; expected one of: fast, medium, slow",
            profile.speed_tier
        );
    }
    Ok(())
}

fn read_user_file(path: &Path) -> Result<ModelProfilesFile> {
    if !path.exists() {
        return Ok(ModelProfilesFile::default());
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read model profiles at {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(ModelProfilesFile::default());
    }
    serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse model profiles JSON at {}", path.display()))
}

fn write_user_file(path: &Path, data: &ModelProfilesFile) -> Result<()> {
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

/// Load merged baseline + user profiles, optionally filtering to locally installed runtimes.
pub fn load_effective_profiles(
    config_path: Option<&Path>,
    installed_map: Option<&HashMap<String, bool>>,
    include_unavailable: bool,
) -> Result<Vec<EffectiveModelProfile>> {
    let owned_path = default_config_path();
    let path = config_path.unwrap_or(&owned_path);
    let user_file = read_user_file(path)?;

    let detected;
    let installed = match installed_map {
        Some(m) => m,
        None => {
            detected = crate::control::detect_installed_runtimes();
            &detected
        }
    };

    let mut ordered_ids: Vec<String> = Vec::new();
    let mut entries: HashMap<String, EffectiveModelProfile> = HashMap::new();

    for base in builtin_baseline_profiles() {
        let is_inst = installed.get(&base.runtime).copied().unwrap_or(false);
        ordered_ids.push(base.id.clone());
        entries.insert(
            base.id.clone(),
            EffectiveModelProfile {
                profile: base,
                installed: is_inst,
                source: "builtin".to_string(),
            },
        );
    }

    for user_prof in user_file.profiles {
        if !ACTIVE_RUNTIMES.contains(&user_prof.runtime.as_str()) {
            continue;
        }
        let is_inst = installed.get(&user_prof.runtime).copied().unwrap_or(false);
        let source = if entries.contains_key(&user_prof.id) {
            "user_override"
        } else {
            ordered_ids.push(user_prof.id.clone());
            "user_custom"
        };
        entries.insert(
            user_prof.id.clone(),
            EffectiveModelProfile {
                profile: user_prof,
                installed: is_inst,
                source: source.to_string(),
            },
        );
    }

    let mut out = Vec::new();
    for id in ordered_ids {
        if let Some(item) = entries.remove(&id) {
            if include_unavailable || (item.installed && item.profile.enabled) {
                out.push(item);
            }
        }
    }
    Ok(out)
}

/// Create or update a user model profile (persisted atomically with `0o600` on Unix).
pub fn upsert_user_profile(
    config_path: Option<&Path>,
    mut profile: ModelProfile,
) -> Result<ModelProfile> {
    profile.id = profile.id.trim().to_string();
    profile.runtime = profile.runtime.trim().to_string();
    profile.cost_tier = profile.cost_tier.trim().to_ascii_lowercase();
    profile.speed_tier = profile.speed_tier.trim().to_ascii_lowercase();
    validate_profile(&profile)?;

    let owned_path = default_config_path();
    let path = config_path.unwrap_or(&owned_path);
    let mut file = read_user_file(path)?;
    if let Some(existing) = file.profiles.iter_mut().find(|p| p.id == profile.id) {
        *existing = profile.clone();
    } else {
        file.profiles.push(profile.clone());
    }
    write_user_file(path, &file)?;
    Ok(profile)
}

/// Remove a user override or custom profile by ID. Returns `true` if removed.
pub fn remove_user_profile(config_path: Option<&Path>, id: &str) -> Result<bool> {
    let owned_path = default_config_path();
    let path = config_path.unwrap_or(&owned_path);
    if !path.exists() {
        return Ok(false);
    }
    let mut file = read_user_file(path)?;
    let before = file.profiles.len();
    file.profiles.retain(|p| p.id != id.trim());
    let removed = file.profiles.len() < before;
    if removed {
        write_user_file(path, &file)?;
    }
    Ok(removed)
}

fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| s.len() >= 2)
        .collect()
}

fn cost_rank(cost: &str) -> i32 {
    match cost {
        "low" => 0,
        "medium" => 1,
        "high" => 2,
        _ => 1,
    }
}

/// Resolve concrete `(runtime, model, effort)` from explicit pins, capability hint,
/// default runtime, or the first installed enabled profile.
pub fn resolve_target(
    explicit_runtime: Option<&str>,
    explicit_model: Option<&str>,
    explicit_effort: Option<&str>,
    capability_hint: Option<&str>,
    default_runtime: Option<&str>,
    profiles: &[EffectiveModelProfile],
) -> ResolvedModelTarget {
    if let Some(rt) = explicit_runtime.map(str::trim).filter(|s| !s.is_empty()) {
        return ResolvedModelTarget {
            profile_id: None,
            runtime: rt.to_string(),
            model: explicit_model
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            effort: explicit_effort
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            reason: "explicit runtime override".to_string(),
        };
    }

    let hint_trimmed = capability_hint.map(str::trim).unwrap_or("");
    if !hint_trimmed.is_empty() {
        let hint_tokens = tokenize(hint_trimmed);
        let hint_lower = hint_trimmed.to_ascii_lowercase();
        let mut best: Option<(i32, i32, &EffectiveModelProfile)> = None;

        for entry in profiles {
            if !entry.installed || !entry.profile.enabled {
                continue;
            }
            let p = &entry.profile;
            let mut score: i32 = 0;

            if p.id.to_ascii_lowercase() == hint_lower {
                score += 100;
            }
            for t in &hint_tokens {
                if p.id.to_ascii_lowercase().contains(t) {
                    score += 8;
                }
                for s in &p.strengths {
                    let sl = s.to_ascii_lowercase();
                    if sl == *t {
                        score += 12;
                    } else if sl.contains(t) || t.contains(&sl) {
                        score += 5;
                    }
                }
                for pre in &p.preconditions {
                    if pre.to_ascii_lowercase().contains(t) {
                        score += 2;
                    }
                }
                if p.notes.to_ascii_lowercase().contains(t) {
                    score += 2;
                }
                for av in &p.avoid_for {
                    let avl = av.to_ascii_lowercase();
                    if avl == *t || avl.contains(t) {
                        score -= 18;
                    }
                }
            }
            if score <= 0 {
                continue;
            }
            let c_rank = cost_rank(&p.cost_tier);
            let replace = match best {
                None => true,
                Some((b_score, b_cost, _)) => {
                    score > b_score || (score == b_score && c_rank < b_cost)
                }
            };
            if replace {
                best = Some((score, c_rank, entry));
            }
        }

        if let Some((score, _, chosen)) = best {
            let p = &chosen.profile;
            return ResolvedModelTarget {
                profile_id: Some(p.id.clone()),
                runtime: p.runtime.clone(),
                model: explicit_model
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| p.model.clone()),
                effort: explicit_effort
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| p.effort.clone()),
                reason: format!(
                    "matched capability hint '{}' (profile={}, score={})",
                    hint_trimmed, p.id, score
                ),
            };
        }
    }

    if let Some(def) = default_runtime.map(str::trim).filter(|s| !s.is_empty()) {
        return ResolvedModelTarget {
            profile_id: None,
            runtime: def.to_string(),
            model: explicit_model
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            effort: explicit_effort
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            reason: "default runtime".to_string(),
        };
    }

    if let Ok(env_rt) = std::env::var("CORRAL_PLANNER_RUNTIME") {
        let rt = env_rt.trim();
        if !rt.is_empty() {
            return ResolvedModelTarget {
                profile_id: None,
                runtime: rt.to_string(),
                model: explicit_model
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                effort: explicit_effort
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                reason: "CORRAL_PLANNER_RUNTIME".to_string(),
            };
        }
    }

    if let Some(first) = profiles.iter().find(|e| e.installed && e.profile.enabled) {
        let p = &first.profile;
        return ResolvedModelTarget {
            profile_id: Some(p.id.clone()),
            runtime: p.runtime.clone(),
            model: explicit_model
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| p.model.clone()),
            effort: explicit_effort
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| p.effort.clone()),
            reason: format!("first installed profile '{}'", p.id),
        };
    }

    ResolvedModelTarget {
        profile_id: None,
        runtime: "pi".to_string(),
        model: explicit_model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        effort: explicit_effort
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        reason: "fallback default 'pi'".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);
    impl TempDir {
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn tempdir() -> TempDir {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "corral-model-profiles-test-{}-{}",
            std::process::id(),
            n
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    fn all_installed() -> HashMap<String, bool> {
        ACTIVE_RUNTIMES
            .iter()
            .map(|&rt| (rt.to_string(), true))
            .collect()
    }

    #[test]
    fn baseline_filters_by_installed_runtimes() {
        let dir = tempdir();
        let cfg = dir.path().join("model-profiles.json");
        let mut inst = HashMap::new();
        inst.insert("codex".to_string(), true);
        inst.insert("pi".to_string(), true);

        let avail = load_effective_profiles(Some(&cfg), Some(&inst), false).unwrap();
        assert_eq!(avail.len(), 2);
        assert!(avail.iter().all(|e| e.installed));

        let all = load_effective_profiles(Some(&cfg), Some(&inst), true).unwrap();
        assert!(all.len() >= 6);
    }

    #[test]
    fn user_override_and_custom_merge_and_remove() {
        let dir = tempdir();
        let cfg = dir.path().join("model-profiles.json");
        let inst = all_installed();

        upsert_user_profile(
            Some(&cfg),
            ModelProfile {
                id: "pi-cost-impl".into(),
                runtime: "pi".into(),
                model: Some("deepseek-v4.1-flash".into()),
                effort: Some("max".into()),
                cost_tier: "low".into(),
                speed_tier: "fast".into(),
                enabled: true,
                strengths: vec!["backend".into(), "rust".into()],
                avoid_for: vec!["ui-design".into()],
                preconditions: vec!["clear spec".into()],
                notes: "Custom pi override".into(),
            },
        )
        .unwrap();

        upsert_user_profile(
            Some(&cfg),
            ModelProfile {
                id: "my-3d-specialist".into(),
                runtime: "codex".into(),
                model: Some("astra-6.3".into()),
                effort: Some("medium".into()),
                cost_tier: "high".into(),
                speed_tier: "medium".into(),
                enabled: true,
                strengths: vec!["3d".into(), "blender".into()],
                avoid_for: vec![],
                preconditions: vec![],
                notes: "3D tasks".into(),
            },
        )
        .unwrap();

        let eff = load_effective_profiles(Some(&cfg), Some(&inst), false).unwrap();
        let pi = eff.iter().find(|e| e.profile.id == "pi-cost-impl").unwrap();
        assert_eq!(pi.source, "user_override");
        assert_eq!(pi.profile.model.as_deref(), Some("deepseek-v4.1-flash"));

        let custom = eff
            .iter()
            .find(|e| e.profile.id == "my-3d-specialist")
            .unwrap();
        assert_eq!(custom.source, "user_custom");

        assert!(remove_user_profile(Some(&cfg), "my-3d-specialist").unwrap());
        assert!(!remove_user_profile(Some(&cfg), "nonexistent").unwrap());
    }

    #[test]
    fn resolve_target_respects_explicit_and_avoid_for_penalty() {
        let dir = tempdir();
        let cfg = dir.path().join("model-profiles.json");
        let inst = all_installed();
        let eff = load_effective_profiles(Some(&cfg), Some(&inst), false).unwrap();

        let explicit = resolve_target(
            Some("claude"),
            Some("opus"),
            Some("high"),
            Some("code review"),
            None,
            &eff,
        );
        assert_eq!(explicit.runtime, "claude");
        assert_eq!(explicit.model.as_deref(), Some("opus"));
        assert_eq!(explicit.effort.as_deref(), Some("high"));

        let review = resolve_target(
            None,
            None,
            None,
            Some("code-review 3d geometry"),
            None,
            &eff,
        );
        assert_eq!(review.runtime, "codex");

        let cheap = resolve_target(
            None,
            None,
            None,
            Some("cheap-batch backend tests"),
            None,
            &eff,
        );
        assert_eq!(cheap.runtime, "pi");

        let ui = resolve_target(None, None, None, Some("ui-design aesthetics"), None, &eff);
        assert_ne!(ui.runtime, "pi");
    }

    #[test]
    fn rejects_dormant_or_unknown_runtime() {
        let dir = tempdir();
        let cfg = dir.path().join("model-profiles.json");
        let res = upsert_user_profile(
            Some(&cfg),
            ModelProfile {
                id: "bad".into(),
                runtime: "kimi".into(),
                model: None,
                effort: None,
                cost_tier: "low".into(),
                speed_tier: "fast".into(),
                enabled: true,
                strengths: vec![],
                avoid_for: vec![],
                preconditions: vec![],
                notes: "".into(),
            },
        );
        assert!(res.is_err());
    }
}
