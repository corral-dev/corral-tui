use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Agent,
    Shell,
    Gate,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct NodeAcceptance {
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub case_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct NodeTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability_hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    Fresh,
    Slot,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanNode {
    pub id: String,
    pub title: String,
    pub kind: NodeKind,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub goal: String,
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub outputs: Vec<String>,
    #[serde(default)]
    pub acceptance: NodeAcceptance,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<NodeTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_mode: Option<SessionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_slot: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub reset_session: bool,
}

impl PlanNode {
    /// Returns the effective reusable session slot name, or `None` when the node
    /// must run in a fresh isolated session.
    pub fn effective_slot(&self) -> Option<&str> {
        if self.session_mode == Some(SessionMode::Fresh) {
            return None;
        }
        self.session_slot
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    DependsOn,
    OnFail,
}

fn default_edge_kind() -> EdgeKind {
    EdgeKind::DependsOn
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanEdge {
    pub from: String,
    pub to: String,
    #[serde(default = "default_edge_kind")]
    pub kind: EdgeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanGraph {
    pub plan_id: String,
    pub title: String,
    pub repo_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initiator_session_ref: Option<String>,
    #[serde(default)]
    pub nodes: Vec<PlanNode>,
    #[serde(default)]
    pub edges: Vec<PlanEdge>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct E2eCase {
    pub id: String,
    pub node_id: String,
    #[serde(default = "default_category")]
    pub category: String,
    pub description: String,
    #[serde(default)]
    pub steps: Vec<String>,
    #[serde(default)]
    pub passes: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_evidence: Option<String>,
}

fn default_category() -> String {
    "functional".to_string()
}

impl PlanGraph {
    /// Validate node uniqueness, edge endpoints, and DAG acyclicity along `depends_on` edges.
    pub fn validate(&self) -> Result<()> {
        let mut ids = HashSet::new();
        for node in &self.nodes {
            if node.id.trim().is_empty() {
                bail!("plan contains a node with an empty id");
            }
            if !ids.insert(node.id.as_str()) {
                bail!("duplicate node id '{}'", node.id);
            }
            if let Some(slot) = node.session_slot.as_deref() {
                if slot.trim().is_empty() {
                    bail!("node '{}' has an empty session_slot", node.id);
                }
            }
            if node.session_mode == Some(SessionMode::Slot) && node.effective_slot().is_none() {
                bail!(
                    "node '{}' sets session_mode='slot' without a non-empty session_slot",
                    node.id
                );
            }
        }

        let mut indegree: HashMap<&str, usize> = ids.iter().map(|&id| (id, 0)).collect();
        let mut adj: HashMap<&str, Vec<&str>> = ids.iter().map(|&id| (id, Vec::new())).collect();

        for edge in &self.edges {
            if !ids.contains(edge.from.as_str()) {
                bail!("edge references missing source node '{}'", edge.from);
            }
            if !ids.contains(edge.to.as_str()) {
                bail!("edge references missing target node '{}'", edge.to);
            }
            if edge.from == edge.to {
                bail!("self-loop edge on node '{}'", edge.from);
            }
            if edge.kind == EdgeKind::DependsOn {
                adj.get_mut(edge.from.as_str())
                    .unwrap()
                    .push(edge.to.as_str());
                *indegree.get_mut(edge.to.as_str()).unwrap() += 1;
            }
        }

        let mut queue: VecDeque<&str> = indegree
            .iter()
            .filter_map(|(&id, &deg)| (deg == 0).then_some(id))
            .collect();
        let mut visited = 0usize;
        while let Some(u) = queue.pop_front() {
            visited += 1;
            if let Some(neighbors) = adj.get(u) {
                for &v in neighbors {
                    let deg = indegree.get_mut(v).unwrap();
                    *deg -= 1;
                    if *deg == 0 {
                        queue.push_back(v);
                    }
                }
            }
        }

        if visited != ids.len() {
            bail!("plan depends_on edges contain a cycle");
        }
        Ok(())
    }

    pub fn upstream_dependencies(&self, node_id: &str) -> Vec<String> {
        self.edges
            .iter()
            .filter(|e| e.kind == EdgeKind::DependsOn && e.to == node_id)
            .map(|e| e.from.clone())
            .collect()
    }

    pub fn downstream_dependents(&self, node_id: &str) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(node_id.to_string());
        let mut out = Vec::new();
        while let Some(curr) = queue.pop_front() {
            for edge in &self.edges {
                if edge.kind == EdgeKind::DependsOn
                    && edge.from == curr
                    && seen.insert(edge.to.clone())
                {
                    out.push(edge.to.clone());
                    queue.push_back(edge.to.clone());
                }
            }
        }
        out
    }

    pub fn on_fail_target(&self, node_id: &str) -> Option<(String, u32)> {
        self.edges
            .iter()
            .find(|e| e.kind == EdgeKind::OnFail && e.from == node_id)
            .map(|e| (e.to.clone(), e.max_retries.unwrap_or(3)))
    }
}
