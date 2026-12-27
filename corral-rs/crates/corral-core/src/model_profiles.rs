//! Shared Pareto `(model × effort)` 8-axis capability matrix and role-based router.
//!
//! Consumed by both `corral planner` and single-session delegation (`corral models`).
//! Each entry represents a concrete Pareto-optimal `(runtime, model, effort)` execution
//! tier scored on 8 orthogonal domain-free capability axes (1–5) plus optional sparse
//! domain bonuses (`domain_scores`), hard disqualifiers (`avoid_for`), and an
//! `escalate_to` upgrade chain for bounded `on_fail` retry loops.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use crate::scanner::ACTIVE_RUNTIMES;

/// The 8 orthogonal pure-capability axes (1–5 anchored scale, strictly domain-free).
pub const CAPABILITY_AXES: &[&str] = &[
    "architecture",
    "reasoning",
    "execution",
    "aesthetics",
    "verification",
    "context_multimodal",
    "communication",
    "cost_efficiency",
];

/// Canonical role names supported by `rank_profiles_for_role`.
pub const CANONICAL_ROLES: &[&str] = &[
    "orchestrator",
    "architect",
    "backend-complex",
    "backend-deterministic",
    "frontend-ui",
    "frontend-logic",
    "independent-verifier",
    "visual-verifier",
    "long-context-audit",
];

/// User-editable `(model × effort)` profile persisted in `~/.config/corral/model-profiles.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelProfile {
    pub id: String,
    pub runtime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_family: Option<String>,
    #[serde(default = "default_cost_tier")]
    pub cost_tier: String,
    #[serde(default = "default_speed_tier")]
    pub speed_tier: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Orthogonal 8-axis capability scores (1–5).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub scores: BTreeMap<String, u8>,
    /// Sparse domain-specific bonus scores (1–5, e.g., `3d_graphics`, `game_dev`, `apple_swift`).
    /// Weight is 0 unless the task explicitly requests the domain.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub domain_scores: BTreeMap<String, u8>,
    /// Optional next higher Pareto `(model × effort)` profile ID when an `on_fail` retry escalates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalate_to: Option<String>,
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

/// Local empirical verification statistics for ACRouter-style feedback calibration.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EmpiricalFeedback {
    pub passed: u32,
    pub rejected: u32,
}

impl EmpiricalFeedback {
    pub fn total(&self) -> u32 {
        self.passed.saturating_add(self.rejected)
    }

    pub fn pass_rate(&self) -> f64 {
        let total = self.total();
        if total == 0 {
            0.0
        } else {
            self.passed as f64 / total as f64
        }
    }
}

/// Query parameters for role-based Pareto ranking.
#[derive(Debug, Clone, Default)]
pub struct RankQuery {
    pub role: String,
    pub domain: Option<String>,
    pub exclude_family: Option<String>,
    pub empirical: HashMap<String, EmpiricalFeedback>,
}

/// Single ranked candidate entry emitted by `rank_profiles_for_role`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RankedModelCandidate {
    pub profile_id: String,
    pub runtime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_family: Option<String>,
    pub cost_tier: String,
    pub speed_tier: String,
    pub composite_score: f64,
    pub passed_hard_gates: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gate_failures: Vec<String>,
    pub heterogeneous_bonus: f64,
    pub empirical_delta: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalate_to: Option<String>,
    pub scores: BTreeMap<String, u8>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub domain_scores: BTreeMap<String, u8>,
    pub notes: String,
}

/// Full role ranking result including eligible candidates and filtered-out explanations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleRankResult {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_family: Option<String>,
    pub hard_gates: BTreeMap<String, u8>,
    pub weights: BTreeMap<String, f64>,
    pub ranked: Vec<RankedModelCandidate>,
    pub rejected: Vec<RankedModelCandidate>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ModelProfilesFile {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
    #[serde(default)]
    profiles: Vec<ModelProfile>,
}

fn default_schema_version() -> u32 {
    2
}

/// Default config path: `$XDG_CONFIG_HOME/corral/model-profiles.json` or `~/.config/corral/model-profiles.json`.
pub fn default_config_path() -> PathBuf {
    crate::paths::config_dir().join("model-profiles.json")
}

#[allow(clippy::too_many_arguments)]
fn axis_scores(
    architecture: u8,
    reasoning: u8,
    execution: u8,
    aesthetics: u8,
    verification: u8,
    context_multimodal: u8,
    communication: u8,
    cost_efficiency: u8,
) -> BTreeMap<String, u8> {
    BTreeMap::from([
        ("architecture".to_string(), architecture),
        ("reasoning".to_string(), reasoning),
        ("execution".to_string(), execution),
        ("aesthetics".to_string(), aesthetics),
        ("verification".to_string(), verification),
        ("context_multimodal".to_string(), context_multimodal),
        ("communication".to_string(), communication),
        ("cost_efficiency".to_string(), cost_efficiency),
    ])
}

fn domain_map(pairs: &[(&str, u8)]) -> BTreeMap<String, u8> {
    pairs.iter().map(|(k, v)| ((*k).to_string(), *v)).collect()
}

/// Built-in Pareto-optimal `(model × effort)` baseline profiles across Corral's 6 active runtimes.
/// Dominated tiers (e.g., `Opus @ low`, `Fable @ max`, `Astra @ max`, `DeepSeek @ low`) are
/// pruned so every entry sits on the real capability/cost/latency Pareto frontier (Dec 2026).
pub fn builtin_baseline_profiles() -> Vec<ModelProfile> {
    vec![
        ModelProfile {
            id: "astra-medium".to_string(),
            runtime: "codex".to_string(),
            model: Some("gpt-6.3-astra".to_string()),
            effort: Some("medium".to_string()),
            model_family: Some("openai-gpt".to_string()),
            cost_tier: "medium".to_string(),
            speed_tier: "medium".to_string(),
            enabled: true,
            scores: axis_scores(4, 4, 5, 5, 4, 4, 3, 4),
            domain_scores: domain_map(&[("3d_graphics", 5), ("game_dev", 5)]),
            escalate_to: Some("astra-high".to_string()),
            strengths: vec![
                "execution".into(),
                "frontend".into(),
                "ui".into(),
                "3d".into(),
                "geometry".into(),
                "code-review".into(),
                "migration".into(),
            ],
            avoid_for: vec!["cheap-batch".into(), "user-facing-chat".into()],
            preconditions: vec![
                "High-value Pareto knee (~$1.05/task, ~8m); escalate to astra-high for hard audits"
                    .into(),
            ],
            notes: "GPT-6.3 Astra @ medium: strong daily feature/frontend/3D work and fast review."
                .to_string(),
        },
        ModelProfile {
            id: "astra-high".to_string(),
            runtime: "codex".to_string(),
            model: Some("gpt-6.3-astra".to_string()),
            effort: Some("high".to_string()),
            model_family: Some("openai-gpt".to_string()),
            cost_tier: "high".to_string(),
            speed_tier: "medium".to_string(),
            enabled: true,
            scores: axis_scores(5, 5, 5, 5, 5, 4, 3, 3),
            domain_scores: domain_map(&[("3d_graphics", 5), ("game_dev", 5)]),
            escalate_to: Some("astra-xhigh".to_string()),
            strengths: vec![
                "code-review".into(),
                "verification".into(),
                "audit".into(),
                "security".into(),
                "architecture".into(),
                "debugging".into(),
                "frontend".into(),
                "3d".into(),
                "geometry".into(),
                "graphics".into(),
            ],
            avoid_for: vec!["cheap-batch".into(), "user-facing-chat".into()],
            preconditions: vec![
                "Best with concrete diffs, tests, or reproduction steps; watch >272K context surcharge"
                    .into(),
            ],
            notes: "GPT-6.3 Astra @ high: highest bug-recall adversarial reviewer, WebDev/Design #1, deep reasoning."
                .to_string(),
        },
        ModelProfile {
            id: "astra-xhigh".to_string(),
            runtime: "codex".to_string(),
            model: Some("gpt-6.3-astra".to_string()),
            effort: Some("xhigh".to_string()),
            model_family: Some("openai-gpt".to_string()),
            cost_tier: "high".to_string(),
            speed_tier: "slow".to_string(),
            enabled: true,
            scores: axis_scores(5, 5, 5, 5, 5, 4, 3, 2),
            domain_scores: domain_map(&[("3d_graphics", 5), ("game_dev", 5)]),
            escalate_to: None,
            strengths: vec![
                "security".into(),
                "deep-audit".into(),
                "hard-debugging".into(),
                "escalation".into(),
            ],
            avoid_for: vec!["cheap-batch".into(), "routine-impl".into(), "user-facing-chat".into()],
            preconditions: vec![
                "Reserve for failed-retry escalation, security audits, or missed-bug deep review"
                    .into(),
            ],
            notes: "GPT-6.3 Astra @ xhigh: escalation tier when high misses subtle bugs (~$3.35/task)."
                .to_string(),
        },
        ModelProfile {
            id: "sol-high".to_string(),
            runtime: "codex".to_string(),
            model: Some("gpt-6.2-sol".to_string()),
            effort: Some("high".to_string()),
            model_family: Some("openai-gpt".to_string()),
            cost_tier: "low".to_string(),
            speed_tier: "fast".to_string(),
            enabled: true,
            scores: axis_scores(4, 4, 4, 3, 4, 3, 2, 4),
            domain_scores: domain_map(&[("3d_graphics", 4)]),
            escalate_to: Some("astra-high".to_string()),
            strengths: vec![
                "backend".into(),
                "security".into(),
                "debugging".into(),
                "code-review".into(),
                "tests".into(),
            ],
            avoid_for: vec!["user-facing-chat".into(), "ui-design".into(), "aesthetics".into()],
            preconditions: vec![
                "High-ROI mid-tier reasoning & security check (~$0.88–$1.22/task)".into(),
            ],
            notes: "GPT-6.2 Sol @ high: fast cost-effective backend & security review; robotic prose."
                .to_string(),
        },
        ModelProfile {
            id: "opus-medium".to_string(),
            runtime: "claude".to_string(),
            model: Some("opus".to_string()),
            effort: Some("medium".to_string()),
            model_family: Some("anthropic-claude".to_string()),
            cost_tier: "medium".to_string(),
            speed_tier: "fast".to_string(),
            enabled: true,
            scores: axis_scores(4, 4, 5, 5, 4, 4, 5, 4),
            domain_scores: domain_map(&[("apple_swift", 5), ("game_dev", 5), ("3d_graphics", 4)]),
            escalate_to: Some("opus-high".to_string()),
            strengths: vec![
                "orchestrator".into(),
                "frontend".into(),
                "ui".into(),
                "ux".into(),
                "aesthetics".into(),
                "writing".into(),
                "refactor".into(),
                "low-noise-review".into(),
            ],
            avoid_for: vec!["cheap-batch".into()],
            preconditions: vec![
                "Fast, quiet low-noise review (4.9 findings/TP) and natural human reporting".into(),
            ],
            notes: "Claude Opus 5.5 @ medium: strong coordinator, quiet fast reviewer, polished UI."
                .to_string(),
        },
        ModelProfile {
            id: "opus-high".to_string(),
            runtime: "claude".to_string(),
            model: Some("opus".to_string()),
            effort: Some("high".to_string()),
            model_family: Some("anthropic-claude".to_string()),
            cost_tier: "high".to_string(),
            speed_tier: "medium".to_string(),
            enabled: true,
            scores: axis_scores(5, 5, 5, 5, 5, 4, 5, 3),
            domain_scores: domain_map(&[("apple_swift", 5), ("game_dev", 5), ("3d_graphics", 4)]),
            escalate_to: Some("opus-xhigh".to_string()),
            strengths: vec![
                "architecture".into(),
                "frontend".into(),
                "ui".into(),
                "aesthetics".into(),
                "refactor".into(),
                "debugging".into(),
                "code-review".into(),
                "writing".into(),
            ],
            avoid_for: vec!["cheap-batch".into()],
            preconditions: vec![
                "Sweet spot (~92% peak capability at ~47% xhigh cost); 1M flat-rate context".into(),
            ],
            notes: "Claude Opus 5.5 @ high: flagship architecture, multi-file refactoring, natural prose."
                .to_string(),
        },
        ModelProfile {
            id: "opus-xhigh".to_string(),
            runtime: "claude".to_string(),
            model: Some("opus".to_string()),
            effort: Some("xhigh".to_string()),
            model_family: Some("anthropic-claude".to_string()),
            cost_tier: "high".to_string(),
            speed_tier: "slow".to_string(),
            enabled: true,
            scores: axis_scores(5, 5, 5, 5, 5, 4, 5, 1),
            domain_scores: domain_map(&[("apple_swift", 5), ("game_dev", 5), ("3d_graphics", 4)]),
            escalate_to: None,
            strengths: vec!["architecture".into(), "deep-debugging".into(), "escalation".into()],
            avoid_for: vec!["cheap-batch".into(), "routine-impl".into()],
            preconditions: vec![
                "Escalation only: avoid on simple edits where overthinking can regress strict pass rate"
                    .into(),
            ],
            notes: "Claude Opus 5.5 @ xhigh: deepest Anthropic reasoning for stalled cross-module bugs."
                .to_string(),
        },
        ModelProfile {
            id: "sonnet-medium".to_string(),
            runtime: "claude".to_string(),
            model: Some("sonnet".to_string()),
            effort: Some("medium".to_string()),
            model_family: Some("anthropic-claude".to_string()),
            cost_tier: "medium".to_string(),
            speed_tier: "fast".to_string(),
            enabled: true,
            scores: axis_scores(4, 4, 5, 4, 4, 4, 5, 3),
            domain_scores: domain_map(&[("apple_swift", 4)]),
            escalate_to: Some("opus-high".to_string()),
            strengths: vec![
                "implementation".into(),
                "frontend".into(),
                "backend".into(),
                "refactor".into(),
                "code-review".into(),
                "writing".into(),
            ],
            avoid_for: vec!["cheap-batch".into()],
            preconditions: vec![
                "High precision (83.5% review precision) and balanced everyday coding cost".into(),
            ],
            notes: "Claude Sonnet 5.5 @ medium: balanced daily implementation and natural communication."
                .to_string(),
        },
        ModelProfile {
            id: "fable-high".to_string(),
            runtime: "claude".to_string(),
            model: Some("fable".to_string()),
            effort: Some("high".to_string()),
            model_family: Some("anthropic-claude".to_string()),
            cost_tier: "high".to_string(),
            speed_tier: "slow".to_string(),
            enabled: true,
            scores: axis_scores(5, 5, 5, 5, 4, 4, 5, 2),
            domain_scores: domain_map(&[("game_dev", 5)]),
            escalate_to: None,
            strengths: vec!["architecture".into(), "writing".into(), "research".into()],
            avoid_for: vec!["cheap-batch".into(), "routine-impl".into()],
            preconditions: vec![
                "High output token volume (~$8.40/task); max effort pruned due to regression".into(),
            ],
            notes: "Claude Fable 5.2 @ high: frontier writing & deep architecture; expensive per task."
                .to_string(),
        },
        ModelProfile {
            id: "neon-high".to_string(),
            runtime: "antigravity".to_string(),
            model: Some("gemini-4-neon".to_string()),
            effort: Some("high".to_string()),
            model_family: Some("google-gemini".to_string()),
            cost_tier: "medium".to_string(),
            speed_tier: "medium".to_string(),
            enabled: true,
            scores: axis_scores(4, 5, 5, 4, 4, 5, 4, 3),
            domain_scores: domain_map(&[("3d_graphics", 4), ("visual_qa", 5)]),
            escalate_to: Some("neon-xhigh".to_string()),
            strengths: vec![
                "ui".into(),
                "design".into(),
                "layout".into(),
                "motion".into(),
                "planning".into(),
                "visual-audit".into(),
                "multimodal".into(),
                "implementation".into(),
            ],
            avoid_for: vec![],
            preconditions: vec![
                "Native 1M+ multimodal (screenshots/PDF/video); default visual & layout design tier"
                    .into(),
            ],
            notes: "Gemini 4 Neon @ high: strong agentic execution, layout/motion design, screenshot QA."
                .to_string(),
        },
        ModelProfile {
            id: "neon-xhigh".to_string(),
            runtime: "antigravity".to_string(),
            model: Some("gemini-4-neon".to_string()),
            effort: Some("xhigh".to_string()),
            model_family: Some("google-gemini".to_string()),
            cost_tier: "high".to_string(),
            speed_tier: "medium".to_string(),
            enabled: true,
            scores: axis_scores(5, 5, 5, 5, 5, 5, 4, 2),
            domain_scores: domain_map(&[("3d_graphics", 4), ("visual_qa", 5)]),
            escalate_to: None,
            strengths: vec![
                "architecture".into(),
                "visual-audit".into(),
                "planning".into(),
                "multimodal".into(),
                "agentic-coding".into(),
            ],
            avoid_for: vec!["cheap-batch".into()],
            preconditions: vec![
                "#1 AA Coding Agent Index (58.6 at ~$6.86/task); ideal for heavy visual & repo QA"
                    .into(),
            ],
            notes: "Gemini 4 Neon @ xhigh: top AA coding agent + native visual E2E verification."
                .to_string(),
        },
        ModelProfile {
            id: "hydrogen-high".to_string(),
            runtime: "antigravity".to_string(),
            model: Some("gemini-4-hydrogen".to_string()),
            effort: Some("high".to_string()),
            model_family: Some("google-gemini".to_string()),
            cost_tier: "low".to_string(),
            speed_tier: "fast".to_string(),
            enabled: true,
            scores: axis_scores(4, 4, 4, 4, 4, 5, 4, 3),
            domain_scores: domain_map(&[("visual_qa", 4)]),
            escalate_to: Some("neon-high".to_string()),
            strengths: vec![
                "visual-audit".into(),
                "multimodal".into(),
                "batch".into(),
                "implementation".into(),
            ],
            avoid_for: vec![],
            preconditions: vec!["Fast multimodal worker (~$2.40/task)".into()],
            notes: "Gemini 4 Hydrogen @ high: fast parallel worker and quick multimodal screenshot checks."
                .to_string(),
        },
        ModelProfile {
            id: "deepseek-flash-max".to_string(),
            runtime: "pi".to_string(),
            model: Some("deepseek-v4.1-flash".to_string()),
            effort: Some("max".to_string()),
            model_family: Some("deepseek".to_string()),
            cost_tier: "low".to_string(),
            speed_tier: "fast".to_string(),
            enabled: true,
            scores: axis_scores(3, 4, 4, 2, 3, 3, 3, 5),
            domain_scores: BTreeMap::new(),
            escalate_to: Some("astra-medium".to_string()),
            strengths: vec![
                "backend".into(),
                "implementation".into(),
                "deterministic".into(),
                "batch".into(),
                "cheap-batch".into(),
                "tests".into(),
                "cli".into(),
                "rust".into(),
                "refactor".into(),
            ],
            avoid_for: vec![
                "ui-design".into(),
                "aesthetics".into(),
                "open-ended-ui".into(),
                "architecture".into(),
            ],
            preconditions: vec![
                "Spec, file boundaries, and acceptance criteria must be explicit before dispatch"
                    .into(),
            ],
            notes: "DeepSeek V4.1 Flash (1214) @ max: ~$0.43/task, fast max thinking, top ROI for well-specified code & tests."
                .to_string(),
        },
        ModelProfile {
            id: "kimi-k31-max".to_string(),
            runtime: "pi".to_string(),
            model: Some("kimi-k3.1-pro".to_string()),
            effort: Some("max".to_string()),
            model_family: Some("moonshot-kimi".to_string()),
            cost_tier: "low".to_string(),
            speed_tier: "medium".to_string(),
            enabled: true,
            scores: axis_scores(4, 4, 4, 3, 3, 5, 4, 3),
            domain_scores: BTreeMap::new(),
            escalate_to: Some("astra-high".to_string()),
            strengths: vec![
                "long-context".into(),
                "documentation".into(),
                "backend".into(),
                "implementation".into(),
                "terminal".into(),
            ],
            avoid_for: vec!["open-ended-ui".into()],
            preconditions: vec!["Strong 1M dense document & Terminal-Bench 4.1 (~$2.94/task)".into()],
            notes: "Kimi K3.1 Pro @ max: dense 1M long-document comprehension and solid terminal execution."
                .to_string(),
        },
        ModelProfile {
            id: "opencode-default".to_string(),
            runtime: "opencode".to_string(),
            model: None,
            effort: None,
            model_family: Some("opencode".to_string()),
            cost_tier: "low".to_string(),
            speed_tier: "fast".to_string(),
            enabled: true,
            scores: axis_scores(3, 3, 4, 3, 3, 3, 3, 5),
            domain_scores: BTreeMap::new(),
            escalate_to: Some("astra-medium".to_string()),
            strengths: vec![
                "implementation".into(),
                "backend".into(),
                "batch".into(),
                "scripts".into(),
                "tests".into(),
            ],
            avoid_for: vec!["open-ended-ui".into()],
            preconditions: vec!["Provide concrete task scope and verification commands".into()],
            notes: "Fast general-purpose executor using OpenCode's configured default model."
                .to_string(),
        },
        ModelProfile {
            id: "cursor-default".to_string(),
            runtime: "cursor".to_string(),
            model: None,
            effort: None,
            model_family: Some("cursor".to_string()),
            cost_tier: "medium".to_string(),
            speed_tier: "fast".to_string(),
            enabled: true,
            scores: axis_scores(3, 4, 4, 4, 3, 3, 3, 4),
            domain_scores: BTreeMap::new(),
            escalate_to: Some("opus-high".to_string()),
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
    for (axis, &val) in &profile.scores {
        if !CAPABILITY_AXES.contains(&axis.as_str()) {
            bail!(
                "unknown capability axis '{}'; allowed axes: {}",
                axis,
                CAPABILITY_AXES.join(", ")
            );
        }
        if !(1..=5).contains(&val) {
            bail!("capability score '{}'={} must be in 1..=5", axis, val);
        }
    }
    for (dom, &val) in &profile.domain_scores {
        if dom.trim().is_empty() {
            bail!("domain score key must not be empty");
        }
        if !(1..=5).contains(&val) {
            bail!("domain score '{}'={} must be in 1..=5", dom, val);
        }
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

struct RoleRubric {
    canonical_name: &'static str,
    hard_gates: BTreeMap<String, u8>,
    weights: BTreeMap<String, f64>,
    avoid_tags: &'static [&'static str],
    prefer_heterogeneous: bool,
}

fn role_rubric(raw_role: &str) -> RoleRubric {
    let norm = raw_role.trim().to_ascii_lowercase().replace('_', "-");
    match norm.as_str() {
        "orchestrator" | "coordinator" | "planner" | "product-manager" | "pm" => RoleRubric {
            canonical_name: "orchestrator",
            hard_gates: BTreeMap::from([("architecture".into(), 4), ("communication".into(), 4)]),
            weights: BTreeMap::from([
                ("communication".into(), 3.0),
                ("architecture".into(), 2.5),
                ("context_multimodal".into(), 2.0),
                ("reasoning".into(), 1.5),
                ("cost_efficiency".into(), 1.0),
            ]),
            avoid_tags: &["user-facing-chat"],
            prefer_heterogeneous: false,
        },
        "architect" | "system-architect" | "backend-architect" | "tech-lead" => RoleRubric {
            canonical_name: "architect",
            hard_gates: BTreeMap::from([("architecture".into(), 4), ("reasoning".into(), 4)]),
            weights: BTreeMap::from([
                ("architecture".into(), 3.5),
                ("reasoning".into(), 2.5),
                ("execution".into(), 1.5),
                ("context_multimodal".into(), 1.5),
                ("communication".into(), 1.0),
                ("cost_efficiency".into(), 0.5),
            ]),
            avoid_tags: &["architecture"],
            prefer_heterogeneous: false,
        },
        "backend-complex" | "complex-backend" | "debugger" | "systems" => RoleRubric {
            canonical_name: "backend-complex",
            hard_gates: BTreeMap::from([("reasoning".into(), 4), ("execution".into(), 4)]),
            weights: BTreeMap::from([
                ("reasoning".into(), 3.5),
                ("execution".into(), 3.0),
                ("architecture".into(), 1.5),
                ("verification".into(), 1.0),
                ("cost_efficiency".into(), 1.0),
            ]),
            avoid_tags: &[],
            prefer_heterogeneous: false,
        },
        "backend-deterministic"
        | "backend"
        | "backend-engineer"
        | "deterministic"
        | "cheap-batch"
        | "tests"
        | "cli" => RoleRubric {
            canonical_name: "backend-deterministic",
            hard_gates: BTreeMap::from([("execution".into(), 4)]),
            weights: BTreeMap::from([
                ("cost_efficiency".into(), 4.5),
                ("execution".into(), 3.0),
                ("reasoning".into(), 1.0),
            ]),
            avoid_tags: &["cheap-batch", "routine-impl"],
            prefer_heterogeneous: false,
        },
        "frontend-ui" | "frontend" | "frontend-engineer" | "ui-designer" | "ui" | "design" => {
            RoleRubric {
                canonical_name: "frontend-ui",
                hard_gates: BTreeMap::from([("aesthetics".into(), 4), ("execution".into(), 4)]),
                weights: BTreeMap::from([
                    ("aesthetics".into(), 3.5),
                    ("execution".into(), 2.5),
                    ("context_multimodal".into(), 1.5),
                    ("architecture".into(), 1.0),
                    ("cost_efficiency".into(), 1.0),
                ]),
                avoid_tags: &["ui-design", "aesthetics", "open-ended-ui"],
                prefer_heterogeneous: false,
            }
        }
        "frontend-logic" => RoleRubric {
            canonical_name: "frontend-logic",
            hard_gates: BTreeMap::from([("execution".into(), 4)]),
            weights: BTreeMap::from([
                ("execution".into(), 3.0),
                ("cost_efficiency".into(), 3.0),
                ("reasoning".into(), 1.5),
                ("aesthetics".into(), 0.5),
            ]),
            avoid_tags: &["routine-impl"],
            prefer_heterogeneous: false,
        },
        "independent-verifier"
        | "verifier"
        | "evaluator"
        | "qa"
        | "reviewer"
        | "code-review"
        | "security-auditor"
        | "audit" => RoleRubric {
            canonical_name: "independent-verifier",
            hard_gates: BTreeMap::from([("verification".into(), 4)]),
            weights: BTreeMap::from([
                ("verification".into(), 3.5),
                ("reasoning".into(), 2.5),
                ("execution".into(), 1.5),
                ("context_multimodal".into(), 1.0),
                ("cost_efficiency".into(), 1.0),
            ]),
            avoid_tags: &[],
            prefer_heterogeneous: true,
        },
        "visual-verifier" | "ui-verifier" | "visual-qa" => RoleRubric {
            canonical_name: "visual-verifier",
            hard_gates: BTreeMap::from([
                ("verification".into(), 4),
                ("context_multimodal".into(), 4),
            ]),
            weights: BTreeMap::from([
                ("context_multimodal".into(), 3.0),
                ("verification".into(), 3.0),
                ("aesthetics".into(), 2.5),
                ("reasoning".into(), 1.0),
                ("cost_efficiency".into(), 0.5),
            ]),
            avoid_tags: &["ui-design", "aesthetics", "open-ended-ui"],
            prefer_heterogeneous: true,
        },
        "long-context-audit" | "long-context" | "migration" => RoleRubric {
            canonical_name: "long-context-audit",
            hard_gates: BTreeMap::from([("context_multimodal".into(), 4)]),
            weights: BTreeMap::from([
                ("context_multimodal".into(), 3.5),
                ("architecture".into(), 2.0),
                ("reasoning".into(), 2.0),
                ("cost_efficiency".into(), 1.5),
            ]),
            avoid_tags: &[],
            prefer_heterogeneous: false,
        },
        _ => RoleRubric {
            canonical_name: "general",
            hard_gates: BTreeMap::from([("execution".into(), 4)]),
            weights: BTreeMap::from([
                ("execution".into(), 3.0),
                ("reasoning".into(), 2.0),
                ("architecture".into(), 1.5),
                ("cost_efficiency".into(), 2.0),
            ]),
            avoid_tags: &[],
            prefer_heterogeneous: false,
        },
    }
}

fn infer_family(p: &ModelProfile) -> String {
    if let Some(f) = p
        .model_family
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return f.to_ascii_lowercase();
    }
    match p.runtime.as_str() {
        "claude" => "anthropic-claude".to_string(),
        "codex" => "openai-gpt".to_string(),
        "antigravity" => "google-gemini".to_string(),
        _ => p.runtime.clone(),
    }
}

/// Rank installed enabled `(model × effort)` profiles for a role using:
/// 1. Hard gates (`min_scores` + `avoid_for`) BEFORE weighted scoring,
/// 2. Weighted 8-axis capability average + optional sparse `domain_scores`,
/// 3. Heterogeneous model-family bonus for independent verification,
/// 4. Optional bounded empirical pass-rate feedback calibration (`ACRouter` pattern).
pub fn rank_profiles_for_role(
    profiles: &[EffectiveModelProfile],
    query: &RankQuery,
) -> RoleRankResult {
    let rubric = role_rubric(&query.role);
    let domain_key = query
        .domain
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase().replace('-', "_"));
    let exclude_family = query
        .exclude_family
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let mut ranked = Vec::new();
    let mut rejected = Vec::new();

    for entry in profiles {
        if !entry.installed || !entry.profile.enabled {
            continue;
        }
        let p = &entry.profile;
        let mut gate_failures = Vec::new();

        for (axis, &min_val) in &rubric.hard_gates {
            let actual = p.scores.get(axis).copied().unwrap_or(3);
            if actual < min_val {
                gate_failures.push(format!("{axis}={actual} < {min_val}"));
            }
        }
        for tag in rubric.avoid_tags {
            if p.avoid_for.iter().any(|av| av.eq_ignore_ascii_case(tag)) {
                gate_failures.push(format!("avoid_for contains '{tag}'"));
            }
        }

        let mut weighted_sum = 0.0f64;
        let mut weight_total = 0.0f64;
        for (axis, &w) in &rubric.weights {
            let actual = p.scores.get(axis).copied().unwrap_or(3) as f64;
            weighted_sum += actual * w;
            weight_total += w;
        }
        if let Some(ref dom) = domain_key {
            let dom_score = p.domain_scores.get(dom).copied().unwrap_or(2) as f64;
            weighted_sum += dom_score * 3.0;
            weight_total += 3.0;
        }

        let base_score = if weight_total > 0.0 {
            weighted_sum / weight_total
        } else {
            3.0
        };

        let fam = infer_family(p);
        let heterogeneous_bonus = match (&exclude_family, rubric.prefer_heterogeneous) {
            (Some(ex), _) if !fam.eq_ignore_ascii_case(ex) => 0.60,
            (Some(_), _) => -0.40,
            (None, _) => 0.0,
        };

        let empirical_delta = query
            .empirical
            .get(&p.id)
            .filter(|fb| fb.total() >= 2)
            .map(|fb| ((fb.pass_rate() - 0.70) * 1.0).clamp(-0.35, 0.35))
            .unwrap_or(0.0);

        let composite =
            ((base_score + heterogeneous_bonus + empirical_delta) * 100.0).round() / 100.0;

        let cand = RankedModelCandidate {
            profile_id: p.id.clone(),
            runtime: p.runtime.clone(),
            model: p.model.clone(),
            effort: p.effort.clone(),
            model_family: Some(fam),
            cost_tier: p.cost_tier.clone(),
            speed_tier: p.speed_tier.clone(),
            composite_score: composite,
            passed_hard_gates: gate_failures.is_empty(),
            gate_failures,
            heterogeneous_bonus,
            empirical_delta: (empirical_delta * 100.0).round() / 100.0,
            escalate_to: p.escalate_to.clone(),
            scores: p.scores.clone(),
            domain_scores: p.domain_scores.clone(),
            notes: p.notes.clone(),
        };

        if cand.passed_hard_gates {
            ranked.push(cand);
        } else {
            rejected.push(cand);
        }
    }

    let cmp = |a: &RankedModelCandidate, b: &RankedModelCandidate| {
        b.composite_score
            .partial_cmp(&a.composite_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| cost_rank(&a.cost_tier).cmp(&cost_rank(&b.cost_tier)))
            .then_with(|| a.profile_id.cmp(&b.profile_id))
    };
    ranked.sort_by(cmp);
    rejected.sort_by(cmp);

    RoleRankResult {
        role: rubric.canonical_name.to_string(),
        domain: domain_key,
        exclude_family,
        hard_gates: rubric.hard_gates,
        weights: rubric.weights,
        ranked,
        rejected,
    }
}

/// Find the next escalated `(model × effort)` profile for an existing profile ID.
pub fn escalated_profile<'a>(
    current_profile_id: &str,
    profiles: &'a [EffectiveModelProfile],
) -> Option<&'a EffectiveModelProfile> {
    let cur = profiles
        .iter()
        .find(|p| p.profile.id == current_profile_id)?;
    let next_id = cur.profile.escalate_to.as_deref()?;
    profiles
        .iter()
        .find(|p| p.profile.id == next_id && p.installed && p.profile.enabled)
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

/// Resolve concrete `(runtime, model, effort)` from explicit pins, capability hint
/// (profile ID, canonical role, or natural-language keywords), default runtime, or
/// the first installed enabled profile.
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
        let hint_lower = hint_trimmed.to_ascii_lowercase();

        // 1. Exact profile ID match always wins.
        if let Some(exact) = profiles.iter().find(|e| {
            e.installed && e.profile.enabled && e.profile.id.eq_ignore_ascii_case(&hint_lower)
        }) {
            let p = &exact.profile;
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
                reason: format!("matched exact profile '{}'", p.id),
            };
        }

        // 2. Canonical role match routes through the Pareto hard-gate ranker.
        let norm_role = hint_lower.replace('_', "-");
        if CANONICAL_ROLES.contains(&norm_role.as_str()) {
            let res = rank_profiles_for_role(
                profiles,
                &RankQuery {
                    role: norm_role.clone(),
                    ..Default::default()
                },
            );
            if let Some(top) = res.ranked.first() {
                return ResolvedModelTarget {
                    profile_id: Some(top.profile_id.clone()),
                    runtime: top.runtime.clone(),
                    model: explicit_model
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .or_else(|| top.model.clone()),
                    effort: explicit_effort
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .or_else(|| top.effort.clone()),
                    reason: format!(
                        "ranked #1 for role '{}' (profile={}, score={:.2})",
                        norm_role, top.profile_id, top.composite_score
                    ),
                };
            }
        }

        // 3. Free-form capability hint scoring with avoid_for penalty.
        let hint_tokens = tokenize(hint_trimmed);
        let mut best: Option<(i32, i32, &EffectiveModelProfile)> = None;

        for entry in profiles {
            if !entry.installed || !entry.profile.enabled {
                continue;
            }
            let p = &entry.profile;
            let mut score: i32 = 0;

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
                for (dom, &val) in &p.domain_scores {
                    if dom.contains(t) && val >= 4 {
                        score += 10;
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
        assert!(avail.len() >= 6);
        assert!(avail
            .iter()
            .all(|e| e.installed && (e.profile.runtime == "codex" || e.profile.runtime == "pi")));

        let all = load_effective_profiles(Some(&cfg), Some(&inst), true).unwrap();
        assert!(all.len() >= 14);
    }

    #[test]
    fn user_override_and_custom_merge_and_remove() {
        let dir = tempdir();
        let cfg = dir.path().join("model-profiles.json");
        let inst = all_installed();

        upsert_user_profile(
            Some(&cfg),
            ModelProfile {
                id: "deepseek-flash-max".into(),
                runtime: "pi".into(),
                model: Some("subswap-opencode-go/deepseek-v4.1-flash".into()),
                effort: Some("max".into()),
                model_family: Some("deepseek".into()),
                cost_tier: "low".into(),
                speed_tier: "fast".into(),
                enabled: true,
                scores: axis_scores(3, 4, 5, 2, 3, 3, 3, 5),
                domain_scores: BTreeMap::new(),
                escalate_to: Some("astra-medium".into()),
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
                model: Some("gpt-6.3-astra".into()),
                effort: Some("medium".into()),
                model_family: Some("openai-gpt".into()),
                cost_tier: "high".into(),
                speed_tier: "medium".into(),
                enabled: true,
                scores: axis_scores(4, 5, 5, 5, 4, 4, 3, 3),
                domain_scores: domain_map(&[("3d_graphics", 5)]),
                escalate_to: None,
                strengths: vec!["3d".into(), "blender".into()],
                avoid_for: vec![],
                preconditions: vec![],
                notes: "3D tasks".into(),
            },
        )
        .unwrap();

        let eff = load_effective_profiles(Some(&cfg), Some(&inst), false).unwrap();
        let pi = eff
            .iter()
            .find(|e| e.profile.id == "deepseek-flash-max")
            .unwrap();
        assert_eq!(pi.source, "user_override");
        assert_eq!(
            pi.profile.model.as_deref(),
            Some("subswap-opencode-go/deepseek-v4.1-flash")
        );

        let custom = eff
            .iter()
            .find(|e| e.profile.id == "my-3d-specialist")
            .unwrap();
        assert_eq!(custom.source, "user_custom");

        assert!(remove_user_profile(Some(&cfg), "my-3d-specialist").unwrap());
        assert!(!remove_user_profile(Some(&cfg), "nonexistent").unwrap());
    }

    #[test]
    fn pareto_ranker_enforces_hard_gates_domains_heterogeneity_and_empirical_feedback() {
        let dir = tempdir();
        let cfg = dir.path().join("model-profiles.json");
        let inst = all_installed();
        let eff = load_effective_profiles(Some(&cfg), Some(&inst), false).unwrap();

        // 1. Frontend UI hard gate must reject DeepSeek & Sol despite high ROI.
        let ui = rank_profiles_for_role(
            &eff,
            &RankQuery {
                role: "frontend-ui".into(),
                ..Default::default()
            },
        );
        assert!(ui
            .rejected
            .iter()
            .any(|c| c.profile_id == "deepseek-flash-max"));
        assert!(ui.rejected.iter().any(|c| c.profile_id == "sol-high"));
        assert!(ui.ranked.iter().all(|c| c.scores["aesthetics"] >= 4));

        // 2. Deterministic backend prefers high-ROI execution (deepseek-flash-max).
        let det = rank_profiles_for_role(
            &eff,
            &RankQuery {
                role: "backend-deterministic".into(),
                ..Default::default()
            },
        );
        assert_eq!(det.ranked[0].profile_id, "deepseek-flash-max");

        // 3. Orchestrator hard gate excludes low-communication models (Astra & Sol).
        let orch = rank_profiles_for_role(
            &eff,
            &RankQuery {
                role: "orchestrator".into(),
                ..Default::default()
            },
        );
        assert!(orch.rejected.iter().any(|c| c.profile_id == "astra-high"));
        assert!(orch.rejected.iter().any(|c| c.profile_id == "sol-high"));
        assert!(orch
            .ranked
            .iter()
            .all(|c| c.scores["communication"] >= 4 && c.scores["architecture"] >= 4));

        // 4. Independent verifier with exclude_family="openai-gpt" boosts non-OpenAI verifiers.
        let ver = rank_profiles_for_role(
            &eff,
            &RankQuery {
                role: "independent-verifier".into(),
                exclude_family: Some("openai-gpt".into()),
                ..Default::default()
            },
        );
        assert_ne!(ver.ranked[0].model_family.as_deref(), Some("openai-gpt"));
        assert!(ver.ranked[0].heterogeneous_bonus > 0.0);

        // 5. Sparse 3d_graphics domain bonus lifts Astra/Opus only when requested.
        let three_d = rank_profiles_for_role(
            &eff,
            &RankQuery {
                role: "frontend-ui".into(),
                domain: Some("3d_graphics".into()),
                ..Default::default()
            },
        );
        assert!(three_d.ranked[0].profile_id.starts_with("astra"));

        // 6. Escalation chain advances model × effort tier.
        let esc = escalated_profile("deepseek-flash-max", &eff).unwrap();
        assert_eq!(esc.profile.id, "astra-medium");
        let esc2 = escalated_profile("astra-medium", &eff).unwrap();
        assert_eq!(esc2.profile.id, "astra-high");

        // 7. Empirical feedback calibrates ranking when >= 2 verified runs exist.
        let mut empirical = HashMap::new();
        empirical.insert(
            "opus-high".to_string(),
            EmpiricalFeedback {
                passed: 5,
                rejected: 0,
            },
        );
        empirical.insert(
            "astra-high".to_string(),
            EmpiricalFeedback {
                passed: 0,
                rejected: 5,
            },
        );
        let calibrated = rank_profiles_for_role(
            &eff,
            &RankQuery {
                role: "architect".into(),
                empirical,
                ..Default::default()
            },
        );
        assert_eq!(calibrated.ranked[0].profile_id, "opus-high");
        assert!(calibrated.ranked[0].empirical_delta > 0.0);
    }

    #[test]
    fn resolve_target_respects_explicit_canonical_role_and_avoid_for_penalty() {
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

        let cheap = resolve_target(None, None, None, Some("backend-deterministic"), None, &eff);
        assert_eq!(cheap.profile_id.as_deref(), Some("deepseek-flash-max"));
        assert_eq!(cheap.runtime, "pi");
        assert_eq!(cheap.effort.as_deref(), Some("max"));

        let ui = resolve_target(None, None, None, Some("frontend-ui"), None, &eff);
        assert_ne!(ui.runtime, "pi");
    }

    #[test]
    fn rejects_dormant_or_unknown_runtime_and_out_of_range_scores() {
        let dir = tempdir();
        let cfg = dir.path().join("model-profiles.json");
        let res = upsert_user_profile(
            Some(&cfg),
            ModelProfile {
                id: "bad".into(),
                runtime: "kimi".into(),
                model: None,
                effort: None,
                model_family: None,
                cost_tier: "low".into(),
                speed_tier: "fast".into(),
                enabled: true,
                scores: BTreeMap::new(),
                domain_scores: BTreeMap::new(),
                escalate_to: None,
                strengths: vec![],
                avoid_for: vec![],
                preconditions: vec![],
                notes: "".into(),
            },
        );
        assert!(res.is_err());

        let bad_score = upsert_user_profile(
            Some(&cfg),
            ModelProfile {
                id: "bad-score".into(),
                runtime: "pi".into(),
                model: None,
                effort: None,
                model_family: None,
                cost_tier: "low".into(),
                speed_tier: "fast".into(),
                enabled: true,
                scores: BTreeMap::from([("execution".into(), 9)]),
                domain_scores: BTreeMap::new(),
                escalate_to: None,
                strengths: vec![],
                avoid_for: vec![],
                preconditions: vec![],
                notes: "".into(),
            },
        );
        assert!(bad_score.is_err());
    }
}
