use crate::schema::{E2eCase, NodeKind, PlanGraph};
use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use chrono::Utc;
use corral_core::model_profiles::EmpiricalFeedback;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
    AwaitingReview,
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
            Self::AwaitingReview => "awaiting_review",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "running" => Self::Running,
            "ci_gate" => Self::CiGate,
            "awaiting_review" => Self::AwaitingReview,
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
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_note: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanSessionRecord {
    pub plan_id: String,
    pub slot_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_node_id: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PlanSessionPatch<'a> {
    pub session_ref: Option<Option<&'a str>>,
    pub runtime: Option<Option<&'a str>>,
    pub model: Option<Option<&'a str>>,
    pub worktree_path: Option<Option<&'a str>>,
    pub worktree_branch: Option<Option<&'a str>>,
    pub busy_node_id: Option<Option<&'a str>>,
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
    #[serde(default)]
    pub plan_sessions: HashMap<String, PlanSessionRecord>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NodeArtifacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deliverable_md: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_md: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_md: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NodeRunPatch<'a> {
    pub retry_count: Option<u32>,
    pub session_ref: Option<&'a str>,
    pub run_id: Option<Option<&'a str>>,
    pub worktree_path: Option<&'a str>,
    pub last_error: Option<&'a str>,
    pub gate_note: Option<Option<&'a str>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlanNotificationEvent {
    pub id: i64,
    pub plan_id: String,
    pub kind: String,
    pub title: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initiator_session_ref: Option<String>,
    pub dedupe_key: String,
    pub created_at: f64,
}

pub struct PlanStore {
    root_dir: PathBuf,
    db_path: PathBuf,
}

impl PlanStore {
    pub fn default_root_dir() -> Result<PathBuf> {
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
        Ok(base.join("corral").join("plans"))
    }

    pub fn default_db_path() -> Option<PathBuf> {
        Self::default_root_dir()
            .ok()
            .map(|dir| dir.join("state.sqlite3"))
    }

    pub fn default_root() -> Result<Self> {
        Self::open(Self::default_root_dir()?)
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
                owner_pid INTEGER,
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
                run_id TEXT,
                worktree_path TEXT,
                last_error TEXT,
                gate_note TEXT,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (plan_id, node_id)
            );
            CREATE TABLE IF NOT EXISTS plan_sessions (
                plan_id TEXT NOT NULL,
                slot_id TEXT NOT NULL,
                session_ref TEXT,
                runtime TEXT,
                model TEXT,
                worktree_path TEXT,
                worktree_branch TEXT,
                busy_node_id TEXT,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (plan_id, slot_id)
            );
            CREATE TABLE IF NOT EXISTS plan_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                plan_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                title TEXT NOT NULL,
                body TEXT NOT NULL,
                initiator_session_ref TEXT,
                dedupe_key TEXT NOT NULL UNIQUE,
                created_at REAL NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_plan_events_created_at ON plan_events(created_at);
            CREATE TABLE IF NOT EXISTS profile_feedback (
                profile_id TEXT NOT NULL,
                role TEXT NOT NULL,
                passed INTEGER NOT NULL DEFAULT 0,
                rejected INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (profile_id, role)
            );",
        )?;
        Self::ensure_column(&conn, "plans", "owner_pid", "INTEGER")?;
        Self::ensure_column(&conn, "node_runs", "run_id", "TEXT")?;
        Self::ensure_column(&conn, "node_runs", "gate_note", "TEXT")?;
        Ok(())
    }

    fn ensure_column(conn: &Connection, table: &str, col: &str, col_type: &str) -> Result<()> {
        let pragma = format!("PRAGMA table_info({table})");
        let mut stmt = conn.prepare(&pragma)?;
        let cols: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if !cols.iter().any(|c| c == col) {
            let alter = format!("ALTER TABLE {table} ADD COLUMN {col} {col_type}");
            conn.execute(&alter, [])?;
        }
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

    pub fn set_plan_owner_pid(&self, plan_id: &str, pid: Option<u32>) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE plans SET owner_pid = ?1, updated_at = ?2 WHERE plan_id = ?3",
            params![pid.map(|p| p as i64), Utc::now().to_rfc3339(), plan_id],
        )?;
        Ok(())
    }

    /// Atomically claims the single-flight execution lock for `plan_id`.
    /// Returns `Ok(false)` when another live PID is actively running the plan.
    pub fn try_claim_plan_run(&self, plan_id: &str, pid: u32) -> Result<bool> {
        let conn = self.conn()?;
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let res = (|| -> Result<bool> {
            let row: Option<(String, Option<i64>)> = conn
                .query_row(
                    "SELECT status, owner_pid FROM plans WHERE plan_id = ?1",
                    params![plan_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((status_str, owner_pid_opt)) = row else {
                bail!("plan '{}' not found", plan_id);
            };
            if status_str == "running" {
                if let Some(existing_pid) = owner_pid_opt.and_then(|p| u32::try_from(p).ok()) {
                    if existing_pid != pid && is_pid_alive(existing_pid) {
                        return Ok(false);
                    }
                }
            }
            conn.execute(
                "UPDATE plans SET status = 'running', owner_pid = ?1, updated_at = ?2 WHERE plan_id = ?3",
                params![pid as i64, Utc::now().to_rfc3339(), plan_id],
            )?;
            Ok(true)
        })();
        match res {
            Ok(claimed) => {
                conn.execute_batch("COMMIT;")?;
                Ok(claimed)
            }
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(err)
            }
        }
    }

    /// Checks whether a live scheduler process currently owns `plan_id`.
    /// If `status == 'running'` with a dead `owner_pid`, recovers status to `blocked`.
    pub fn is_plan_actively_running(&self, plan_id: &str) -> Result<bool> {
        let conn = self.conn()?;
        let row: Option<(String, Option<i64>)> = conn
            .query_row(
                "SELECT status, owner_pid FROM plans WHERE plan_id = ?1",
                params![plan_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((status_str, owner_pid_opt)) = row else {
            bail!("plan '{}' not found", plan_id);
        };
        if status_str != "running" {
            return Ok(false);
        }
        if let Some(pid) = owner_pid_opt.and_then(|p| u32::try_from(p).ok()) {
            if is_pid_alive(pid) {
                return Ok(true);
            }
        }
        conn.execute(
            "UPDATE plans SET status = 'blocked', owner_pid = NULL, updated_at = ?1 WHERE plan_id = ?2",
            params![Utc::now().to_rfc3339(), plan_id],
        )?;
        Ok(false)
    }

    pub fn release_plan_run(&self, plan_id: &str, final_status: RunStatus) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE plans SET status = ?1, owner_pid = NULL, updated_at = ?2 WHERE plan_id = ?3",
            params![final_status.as_str(), Utc::now().to_rfc3339(), plan_id],
        )?;
        Ok(())
    }

    pub fn load_plan_sessions(&self, plan_id: &str) -> Result<HashMap<String, PlanSessionRecord>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT plan_id, slot_id, session_ref, runtime, model, worktree_path, worktree_branch, busy_node_id, updated_at
             FROM plan_sessions WHERE plan_id = ?1",
        )?;
        let rows = stmt.query_map(params![plan_id], |r| {
            Ok(PlanSessionRecord {
                plan_id: r.get(0)?,
                slot_id: r.get(1)?,
                session_ref: r.get(2)?,
                runtime: r.get(3)?,
                model: r.get(4)?,
                worktree_path: r.get(5)?,
                worktree_branch: r.get(6)?,
                busy_node_id: r.get(7)?,
                updated_at: r.get(8)?,
            })
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let rec = row?;
            map.insert(rec.slot_id.clone(), rec);
        }
        Ok(map)
    }

    pub fn get_plan_session(
        &self,
        plan_id: &str,
        slot_id: &str,
    ) -> Result<Option<PlanSessionRecord>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT plan_id, slot_id, session_ref, runtime, model, worktree_path, worktree_branch, busy_node_id, updated_at
             FROM plan_sessions WHERE plan_id = ?1 AND slot_id = ?2",
            params![plan_id, slot_id],
            |r| {
                Ok(PlanSessionRecord {
                    plan_id: r.get(0)?,
                    slot_id: r.get(1)?,
                    session_ref: r.get(2)?,
                    runtime: r.get(3)?,
                    model: r.get(4)?,
                    worktree_path: r.get(5)?,
                    worktree_branch: r.get(6)?,
                    busy_node_id: r.get(7)?,
                    updated_at: r.get(8)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn upsert_plan_session(
        &self,
        plan_id: &str,
        slot_id: &str,
        patch: PlanSessionPatch<'_>,
    ) -> Result<()> {
        let existing = self.get_plan_session(plan_id, slot_id)?;
        let session_ref = match patch.session_ref {
            Some(v) => v.map(str::to_string),
            None => existing.as_ref().and_then(|e| e.session_ref.clone()),
        };
        let runtime = match patch.runtime {
            Some(v) => v.map(str::to_string),
            None => existing.as_ref().and_then(|e| e.runtime.clone()),
        };
        let model = match patch.model {
            Some(v) => v.map(str::to_string),
            None => existing.as_ref().and_then(|e| e.model.clone()),
        };
        let worktree_path = match patch.worktree_path {
            Some(v) => v.map(str::to_string),
            None => existing.as_ref().and_then(|e| e.worktree_path.clone()),
        };
        let worktree_branch = match patch.worktree_branch {
            Some(v) => v.map(str::to_string),
            None => existing.as_ref().and_then(|e| e.worktree_branch.clone()),
        };
        let busy_node_id = match patch.busy_node_id {
            Some(v) => v.map(str::to_string),
            None => existing.as_ref().and_then(|e| e.busy_node_id.clone()),
        };
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO plan_sessions (plan_id, slot_id, session_ref, runtime, model, worktree_path, worktree_branch, busy_node_id, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(plan_id, slot_id) DO UPDATE SET
               session_ref = excluded.session_ref,
               runtime = excluded.runtime,
               model = excluded.model,
               worktree_path = excluded.worktree_path,
               worktree_branch = excluded.worktree_branch,
               busy_node_id = excluded.busy_node_id,
               updated_at = excluded.updated_at",
            params![
                plan_id,
                slot_id,
                session_ref,
                runtime,
                model,
                worktree_path,
                worktree_branch,
                busy_node_id,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }

    pub fn clear_slot_session_ref(&self, plan_id: &str, slot_id: &str) -> Result<()> {
        if slot_id == "initiator" {
            return Ok(());
        }
        self.upsert_plan_session(
            plan_id,
            slot_id,
            PlanSessionPatch {
                session_ref: Some(None),
                ..Default::default()
            },
        )
    }

    pub fn clear_slot_worktree(&self, plan_id: &str, slot_id: &str) -> Result<()> {
        self.upsert_plan_session(
            plan_id,
            slot_id,
            PlanSessionPatch {
                worktree_path: Some(None),
                worktree_branch: Some(None),
                ..Default::default()
            },
        )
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
            run_id,
            worktree_path,
            last_error,
            gate_note,
        } = patch;
        let conn = self.conn()?;
        let now = Utc::now().to_rfc3339();
        let existing: Option<(u32, Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT retry_count, run_id, gate_note FROM node_runs WHERE plan_id = ?1 AND node_id = ?2",
                params![plan_id, node_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let (current_retries, existing_run_id, existing_gate_note) =
            existing.unwrap_or((0, None, None));
        let retries = retry_count.unwrap_or(current_retries);
        let next_run_id = match run_id {
            Some(v) => v.map(str::to_string),
            None => existing_run_id,
        };
        let next_gate_note = match gate_note {
            Some(v) => v.map(str::to_string),
            None => existing_gate_note,
        };
        conn.execute(
            "INSERT INTO node_runs (plan_id, node_id, status, retry_count, session_ref, run_id, worktree_path, last_error, gate_note, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(plan_id, node_id) DO UPDATE SET
               status = excluded.status,
               retry_count = excluded.retry_count,
               session_ref = COALESCE(excluded.session_ref, node_runs.session_ref),
               run_id = excluded.run_id,
               worktree_path = COALESCE(excluded.worktree_path, node_runs.worktree_path),
               last_error = excluded.last_error,
               gate_note = excluded.gate_note,
               updated_at = excluded.updated_at",
            params![
                plan_id,
                node_id,
                status.as_str(),
                retries,
                session_ref,
                next_run_id,
                worktree_path,
                last_error,
                next_gate_note,
                now
            ],
        )?;
        Ok(())
    }

    pub fn load_node_runs(&self, plan_id: &str) -> Result<HashMap<String, NodeRunRecord>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT node_id, status, retry_count, session_ref, run_id, worktree_path, last_error, gate_note, updated_at
             FROM node_runs WHERE plan_id = ?1",
        )?;
        let rows = stmt.query_map(params![plan_id], |r| {
            let status_str: String = r.get(1)?;
            Ok(NodeRunRecord {
                node_id: r.get(0)?,
                status: NodeStatus::parse(&status_str),
                retry_count: r.get(2)?,
                session_ref: r.get(3)?,
                run_id: r.get(4)?,
                worktree_path: r.get(5)?,
                last_error: r.get(6)?,
                gate_note: r.get(7)?,
                updated_at: r.get(8)?,
            })
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let rec = row?;
            map.insert(rec.node_id.clone(), rec);
        }
        Ok(map)
    }

    pub fn reset_from_node(
        &self,
        plan_id: &str,
        node_id: &str,
        reset_sessions: bool,
    ) -> Result<Vec<String>> {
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
        let target_set: HashSet<&str> = targets.iter().map(String::as_str).collect();

        for id in &targets {
            self.upsert_node_run(
                plan_id,
                id,
                NodeStatus::Pending,
                NodeRunPatch {
                    retry_count: Some(0),
                    run_id: Some(None),
                    gate_note: Some(None),
                    ..Default::default()
                },
            )?;
        }

        // Reset bound E2E acceptance cases so stale passes cannot short-circuit reruns.
        let mut case_ids: HashSet<String> = HashSet::new();
        for node in &graph.nodes {
            if target_set.contains(node.id.as_str()) {
                for cid in &node.acceptance.case_ids {
                    case_ids.insert(cid.clone());
                }
            }
        }
        let mut cases = self.load_e2e_cases(plan_id)?;
        let mut cases_changed = false;
        for c in &mut cases {
            if (target_set.contains(c.node_id.as_str()) || case_ids.contains(&c.id))
                && (c.passes || c.last_evidence.is_some())
            {
                c.passes = false;
                c.last_evidence = None;
                cases_changed = true;
            }
        }
        if cases_changed {
            let summary = self.get_summary(plan_id)?;
            fs::write(
                Path::new(&summary.plan_dir).join("e2e_cases.json"),
                serde_json::to_string_pretty(&cases)?,
            )?;
        }

        if reset_sessions {
            let mut slots: HashSet<String> = HashSet::new();
            for node in &graph.nodes {
                if target_set.contains(node.id.as_str()) {
                    if let Some(slot) = node.effective_slot() {
                        if slot != "initiator" {
                            slots.insert(slot.to_string());
                        }
                    }
                }
            }
            for slot in slots {
                self.clear_slot_session_ref(plan_id, &slot)?;
            }
        }

        self.set_plan_status(plan_id, RunStatus::Draft)?;
        Ok(targets)
    }

    /// Approve a HITL `gate` node or a work node paused at `review_gate` (`awaiting_review`)
    /// so downstream nodes unlock.
    pub fn approve_gate(
        &self,
        plan_id: &str,
        node_id: &str,
        note: Option<&str>,
    ) -> Result<NodeRunRecord> {
        let graph = self.load_graph(plan_id)?;
        let node = graph
            .nodes
            .iter()
            .find(|n| n.id == node_id)
            .ok_or_else(|| anyhow!("node '{}' not found in plan '{}'", node_id, plan_id))?;
        let existing_runs = self.load_node_runs(plan_id)?;
        let is_awaiting = existing_runs
            .get(node_id)
            .is_some_and(|r| r.status == NodeStatus::AwaitingReview);
        if node.kind != NodeKind::Gate && !node.review_gate && !is_awaiting {
            bail!(
                "node '{}' is not a gate node or review_gate checkpoint",
                node_id
            );
        }
        let cleaned_note = note.map(str::trim).filter(|s| !s.is_empty());
        self.upsert_node_run(
            plan_id,
            node_id,
            NodeStatus::Passed,
            NodeRunPatch {
                last_error: None,
                gate_note: Some(cleaned_note),
                ..Default::default()
            },
        )?;
        let summary = self.get_summary(plan_id)?;
        if summary.status == RunStatus::Blocked {
            self.set_plan_status(plan_id, RunStatus::Draft)?;
        }
        let runs = self.load_node_runs(plan_id)?;
        runs.get(node_id)
            .cloned()
            .ok_or_else(|| anyhow!("failed to load updated gate record '{}'", node_id))
    }

    /// Reject a HITL `gate` node (routing to `on_fail`/upstream producers) or a work node
    /// paused at `review_gate` (routing directly back into the same node in-place),
    /// preserving producer session slots so the same worker iterates with the feedback.
    pub fn reject_gate(&self, plan_id: &str, node_id: &str, note: &str) -> Result<Vec<String>> {
        let feedback = note.trim();
        if feedback.is_empty() {
            bail!("rejecting a gate requires non-empty feedback note");
        }
        let graph = self.load_graph(plan_id)?;
        let node = graph
            .nodes
            .iter()
            .find(|n| n.id == node_id)
            .ok_or_else(|| anyhow!("node '{}' not found in plan '{}'", node_id, plan_id))?;
        let existing_runs = self.load_node_runs(plan_id)?;
        let is_awaiting = existing_runs
            .get(node_id)
            .is_some_and(|r| r.status == NodeStatus::AwaitingReview);
        if node.kind != NodeKind::Gate && !node.review_gate && !is_awaiting {
            bail!(
                "node '{}' is not a gate node or review_gate checkpoint",
                node_id
            );
        }

        let _ = self.write_node_artifact(plan_id, node_id, "audit.md", feedback);

        let rollback_roots: Vec<String> = if node.kind != NodeKind::Gate {
            // Work node with `review_gate`: iterate directly in-place on this same node & slot.
            vec![node_id.to_string()]
        } else if let Some((target, _)) = graph.on_fail_target(node_id) {
            vec![target]
        } else {
            let upstream = graph.upstream_dependencies(node_id);
            if upstream.is_empty() {
                vec![node_id.to_string()]
            } else {
                upstream
            }
        };

        let mut all_reset: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for root in &rollback_roots {
            for id in self.reset_from_node(plan_id, root, false)? {
                if seen.insert(id.clone()) {
                    all_reset.push(id);
                }
            }
        }

        let err_msg = if node.kind != NodeKind::Gate {
            format!(
                "Human review requested changes on '{}': {}",
                node.title, feedback
            )
        } else {
            format!("Gate '{}' requested changes: {}", node_id, feedback)
        };
        for root in &rollback_roots {
            self.upsert_node_run(
                plan_id,
                root,
                NodeStatus::Pending,
                NodeRunPatch {
                    retry_count: Some(0),
                    last_error: Some(&err_msg),
                    ..Default::default()
                },
            )?;
        }
        self.upsert_node_run(
            plan_id,
            node_id,
            NodeStatus::Pending,
            NodeRunPatch {
                last_error: Some(&err_msg),
                gate_note: Some(Some(feedback)),
                ..Default::default()
            },
        )?;
        Ok(all_reset)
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

    pub fn read_node_artifact(
        &self,
        plan_id: &str,
        node_id: &str,
        filename: &str,
    ) -> Option<String> {
        let summary = self.get_summary(plan_id).ok()?;
        let path = Path::new(&summary.plan_dir)
            .join("nodes")
            .join(node_id)
            .join(filename);
        fs::read_to_string(path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    pub fn record_profile_outcome(&self, profile_id: &str, role: &str, passed: bool) -> Result<()> {
        let pid = profile_id.trim();
        if pid.is_empty() {
            return Ok(());
        }
        let role_key = role.trim().to_ascii_lowercase();
        let role_norm = if role_key.is_empty() {
            "general".to_string()
        } else {
            role_key
        };
        let now = Utc::now().to_rfc3339();
        let (p_inc, r_inc) = if passed { (1i64, 0i64) } else { (0i64, 1i64) };
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO profile_feedback (profile_id, role, passed, rejected, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(profile_id, role) DO UPDATE SET
               passed = passed + excluded.passed,
               rejected = rejected + excluded.rejected,
               updated_at = excluded.updated_at",
            params![pid, role_norm, p_inc, r_inc, now],
        )?;
        Ok(())
    }

    pub fn load_profile_feedback(&self, role: &str) -> Result<HashMap<String, EmpiricalFeedback>> {
        let conn = self.conn()?;
        let role_norm = role.trim().to_ascii_lowercase();
        let mut out: HashMap<String, EmpiricalFeedback> = HashMap::new();
        let mut stmt = conn
            .prepare("SELECT profile_id, passed, rejected FROM profile_feedback WHERE role = ?1")?;
        let rows = stmt.query_map(params![role_norm], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?.max(0) as u32,
                r.get::<_, i64>(2)?.max(0) as u32,
            ))
        })?;
        for row in rows {
            let (pid, passed, rejected) = row?;
            out.insert(pid, EmpiricalFeedback { passed, rejected });
        }
        Ok(out)
    }

    pub fn record_notification_event(
        &self,
        plan_id: &str,
        kind: &str,
        title: &str,
        body: &str,
        initiator_session_ref: Option<&str>,
        dedupe_key: &str,
    ) -> Result<()> {
        let now_unix = Utc::now().timestamp_millis() as f64 / 1000.0;
        let conn = self.conn()?;
        conn.execute(
            "INSERT OR IGNORE INTO plan_events
                (plan_id, kind, title, body, initiator_session_ref, dedupe_key, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                plan_id,
                kind,
                title,
                body,
                initiator_session_ref,
                dedupe_key,
                now_unix
            ],
        )?;
        // Keep the outbox bounded to the latest 200 events.
        let _ = conn.execute(
            "DELETE FROM plan_events
             WHERE id NOT IN (SELECT id FROM plan_events ORDER BY id DESC LIMIT 200)",
            [],
        );
        Ok(())
    }

    pub fn list_recent_events_readonly_from(
        db_path: &Path,
        since_unix: f64,
    ) -> Vec<PlanNotificationEvent> {
        if !db_path.is_file() {
            return Vec::new();
        }
        let Ok(conn) = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) else {
            return Vec::new();
        };
        let _ = conn.busy_timeout(Duration::from_millis(500));
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, plan_id, kind, title, body, initiator_session_ref, dedupe_key, created_at
             FROM plan_events
             WHERE created_at >= ?1
             ORDER BY id ASC
             LIMIT 64",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(params![since_unix], |r| {
            Ok(PlanNotificationEvent {
                id: r.get(0)?,
                plan_id: r.get(1)?,
                kind: r.get(2)?,
                title: r.get(3)?,
                body: r.get(4)?,
                initiator_session_ref: r.get(5)?,
                dedupe_key: r.get(6)?,
                created_at: r.get(7)?,
            })
        }) else {
            return Vec::new();
        };
        rows.flatten().collect()
    }

    pub fn default_recent_events_readonly(since_unix: f64) -> Vec<PlanNotificationEvent> {
        Self::default_db_path()
            .map(|p| Self::list_recent_events_readonly_from(&p, since_unix))
            .unwrap_or_default()
    }

    pub fn snapshot(&self, plan_id: &str) -> Result<PlanSnapshot> {
        let summary = self.get_summary(plan_id)?;
        let graph = self.load_graph(plan_id)?;
        let plan_dir = Path::new(&summary.plan_dir);
        let repo_dir = Path::new(&graph.repo_path);
        let spec_md = fs::read_to_string(plan_dir.join("spec.md")).unwrap_or_default();
        let e2e_cases = self.load_e2e_cases(plan_id)?;
        let node_runs = self.load_node_runs(plan_id)?;
        let plan_sessions = self.load_plan_sessions(plan_id)?;
        let mut node_artifacts = HashMap::new();
        for node in &graph.nodes {
            let ndir = plan_dir.join("nodes").join(&node.id);
            let repo_ndir = repo_dir.join("nodes").join(&node.id);
            let raw_deliverable = fs::read_to_string(ndir.join("deliverable.md"))
                .ok()
                .or_else(|| fs::read_to_string(repo_ndir.join("deliverable.md")).ok())
                .filter(|s| !s.trim().is_empty());
            let deliverable_md = raw_deliverable
                .map(|md| inline_contained_markdown_images(&md, &ndir, plan_dir, repo_dir));
            let handoff_md = fs::read_to_string(ndir.join("handoff.md"))
                .ok()
                .or_else(|| fs::read_to_string(repo_ndir.join("handoff.md")).ok())
                .filter(|s| !s.trim().is_empty());
            let audit_md = fs::read_to_string(ndir.join("audit.md"))
                .ok()
                .filter(|s| !s.trim().is_empty());
            if deliverable_md.is_some() || handoff_md.is_some() || audit_md.is_some() {
                node_artifacts.insert(
                    node.id.clone(),
                    NodeArtifacts {
                        deliverable_md,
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
            plan_sessions,
        })
    }
}

const MAX_INLINE_IMAGE_BYTES: u64 = 512 * 1024;
const MAX_INLINE_IMAGES_PER_NODE: usize = 6;

fn image_mime_for_ext(ext: &str) -> Option<&'static str> {
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    }
}

/// Replaces local markdown image paths `![alt](target)` in `deliverable.md` with
/// `data:<mime>;base64,...` URIs when the target resolves safely inside `plan_dir`
/// or `repo_dir` and is within `MAX_INLINE_IMAGE_BYTES`, enabling Mac and remote
/// iPhone `WKWebView`s to render worker screenshots offline and over P2P/Relay.
pub(crate) fn inline_contained_markdown_images(
    markdown: &str,
    node_dir: &Path,
    plan_dir: &Path,
    repo_dir: &Path,
) -> String {
    let allowed_roots: Vec<PathBuf> = [plan_dir, repo_dir]
        .iter()
        .filter_map(|p| fs::canonicalize(p).ok())
        .collect();
    if allowed_roots.is_empty() {
        return markdown.to_string();
    }

    let mut out = String::with_capacity(markdown.len());
    let mut rest = markdown;
    let mut inlined_count = 0usize;

    while let Some(bang_idx) = rest.find("![") {
        out.push_str(&rest[..bang_idx]);
        let after_bang = &rest[bang_idx..];
        let Some(close_bracket) = after_bang.find("](") else {
            out.push_str(after_bang);
            return out;
        };
        let after_paren = &after_bang[close_bracket + 2..];
        let Some(close_paren) = after_paren.find(')') else {
            out.push_str(after_bang);
            return out;
        };
        let alt = &after_bang[2..close_bracket];
        let raw_target = after_paren[..close_paren].trim();
        let consumed = close_bracket + 2 + close_paren + 1;

        let mut replacement: Option<String> = None;
        if inlined_count < MAX_INLINE_IMAGES_PER_NODE
            && !raw_target.is_empty()
            && !raw_target.starts_with("data:")
            && !raw_target.starts_with("http://")
            && !raw_target.starts_with("https://")
        {
            let clean_target = raw_target
                .strip_prefix("file://")
                .unwrap_or(raw_target)
                .trim_matches(|c| c == '<' || c == '>' || c == '"' || c == '\'');
            let target_path = Path::new(clean_target);
            let candidates: Vec<PathBuf> = if target_path.is_absolute() {
                vec![target_path.to_path_buf()]
            } else {
                vec![
                    node_dir.join(target_path),
                    plan_dir.join(target_path),
                    repo_dir.join(target_path),
                ]
            };
            for cand in candidates {
                let Ok(canon) = fs::canonicalize(&cand) else {
                    continue;
                };
                if !allowed_roots.iter().any(|r| canon.starts_with(r)) {
                    continue;
                }
                let Some(ext) = canon.extension().and_then(|e| e.to_str()) else {
                    continue;
                };
                let Some(mime) = image_mime_for_ext(ext) else {
                    continue;
                };
                let Ok(meta) = fs::metadata(&canon) else {
                    continue;
                };
                if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_INLINE_IMAGE_BYTES {
                    continue;
                }
                if let Ok(bytes) = fs::read(&canon) {
                    let b64 = BASE64_STD.encode(bytes);
                    replacement = Some(format!("![{alt}](data:{mime};base64,{b64})"));
                    inlined_count += 1;
                    break;
                }
            }
        }

        if let Some(rep) = replacement {
            out.push_str(&rep);
        } else {
            out.push_str(&after_bang[..consumed]);
        }
        rest = &after_bang[consumed..];
    }
    out.push_str(rest);
    out
}

pub(crate) fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        false
    }
}
