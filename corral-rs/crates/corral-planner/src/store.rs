use crate::schema::{E2eCase, PlanGraph};
use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Draft,
    Running,
    Completed,
    Blocked,
    Aborted,
}

impl RunStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Blocked => "blocked",
            Self::Aborted => "aborted",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "running" => Self::Running,
            "completed" => Self::Completed,
            "blocked" => Self::Blocked,
            "aborted" => Self::Aborted,
            _ => Self::Draft,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    Pending,
    Running,
    CiGate,
    Passed,
    Failed,
    Blocked,
}

impl NodeStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::CiGate => "ci_gate",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "running" => Self::Running,
            "ci_gate" => Self::CiGate,
            "passed" => Self::Passed,
            "failed" => Self::Failed,
            "blocked" => Self::Blocked,
            _ => Self::Pending,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeRunRecord {
    pub node_id: String,
    pub status: NodeStatus,
    pub retry_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanSummary {
    pub plan_id: String,
    pub project_slug: String,
    pub title: String,
    pub repo_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initiator_session_ref: Option<String>,
    pub status: RunStatus,
    pub plan_dir: String,
    pub updated_at: String,
    #[serde(default)]
    pub node_count: usize,
    #[serde(default)]
    pub passed_nodes: usize,
    #[serde(default)]
    pub e2e_total: usize,
    #[serde(default)]
    pub e2e_passed: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanSnapshot {
    pub summary: PlanSummary,
    pub graph: PlanGraph,
    pub spec_md: String,
    pub e2e_cases: Vec<E2eCase>,
    pub node_runs: HashMap<String, NodeRunRecord>,
    pub node_artifacts: HashMap<String, NodeArtifacts>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NodeArtifacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_md: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_md: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NodeRunPatch<'a> {
    pub retry_count: Option<u32>,
    pub session_ref: Option<&'a str>,
    pub worktree_path: Option<&'a str>,
    pub last_error: Option<&'a str>,
}

pub struct PlanStore {
    root_dir: PathBuf,
    db_path: PathBuf,
}

impl PlanStore {
    pub fn default_root() -> Result<Self> {
        let base = std::env::var("XDG_CONFIG_HOME")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .map(|h| PathBuf::from(h).join(".config"))
            })
            .ok_or_else(|| anyhow!("unable to resolve HOME or XDG_CONFIG_HOME"))?;
        Self::open(base.join("corral").join("plans"))
    }

    pub fn open(root_dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&root_dir)
            .with_context(|| format!("create plans root {}", root_dir.display()))?;
        let db_path = root_dir.join("state.sqlite3");
        let store = Self { root_dir, db_path };
        store.init_schema()?;
        Ok(store)
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    fn conn(&self) -> Result<Connection> {
        let conn = Connection::open(&self.db_path)
            .with_context(|| format!("open sqlite {}", self.db_path.display()))?;
        conn.busy_timeout(Duration::from_secs(30))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Ok(conn)
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.conn()?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS plans (
                plan_id TEXT PRIMARY KEY,
                project_slug TEXT NOT NULL,
                title TEXT NOT NULL,
                repo_path TEXT NOT NULL,
                initiator_session_ref TEXT,
                status TEXT NOT NULL DEFAULT 'draft',
                plan_dir TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_plans_initiator ON plans(initiator_session_ref);
            CREATE TABLE IF NOT EXISTS node_runs (
                plan_id TEXT NOT NULL,
                node_id TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                retry_count INTEGER NOT NULL DEFAULT 0,
                session_ref TEXT,
                worktree_path TEXT,
                last_error TEXT,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (plan_id, node_id)
            );",
        )?;
        Ok(())
    }

    pub fn project_slug(repo_path: &str) -> String {
        let name = Path::new(repo_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("workspace");
        let slug: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        if slug.trim_matches('-').is_empty() {
            "workspace".to_string()
        } else {
            slug.trim_matches('-').to_string()
        }
    }

    pub fn plan_dir(&self, project_slug: &str, plan_id: &str) -> PathBuf {
        self.root_dir.join(project_slug).join(plan_id)
    }

    pub fn save_plan(
        &self,
        graph: &PlanGraph,
        spec_md: Option<&str>,
        e2e_cases: Option<&[E2eCase]>,
    ) -> Result<PlanSummary> {
        graph.validate()?;
        let slug = Self::project_slug(&graph.repo_path);
        let dir = self.plan_dir(&slug, &graph.plan_id);
        fs::create_dir_all(dir.join("nodes"))?;

        fs::write(dir.join("plan.json"), serde_json::to_string_pretty(graph)?)?;
        if let Some(spec) = spec_md {
            fs::write(dir.join("spec.md"), spec)?;
        } else if !dir.join("spec.md").exists() {
            fs::write(dir.join("spec.md"), format!("# {}\n", graph.title))?;
        }
        if let Some(cases) = e2e_cases {
            fs::write(
                dir.join("e2e_cases.json"),
                serde_json::to_string_pretty(cases)?,
            )?;
        } else if !dir.join("e2e_cases.json").exists() {
            fs::write(dir.join("e2e_cases.json"), "[]\n")?;
        }

        let now = Utc::now().to_rfc3339();
        let conn = self.conn()?;
        let existing_status: Option<String> = conn
            .query_row(
                "SELECT status FROM plans WHERE plan_id = ?1",
                params![graph.plan_id],
                |r| r.get(0),
            )
            .optional()?;
        let status = existing_status
            .as_deref()
            .map(RunStatus::parse)
            .unwrap_or(RunStatus::Draft);

        conn.execute(
            "INSERT INTO plans (plan_id, project_slug, title, repo_path, initiator_session_ref, status, plan_dir, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
             ON CONFLICT(plan_id) DO UPDATE SET
               title = excluded.title,
               repo_path = excluded.repo_path,
               initiator_session_ref = COALESCE(excluded.initiator_session_ref, plans.initiator_session_ref),
               updated_at = excluded.updated_at",
            params![
                graph.plan_id,
                slug,
                graph.title,
                graph.repo_path,
                graph.initiator_session_ref,
                status.as_str(),
                dir.to_string_lossy().to_string(),
                now
            ],
        )?;

        for node in &graph.nodes {
            conn.execute(
                "INSERT OR IGNORE INTO node_runs (plan_id, node_id, status, retry_count, updated_at)
                 VALUES (?1, ?2, 'pending', 0, ?3)",
                params![graph.plan_id, node.id, now],
            )?;
        }

        self.get_summary(&graph.plan_id)
    }

    fn populate_counts(&self, summary: &mut PlanSummary) {
        let dir = Path::new(&summary.plan_dir);
        let node_count = fs::read_to_string(dir.join("plan.json"))
            .ok()
            .and_then(|raw| serde_json::from_str::<PlanGraph>(&raw).ok())
            .map(|g| g.nodes.len())
            .unwrap_or(0);
        let passed_nodes = self
            .conn()
            .ok()
            .and_then(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM node_runs WHERE plan_id = ?1 AND status = 'passed'",
                    params![summary.plan_id],
                    |r| r.get::<_, i64>(0),
                )
                .ok()
            })
            .map(|n| n.max(0) as usize)
            .unwrap_or(0);
        let (e2e_total, e2e_passed) = fs::read_to_string(dir.join("e2e_cases.json"))
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<E2eCase>>(&raw).ok())
            .map(|cases| {
                let passed = cases.iter().filter(|c| c.passes).count();
                (cases.len(), passed)
            })
            .unwrap_or((0, 0));
        summary.node_count = node_count;
        summary.passed_nodes = passed_nodes;
        summary.e2e_total = e2e_total;
        summary.e2e_passed = e2e_passed;
    }

    pub fn get_summary(&self, plan_id: &str) -> Result<PlanSummary> {
        let conn = self.conn()?;
        let mut summary = conn
            .query_row(
                "SELECT plan_id, project_slug, title, repo_path, initiator_session_ref, status, plan_dir, updated_at
                 FROM plans WHERE plan_id = ?1",
                params![plan_id],
                |r| {
                    let status_str: String = r.get(5)?;
                    Ok(PlanSummary {
                        plan_id: r.get(0)?,
                        project_slug: r.get(1)?,
                        title: r.get(2)?,
                        repo_path: r.get(3)?,
                        initiator_session_ref: r.get(4)?,
                        status: RunStatus::parse(&status_str),
                        plan_dir: r.get(6)?,
                        updated_at: r.get(7)?,
                        node_count: 0,
                        passed_nodes: 0,
                        e2e_total: 0,
                        e2e_passed: 0,
                    })
                },
            )
            .with_context(|| format!("plan '{}' not found", plan_id))?;
        self.populate_counts(&mut summary);
        Ok(summary)
    }

    pub fn list_plans(&self, initiator_session_ref: Option<&str>) -> Result<Vec<PlanSummary>> {
        let conn = self.conn()?;
        let mut out = Vec::new();
        if let Some(session) = initiator_session_ref {
            let mut stmt = conn.prepare(
                "SELECT plan_id, project_slug, title, repo_path, initiator_session_ref, status, plan_dir, updated_at
                 FROM plans WHERE initiator_session_ref = ?1 ORDER BY updated_at DESC",
            )?;
            let rows = stmt.query_map(params![session], |r| {
                let status_str: String = r.get(5)?;
                Ok(PlanSummary {
                    plan_id: r.get(0)?,
                    project_slug: r.get(1)?,
                    title: r.get(2)?,
                    repo_path: r.get(3)?,
                    initiator_session_ref: r.get(4)?,
                    status: RunStatus::parse(&status_str),
                    plan_dir: r.get(6)?,
                    updated_at: r.get(7)?,
                    node_count: 0,
                    passed_nodes: 0,
                    e2e_total: 0,
                    e2e_passed: 0,
                })
            })?;
            for row in rows {
                let mut s = row?;
                self.populate_counts(&mut s);
                out.push(s);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT plan_id, project_slug, title, repo_path, initiator_session_ref, status, plan_dir, updated_at
                 FROM plans ORDER BY updated_at DESC",
            )?;
            let rows = stmt.query_map([], |r| {
                let status_str: String = r.get(5)?;
                Ok(PlanSummary {
                    plan_id: r.get(0)?,
                    project_slug: r.get(1)?,
                    title: r.get(2)?,
                    repo_path: r.get(3)?,
                    initiator_session_ref: r.get(4)?,
                    status: RunStatus::parse(&status_str),
                    plan_dir: r.get(6)?,
                    updated_at: r.get(7)?,
                    node_count: 0,
                    passed_nodes: 0,
                    e2e_total: 0,
                    e2e_passed: 0,
                })
            })?;
            for row in rows {
                let mut s = row?;
                self.populate_counts(&mut s);
                out.push(s);
            }
        }
        Ok(out)
    }

    pub fn load_graph(&self, plan_id: &str) -> Result<PlanGraph> {
        let summary = self.get_summary(plan_id)?;
        let raw = fs::read_to_string(Path::new(&summary.plan_dir).join("plan.json"))?;
        let graph: PlanGraph = serde_json::from_str(&raw)?;
        graph.validate()?;
        Ok(graph)
    }

    pub fn load_e2e_cases(&self, plan_id: &str) -> Result<Vec<E2eCase>> {
        let summary = self.get_summary(plan_id)?;
        let path = Path::new(&summary.plan_dir).join("e2e_cases.json");
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(path)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn set_case_result(
        &self,
        plan_id: &str,
        case_id: &str,
        passes: bool,
        evidence: Option<String>,
    ) -> Result<E2eCase> {
        let summary = self.get_summary(plan_id)?;
        let mut cases = self.load_e2e_cases(plan_id)?;
        let target = cases
            .iter_mut()
            .find(|c| c.id == case_id)
            .ok_or_else(|| anyhow!("e2e case '{}' not found in plan '{}'", case_id, plan_id))?;
        target.passes = passes;
        if evidence.is_some() {
            target.last_evidence = evidence;
        }
        let updated = target.clone();
        fs::write(
            Path::new(&summary.plan_dir).join("e2e_cases.json"),
            serde_json::to_string_pretty(&cases)?,
        )?;
        Ok(updated)
    }

    pub fn set_plan_status(&self, plan_id: &str, status: RunStatus) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE plans SET status = ?1, updated_at = ?2 WHERE plan_id = ?3",
            params![status.as_str(), Utc::now().to_rfc3339(), plan_id],
        )?;
        Ok(())
    }

    pub fn upsert_node_run(
        &self,
        plan_id: &str,
        node_id: &str,
        status: NodeStatus,
        patch: NodeRunPatch<'_>,
    ) -> Result<()> {
        let NodeRunPatch {
            retry_count,
            session_ref,
            worktree_path,
            last_error,
        } = patch;
        let conn = self.conn()?;
        let now = Utc::now().to_rfc3339();
        let current_retries: u32 = conn
            .query_row(
                "SELECT retry_count FROM node_runs WHERE plan_id = ?1 AND node_id = ?2",
                params![plan_id, node_id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let retries = retry_count.unwrap_or(current_retries);
        conn.execute(
            "INSERT INTO node_runs (plan_id, node_id, status, retry_count, session_ref, worktree_path, last_error, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(plan_id, node_id) DO UPDATE SET
               status = excluded.status,
               retry_count = excluded.retry_count,
               session_ref = COALESCE(excluded.session_ref, node_runs.session_ref),
               worktree_path = COALESCE(excluded.worktree_path, node_runs.worktree_path),
               last_error = excluded.last_error,
               updated_at = excluded.updated_at",
            params![
                plan_id,
                node_id,
                status.as_str(),
                retries,
                session_ref,
                worktree_path,
                last_error,
                now
            ],
        )?;
        Ok(())
    }

    pub fn load_node_runs(&self, plan_id: &str) -> Result<HashMap<String, NodeRunRecord>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT node_id, status, retry_count, session_ref, worktree_path, last_error, updated_at
             FROM node_runs WHERE plan_id = ?1",
        )?;
        let rows = stmt.query_map(params![plan_id], |r| {
            let status_str: String = r.get(1)?;
            Ok(NodeRunRecord {
                node_id: r.get(0)?,
                status: NodeStatus::parse(&status_str),
                retry_count: r.get(2)?,
                session_ref: r.get(3)?,
                worktree_path: r.get(4)?,
                last_error: r.get(5)?,
                updated_at: r.get(6)?,
            })
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let rec = row?;
            map.insert(rec.node_id.clone(), rec);
        }
        Ok(map)
    }

    pub fn reset_from_node(&self, plan_id: &str, node_id: &str) -> Result<Vec<String>> {
        let graph = self.load_graph(plan_id)?;
        if !graph.nodes.iter().any(|n| n.id == node_id) {
            return Err(anyhow!(
                "node '{}' not found in plan '{}'",
                node_id,
                plan_id
            ));
        }
        let mut targets = vec![node_id.to_string()];
        targets.extend(graph.downstream_dependents(node_id));
        for id in &targets {
            self.upsert_node_run(
                plan_id,
                id,
                NodeStatus::Pending,
                NodeRunPatch {
                    retry_count: Some(0),
                    ..Default::default()
                },
            )?;
        }
        self.set_plan_status(plan_id, RunStatus::Draft)?;
        Ok(targets)
    }

    pub fn write_node_artifact(
        &self,
        plan_id: &str,
        node_id: &str,
        filename: &str,
        content: &str,
    ) -> Result<PathBuf> {
        let summary = self.get_summary(plan_id)?;
        let dir = Path::new(&summary.plan_dir).join("nodes").join(node_id);
        fs::create_dir_all(&dir)?;
        let path = dir.join(filename);
        fs::write(&path, content)?;
        Ok(path)
    }

    pub fn snapshot(&self, plan_id: &str) -> Result<PlanSnapshot> {
        let summary = self.get_summary(plan_id)?;
        let graph = self.load_graph(plan_id)?;
        let spec_md =
            fs::read_to_string(Path::new(&summary.plan_dir).join("spec.md")).unwrap_or_default();
        let e2e_cases = self.load_e2e_cases(plan_id)?;
        let node_runs = self.load_node_runs(plan_id)?;
        let mut node_artifacts = HashMap::new();
        for node in &graph.nodes {
            let ndir = Path::new(&summary.plan_dir).join("nodes").join(&node.id);
            let handoff_md = fs::read_to_string(ndir.join("handoff.md")).ok();
            let audit_md = fs::read_to_string(ndir.join("audit.md")).ok();
            if handoff_md.is_some() || audit_md.is_some() {
                node_artifacts.insert(
                    node.id.clone(),
                    NodeArtifacts {
                        handoff_md,
                        audit_md,
                    },
                );
            }
        }
        Ok(PlanSnapshot {
            summary,
            graph,
            spec_md,
            e2e_cases,
            node_runs,
            node_artifacts,
        })
    }
}
