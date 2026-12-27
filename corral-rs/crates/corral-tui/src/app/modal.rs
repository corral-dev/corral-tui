//! Composable Modal Stack for overlays, pickers, session actions, and plugins.

use crate::infra::data::{RecentCombo, ToolCallItem};
use std::collections::HashSet;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub enum ActionChoice {
    Header(String),
    SwitchPaneMode {
        to_terminal: bool,
        available: bool,
        unavailable_text: Option<String>,
    },
    ExportJsonl,
    CopySession {
        available: bool,
        unavailable_text: Option<String>,
    },
    RestartSession {
        available: bool,
        unavailable_text: Option<String>,
    },
    CopyCorralId {
        corral_id: String,
        available: bool,
        unavailable_text: Option<String>,
    },
    CopySessionLink {
        link: String,
        available: bool,
        unavailable_text: Option<String>,
    },
    DeleteSession,
    NewFromHistory {
        runtime: String,
        same_assistant: bool,
    },
}

impl ActionChoice {
    pub fn is_selectable(&self) -> bool {
        match self {
            Self::Header(_) => false,
            Self::ExportJsonl | Self::DeleteSession | Self::NewFromHistory { .. } => true,
            Self::SwitchPaneMode { available, .. }
            | Self::CopySession { available, .. }
            | Self::RestartSession { available, .. }
            | Self::CopyCorralId { available, .. }
            | Self::CopySessionLink { available, .. } => *available,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchMatchLine {
    pub role: String,
    pub text: String,
    pub spans: Vec<[usize; 2]>,
}

#[derive(Clone, Debug)]
pub struct SearchHit {
    pub key: String,
    pub score: i32,
    pub title_indices: Vec<usize>,
    pub snippet: String,
    pub lines: Vec<SearchMatchLine>,
    pub total_hits: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginRowKind {
    Installed,
    Catalog,
    Path,
}

#[derive(Clone, Debug)]
pub struct PluginRow {
    pub kind: PluginRowKind,
    pub name: String,
    pub version: String,
    pub description: String,
    pub enabled: bool,
    pub commands: Vec<String>,
    pub status: String,
    pub entrypoint: String,
}

#[derive(Clone, Debug)]
pub struct DirTreeEntry {
    pub path: PathBuf,
    pub name: String,
    pub depth: usize,
    pub expanded: bool,
}

#[derive(Clone, Debug, Default)]
pub struct DirTreeState {
    pub root: PathBuf,
    pub entries: Vec<DirTreeEntry>,
    pub cursor: usize,
    pub expanded_dirs: HashSet<PathBuf>,
    pub focus_in_tree: bool,
}

impl DirTreeState {
    pub fn new(initial: PathBuf) -> Self {
        let root = if initial.is_dir() {
            initial
        } else {
            corral_core::paths::home_dir()
        };
        let mut expanded = HashSet::new();
        expanded.insert(root.clone());
        let mut st = Self {
            root,
            entries: Vec::new(),
            cursor: 0,
            expanded_dirs: expanded,
            focus_in_tree: false,
        };
        st.rebuild();
        st
    }

    pub fn rebuild(&mut self) {
        self.entries.clear();
        let root_name = self
            .root
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                let raw = self.root.to_string_lossy();
                if raw.is_empty() {
                    "/".to_string()
                } else {
                    raw.into_owned()
                }
            });
        let root_exp = self.expanded_dirs.contains(&self.root);
        self.entries.push(DirTreeEntry {
            path: self.root.clone(),
            name: root_name,
            depth: 0,
            expanded: root_exp,
        });
        if root_exp {
            let root = self.root.clone();
            self.push_children(&root, 1);
        }
        if self.cursor >= self.entries.len() {
            self.cursor = self.entries.len().saturating_sub(1);
        }
    }

    fn push_children(&mut self, dir: &std::path::Path, depth: usize) {
        if depth > 6 || self.entries.len() > 200 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        let mut dirs: Vec<(String, PathBuf)> = rd
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if !p.is_dir() {
                    return None;
                }
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    return None;
                }
                Some((name, p))
            })
            .collect();
        dirs.sort_by_key(|a| a.0.to_lowercase());
        for (name, path) in dirs.into_iter().take(64) {
            let expanded = self.expanded_dirs.contains(&path);
            self.entries.push(DirTreeEntry {
                path: path.clone(),
                name,
                depth,
                expanded,
            });
            if expanded {
                self.push_children(&path, depth + 1);
            }
        }
    }

    pub fn toggle_selected(&mut self) {
        if let Some(entry) = self.entries.get(self.cursor).cloned() {
            if !self.expanded_dirs.remove(&entry.path) {
                self.expanded_dirs.insert(entry.path);
            }
            self.rebuild();
        }
    }

    pub fn selected_path(&self) -> Option<&std::path::Path> {
        self.entries.get(self.cursor).map(|e| e.path.as_path())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchRuntimeChoice {
    pub id: String,
    pub base_runtime: String,
    pub label: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub is_custom: bool,
}

impl LaunchRuntimeChoice {
    pub fn builtin(id: &'static str) -> Self {
        Self {
            id: id.to_string(),
            base_runtime: id.to_string(),
            label: crate::core::theme::runtime_display_name(id).to_string(),
            model: None,
            effort: None,
            is_custom: false,
        }
    }

    pub fn detail_suffix(&self) -> Option<String> {
        let m = self.model.as_deref()?;
        match self.effort.as_deref() {
            Some(e) if !e.is_empty() => Some(format!("{m} · {e}")),
            _ => Some(m.to_string()),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CustomRuntimeStep {
    #[default]
    PickBase,
    PickModel,
    ConfirmName,
}

#[derive(Clone, Debug, Default)]
pub struct CustomRuntimeFormState {
    pub step: CustomRuntimeStep,
    pub editing_id: Option<String>,
    pub existing_ids: Vec<String>,
    pub base_runtimes: Vec<&'static str>,
    pub base_idx: usize,
    pub models: Vec<corral_core::model_switch::ModelOption>,
    pub model_filter: String,
    pub model_cursor: usize,
    /// `0` = Default (`None`), `1..=efforts.len()` = concrete effort.
    pub effort_cursor: usize,
    /// `0` = Filter/Models, `1` = Reasoning effort.
    pub model_column: u8,
    pub model: String,
    pub effort: Option<String>,
    pub id: String,
    pub id_manually_edited: bool,
    pub preserved_name: Option<String>,
    pub preserved_extra_args: Vec<String>,
    pub error: Option<String>,
}

impl CustomRuntimeFormState {
    pub fn new(
        base_runtimes: Vec<&'static str>,
        preferred_base: Option<&str>,
        existing_ids: Vec<String>,
    ) -> Self {
        let base_idx = preferred_base
            .and_then(|pref| base_runtimes.iter().position(|&b| b == pref))
            .unwrap_or(0);
        Self {
            step: CustomRuntimeStep::PickBase,
            base_runtimes,
            base_idx,
            existing_ids,
            id_manually_edited: false,
            ..Self::default()
        }
    }

    pub fn new_edit(
        base_runtimes: Vec<&'static str>,
        existing: &corral_core::custom_runtimes::CustomRuntime,
        existing_ids: Vec<String>,
    ) -> Self {
        let base_idx = base_runtimes
            .iter()
            .position(|&b| b == existing.base_runtime)
            .unwrap_or(0);
        let mut form = Self {
            step: CustomRuntimeStep::PickModel,
            editing_id: Some(existing.id.clone()),
            existing_ids,
            base_runtimes,
            base_idx,
            model: existing.model.clone(),
            effort: existing.effort.clone(),
            id: existing.id.clone(),
            id_manually_edited: true,
            preserved_name: existing.name.clone(),
            preserved_extra_args: existing.extra_args.clone(),
            ..Self::default()
        };
        form.models = corral_core::model_switch::get_catalog(form.base_runtime(), false);
        if let Some(pos) = form
            .models
            .iter()
            .position(|m| m.id.eq_ignore_ascii_case(&existing.model))
        {
            form.model_cursor = pos;
            if let Some(ref eff) = existing.effort {
                if let Some(epos) = form.models[pos]
                    .efforts
                    .iter()
                    .position(|e| e.eq_ignore_ascii_case(eff))
                {
                    form.effort_cursor = epos + 1;
                }
            }
        } else {
            form.model_filter = existing.model.clone();
            if let Some(ref eff) = existing.effort {
                let fallback = ["low", "medium", "high", "xhigh", "max"];
                if let Some(epos) = fallback.iter().position(|e| e.eq_ignore_ascii_case(eff)) {
                    form.effort_cursor = epos + 1;
                }
            }
        }
        form
    }

    pub fn base_runtime(&self) -> &'static str {
        self.base_runtimes
            .get(self.base_idx)
            .copied()
            .or_else(|| self.base_runtimes.first().copied())
            .unwrap_or("pi")
    }

    pub fn supports_effort(&self) -> bool {
        !matches!(self.base_runtime(), "cursor" | "opencode")
    }

    pub fn has_model_catalog(&self) -> bool {
        matches!(
            self.base_runtime(),
            "claude" | "codex" | "pi" | "antigravity"
        )
    }

    pub fn enter_pick_model(&mut self) {
        let base_changed = !self.model.is_empty() && self.editing_id.is_none();
        self.models = corral_core::model_switch::get_catalog(self.base_runtime(), false);
        self.model_filter.clear();
        self.model_cursor = 0;
        self.effort_cursor = 0;
        self.model_column = 0;
        if base_changed {
            self.model.clear();
            self.effort = None;
            self.id.clear();
            self.id_manually_edited = false;
        }
        self.error = None;
        self.step = CustomRuntimeStep::PickModel;
    }

    pub fn poll_catalog_if_empty(&mut self) -> bool {
        if self.step != CustomRuntimeStep::PickModel
            || !self.models.is_empty()
            || !self.has_model_catalog()
        {
            return false;
        }
        let fetched = corral_core::model_switch::get_catalog(self.base_runtime(), false);
        if fetched.is_empty() {
            return false;
        }
        self.models = fetched;
        if self.editing_id.is_some() && !self.model.is_empty() {
            if let Some(pos) = self
                .models
                .iter()
                .position(|m| m.id.eq_ignore_ascii_case(&self.model))
            {
                self.model_filter.clear();
                self.model_cursor = pos;
                if let Some(ref eff) = self.effort {
                    if let Some(epos) = self.models[pos]
                        .efforts
                        .iter()
                        .position(|e| e.eq_ignore_ascii_case(eff))
                    {
                        self.effort_cursor = epos + 1;
                    }
                }
            }
        }
        true
    }

    pub fn custom_filter_model(&self, filtered: &[usize]) -> Option<String> {
        let trimmed = self.model_filter.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') {
            return None;
        }
        let exact = filtered
            .iter()
            .filter_map(|&mi| self.models.get(mi))
            .any(|m| m.id.eq_ignore_ascii_case(trimmed));
        (!exact).then(|| trimmed.to_string())
    }

    pub fn effort_choices_for_current(&self, filtered: &[usize]) -> Vec<String> {
        if !self.supports_effort() {
            return Vec::new();
        }
        if let Some(&mi) = filtered.get(self.model_cursor) {
            if let Some(m) = self.models.get(mi) {
                return m.efforts.clone();
            }
        }
        if self.custom_filter_model(filtered).is_some() {
            return ["low", "medium", "high", "xhigh", "max"]
                .into_iter()
                .map(String::from)
                .collect();
        }
        Vec::new()
    }

    pub fn selected_model_id_for_cursor(&self, filtered: &[usize]) -> Option<String> {
        if let Some(&mi) = filtered.get(self.model_cursor) {
            return self.models.get(mi).map(|m| m.id.clone());
        }
        self.custom_filter_model(filtered)
    }

    pub fn commit_model_choice(&mut self, model_id: String, effort: Option<String>) {
        self.model = model_id;
        self.effort = if self.supports_effort() { effort } else { None };
        self.sync_suggested_id();
        self.error = None;
        self.step = CustomRuntimeStep::ConfirmName;
    }

    pub fn sync_suggested_id(&mut self) {
        if self.editing_id.is_some() || self.id_manually_edited {
            return;
        }
        self.id = corral_core::custom_runtimes::suggest_custom_runtime_id(
            self.base_runtime(),
            &self.model,
            self.effort.as_deref(),
            &self.existing_ids,
        );
    }

    /// Returns `true` when stepping back should close the wizard and return to NewSession.
    pub fn step_back(&mut self) -> bool {
        self.error = None;
        match self.step {
            CustomRuntimeStep::ConfirmName => {
                self.step = CustomRuntimeStep::PickModel;
                false
            }
            CustomRuntimeStep::PickModel => {
                if self.editing_id.is_some() {
                    true
                } else {
                    self.step = CustomRuntimeStep::PickBase;
                    false
                }
            }
            CustomRuntimeStep::PickBase => true,
        }
    }

    pub fn build_custom_runtime(&self) -> corral_core::custom_runtimes::CustomRuntime {
        corral_core::custom_runtimes::CustomRuntime {
            id: self.id.trim().to_ascii_lowercase(),
            name: self.preserved_name.clone(),
            base_runtime: self.base_runtime().to_string(),
            model: self.model.trim().to_string(),
            effort: if self.supports_effort() {
                self.effort.clone()
            } else {
                None
            },
            extra_args: self.preserved_extra_args.clone(),
            enabled: true,
        }
    }

    pub fn suggested_id_placeholder(&self) -> String {
        let suggested = corral_core::custom_runtimes::suggest_custom_runtime_id(
            self.base_runtime(),
            &self.model,
            self.effort.as_deref(),
            &self.existing_ids,
        );
        if suggested.is_empty() {
            "ds".to_string()
        } else {
            suggested
        }
    }

    pub fn command_preview(&self) -> String {
        let id = {
            let t = self.id.trim().to_ascii_lowercase();
            if t.is_empty() {
                "<id>".to_string()
            } else {
                t
            }
        };
        let base = self.base_runtime();
        let model = {
            let t = self.model.trim();
            if t.is_empty() {
                "<model>".to_string()
            } else {
                t.rsplit('/').next().unwrap_or(t).to_string()
            }
        };
        let mut parts = vec![base.to_string(), "--model".to_string(), model];
        if self.supports_effort() {
            if let Some(ref eff) = self.effort {
                let flag = match base {
                    "pi" => "--thinking",
                    "codex" => "effort=",
                    _ => "--effort",
                };
                if flag == "effort=" {
                    parts.push(format!("{flag}{eff}"));
                } else {
                    parts.push(flag.to_string());
                    parts.push(eff.clone());
                }
            }
        }
        parts.extend(self.preserved_extra_args.iter().cloned());
        format!("corral {id} → {}", parts.join(" "))
    }
}

#[derive(Clone, Debug, Default)]
pub struct NewSessionModalState {
    pub quick_starts: Vec<RecentCombo>,
    pub quick_cursor: Option<usize>,
    pub visible_qs_count: usize,
    pub project_filter: String,
    pub projects: Vec<(String, String)>, // (label, cwd)
    pub project_cursor: usize,
    pub runtimes: Vec<LaunchRuntimeChoice>,
    pub runtime_cursor: usize,
    pub column: u8, // 0 = filter/projects, 1 = runtimes
    pub custom_dir_mode: bool,
    pub custom_dir_input: String,
    pub custom_dir_error: Option<String>,
    pub dir_tree: Option<DirTreeState>,
    pub custom_runtime_form: Option<CustomRuntimeFormState>,
    pub error_msg: Option<String>,
}

#[derive(Clone, Debug)]
pub enum Modal {
    Search {
        query: String,
        hits: Vec<SearchHit>,
        cursor: usize,
        searching_disk: bool,
        total_matched: usize,
        index_progress: Option<(usize, usize)>,
    },
    NewSession(Box<NewSessionModalState>),
    Actions {
        choices: Vec<ActionChoice>,
        cursor: usize,
    },
    ConfirmDelete {
        target_keys: Vec<String>,
        group_name: Option<String>,
    },
    Plugins {
        rows: Vec<PluginRow>,
        cursor: usize,
        pending_remove: Option<String>,
        status: String,
    },
    AgentPicker {
        cursor: usize,
    },
    ProjectPicker {
        query: String,
        cursor: usize,
    },
    NewPaneMenu {
        cursor: usize,
    },
    Settings {
        cursor: usize,
    },
    LanguagePicker {
        cursor: usize,
    },
    Quotas {
        scroll: usize,
    },
    ToolActivity {
        tools: Vec<ToolCallItem>,
        cursor: usize,
        selected_idx: Option<usize>,
        detail_scroll: usize,
        max_detail_scroll: usize,
    },
    ModelPicker {
        session_key: String,
        runtime: String,
        models: Vec<corral_core::model_switch::ModelOption>,
        model_filter: String,
        model_cursor: usize,
        effort_cursor: usize,
        column: u8, // 0 = filter/models, 1 = reasoning efforts
        current_model: Option<String>,
        current_effort: Option<String>,
    },
    CocoMemory {
        records: Vec<corral_core::coco_memory::MemoryRecord>,
        query: String,
        cursor: usize,
        status: String,
    },
    CocoJobs {
        jobs: Vec<corral_core::coco_timeline::CocoJob>,
        cursor: usize,
        status: String,
    },
    ImageViewer {
        session_key: String,
        session_cwd: String,
        raw_ref: String,
        display_name: String,
        open_path: Option<PathBuf>,
    },
}

impl Modal {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Search { .. } => "Search",
            Self::NewSession(_) => "New session",
            Self::Actions { .. } => "Actions",
            Self::ConfirmDelete { .. } => "Delete",
            Self::Plugins { .. } => "Plugins",
            Self::AgentPicker { .. } => "Agent filter",
            Self::ProjectPicker { .. } => "Project filter",
            Self::NewPaneMenu { .. } => "New pane",
            Self::Settings { .. } => "Settings",
            Self::LanguagePicker { .. } => "Language",
            Self::Quotas { .. } => "Quotas",
            Self::ToolActivity { .. } => "ToolActivity",
            Self::ModelPicker { .. } => "ModelPicker",
            Self::CocoMemory { .. } => "CocoMemory",
            Self::CocoJobs { .. } => "CocoJobs",
            Self::ImageViewer { .. } => "Image",
        }
    }
}
