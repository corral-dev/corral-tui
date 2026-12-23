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
            | Self::CopyCorralId { available, .. } => *available,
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

#[derive(Clone, Debug, Default)]
pub struct NewSessionModalState {
    pub quick_starts: Vec<RecentCombo>,
    pub quick_cursor: Option<usize>,
    pub visible_qs_count: usize,
    pub project_filter: String,
    pub projects: Vec<(String, String)>, // (label, cwd)
    pub project_cursor: usize,
    pub runtimes: Vec<&'static str>,
    pub runtime_cursor: usize,
    pub column: u8, // 0 = filter/projects, 1 = runtimes
    pub custom_dir_mode: bool,
    pub custom_dir_input: String,
    pub custom_dir_error: Option<String>,
    pub dir_tree: Option<DirTreeState>,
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
