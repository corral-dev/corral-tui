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
    #[serde(default, skip_serializing_if = "is_false")]
    pub review_gate: bool,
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
        self.on_fail_targets(node_id).into_iter().next()
    }

    /// Return all `on_fail` targets originating from `node_id` (preserving edge order).
    pub fn on_fail_targets(&self, node_id: &str) -> Vec<(String, u32)> {
        self.edges
            .iter()
            .filter(|e| e.kind == EdgeKind::OnFail && e.from == node_id)
            .map(|e| (e.to.clone(), e.max_retries.unwrap_or(3)))
            .collect()
    }

    /// Return all nodes strictly between `start_id` and `end_id` along directed `depends_on` paths.
    /// Used so cross-layer `on_fail` rejections (`A -> B -> verify` rejecting back to `A`)
    /// cascade-reset stale intermediate nodes (`B`).
    pub fn intermediate_nodes_between(&self, start_id: &str, end_id: &str) -> Vec<String> {
        let mut forward = HashSet::new();
        let mut q = VecDeque::new();
        q.push_back(start_id.to_string());
        while let Some(curr) = q.pop_front() {
            for edge in &self.edges {
                if edge.kind == EdgeKind::DependsOn
                    && edge.from == curr
                    && forward.insert(edge.to.clone())
                {
                    q.push_back(edge.to.clone());
                }
            }
        }

        let mut backward = HashSet::new();
        q.push_back(end_id.to_string());
        while let Some(curr) = q.pop_front() {
            for edge in &self.edges {
                if edge.kind == EdgeKind::DependsOn
                    && edge.to == curr
                    && backward.insert(edge.from.clone())
                {
                    q.push_back(edge.from.clone());
                }
            }
        }

        let mut out: Vec<String> = forward
            .intersection(&backward)
            .filter(|id| id.as_str() != start_id && id.as_str() != end_id)
            .cloned()
            .collect();
        out.sort();
        out
    }

    /// Return all transitive upstream `depends_on` ancestors of `node_id`.
    pub fn upstream_ancestors(&self, node_id: &str) -> HashSet<String> {
        let mut seen = HashSet::new();
        let mut q = VecDeque::new();
        q.push_back(node_id.to_string());
        while let Some(curr) = q.pop_front() {
            for edge in &self.edges {
                if edge.kind == EdgeKind::DependsOn
                    && edge.to == curr
                    && seen.insert(edge.from.clone())
                {
                    q.push_back(edge.from.clone());
                }
            }
        }
        seen
    }

    /// Returns true if `node_id` has at least two downstream agent nodes that
    /// can execute concurrently (neither is a transitive `depends_on` ancestor
    /// of the other). Used so upstream single-node waves (e.g. `arch`) also
    /// execute in an isolated worktree and merge committed outputs into `HEAD`
    /// before downstream parallel worktrees branch off.
    pub fn has_downstream_parallel_agents(&self, node_id: &str) -> bool {
        let downstream_agents: Vec<String> = self
            .downstream_dependents(node_id)
            .into_iter()
            .filter(|id| {
                self.nodes
                    .iter()
                    .any(|n| n.id == *id && n.kind == NodeKind::Agent)
            })
            .collect();
        if downstream_agents.len() < 2 {
            return false;
        }
        let ancestors: HashMap<&str, HashSet<String>> = downstream_agents
            .iter()
            .map(|id| (id.as_str(), self.upstream_ancestors(id)))
            .collect();
        for i in 0..downstream_agents.len() {
            for j in (i + 1)..downstream_agents.len() {
                let a = downstream_agents[i].as_str();
                let b = downstream_agents[j].as_str();
                if !ancestors[a].contains(b) && !ancestors[b].contains(a) {
                    return true;
                }
            }
        }
        false
    }

    /// Non-blocking engineering metacognition diagnostics:
    /// 1. Every implementation plan should end with an independent acceptance-test node
    ///    (not sharing `session_slot` with any implementation node) wired with `on_fail`.
    /// 2. Backend implementation nodes should depend on an upstream architecture design node.
    pub fn lint_metacognition(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        let is_verifier = |n: &PlanNode| {
            let r = n.role.to_ascii_lowercase();
            let id = n.id.to_ascii_lowercase();
            n.kind == NodeKind::Agent
                && (r.contains("verif")
                    || r.contains("eval")
                    || r.contains("qa")
                    || r.contains("audit")
                    || r.contains("review")
                    || r.contains("test")
                    || id.contains("verif")
                    || id.contains("accept"))
        };
        let is_architect = |n: &PlanNode| {
            let r = n.role.to_ascii_lowercase();
            let id = n.id.to_ascii_lowercase();
            let t = n.title.to_ascii_lowercase();
            r.contains("architect")
                || id.contains("arch")
                || t.contains("architect")
                || t.contains("架构")
        };
        let is_backend_impl = |n: &PlanNode| {
            let r = n.role.to_ascii_lowercase();
            let id = n.id.to_ascii_lowercase();
            n.kind == NodeKind::Agent
                && !is_architect(n)
                && !is_verifier(n)
                && (r.contains("backend") || id.starts_with("backend"))
        };

        let agent_nodes: Vec<&PlanNode> = self
            .nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Agent)
            .collect();
        let verifiers: Vec<&PlanNode> = agent_nodes
            .iter()
            .copied()
            .filter(|n| is_verifier(n))
            .collect();
        let producers: Vec<&PlanNode> = agent_nodes
            .iter()
            .copied()
            .filter(|n| !is_verifier(n))
            .collect();

        if !producers.is_empty() && verifiers.is_empty() {
            warnings.push(
                "missing independent acceptance-test agent node (expected at least one fresh verifier node with on_fail edges back to producers)".to_string(),
            );
        }

        let producer_slots: HashSet<&str> = producers
            .iter()
            .filter_map(|n| n.effective_slot())
            .collect();
        for v in &verifiers {
            if let Some(slot) = v.effective_slot() {
                if producer_slots.contains(slot) {
                    warnings.push(format!(
                        "verifier node '{}' shares session_slot '{}' with a producer node; independent acceptance must run in a fresh or isolated slot",
                        v.id, slot
                    ));
                }
            }
            if !producers.is_empty() && self.on_fail_targets(&v.id).is_empty() {
                warnings.push(format!(
                    "verifier node '{}' has no on_fail edge back to an implementation node",
                    v.id
                ));
            }
        }

        for node in &producers {
            if is_backend_impl(node) {
                let ancestors = self.upstream_ancestors(&node.id);
                let has_arch = self
                    .nodes
                    .iter()
                    .any(|cand| ancestors.contains(&cand.id) && is_architect(cand));
                if !has_arch {
                    warnings.push(format!(
                        "backend implementation node '{}' has no upstream architecture design dependency",
                        node.id
                    ));
                }
            }
        }

        warnings
    }
}
