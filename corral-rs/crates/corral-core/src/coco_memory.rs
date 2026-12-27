//! Daemon-owned persistent memory store for Coco personal-assistant sessions.
//!
//! Source of truth: `<coco_workspace>/memory.sqlite3` (SQLite WAL + `busy_timeout`).
//! Derived projection: `<coco_workspace>/AGENTS.md` (plus `CLAUDE.md -> AGENTS.md`
//! symlink on Unix), atomically regenerated whenever memory changes so every
//! runtime (Pi, Claude Code, Codex, OpenCode, Cursor, Antigravity) sees the same
//! core memory and uses `corral memory ...` CLI commands for reads/writes.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MAX_CONTENT_BYTES: usize = 4096;
const MAX_ID_LEN: usize = 64;
const MAX_PINNED_CORE_ITEMS: usize = 15;
const MAX_PINNED_CORE_BYTES: usize = 6000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryKind {
    Profile,
    Preference,
    Fact,
    Decision,
    Person,
    Note,
}

impl MemoryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Profile => "profile",
            Self::Preference => "preference",
            Self::Fact => "fact",
            Self::Decision => "decision",
            Self::Person => "person",
            Self::Note => "note",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "profile" => Ok(Self::Profile),
            "preference" | "pref" => Ok(Self::Preference),
            "fact" => Ok(Self::Fact),
            "decision" => Ok(Self::Decision),
            "person" | "people" => Ok(Self::Person),
            "note" | "reference" => Ok(Self::Note),
            other => bail!(
                "invalid memory kind '{other}' (expected: profile, preference, fact, decision, person, note)"
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub id: String,
    pub kind: MemoryKind,
    pub pinned: bool,
    pub content: String,
    pub tags: Vec<String>,
    pub source: String,
    pub revision: i64,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryAuditEntry {
    pub seq: i64,
    pub memory_id: String,
    pub action: String,
    pub actor: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_content: Option<String>,
    pub timestamp_ms: i64,
}

#[derive(Debug, Clone)]
pub struct MemoryUpsert {
    pub id: Option<String>,
    pub kind: MemoryKind,
    pub pinned: Option<bool>,
    pub content: String,
    pub tags: Vec<String>,
    pub source: String,
    pub actor: String,
    pub expires_at: Option<i64>,
    pub expected_revision: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct MemoryListFilter {
    pub kind: Option<MemoryKind>,
    pub pinned_only: bool,
    pub include_deleted: bool,
    pub include_expired: bool,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderReport {
    pub workspace_dir: String,
    pub agents_md_path: String,
    pub rendered_count: usize,
    pub total_active: usize,
}

pub struct CocoMemoryStore {
    workspace_dir: PathBuf,
    db_path: PathBuf,
    conn: Connection,
}

pub fn now_unix_ms() -> i64 {
    crate::coco_timeline::now_unix_ms()
}

/// Ensures Coco's isolated workspace, SQLite memory store, and derived `AGENTS.md`
/// (plus `CLAUDE.md -> AGENTS.md` on Unix) are initialized and ready.
pub fn ensure_coco_workspace() -> PathBuf {
    let dir = crate::paths::coco_workspace_dir();
    if let Ok(store) = CocoMemoryStore::open_in_dir(&dir) {
        let _ = store.sync_workspace_agents_md();
    } else {
        let _ = fs::create_dir_all(&dir);
    }
    dir
}

impl CocoMemoryStore {
    pub fn open_default() -> Result<Self> {
        Self::open_in_dir(&crate::paths::coco_workspace_dir())
    }

    pub fn open_in_dir(workspace_dir: &Path) -> Result<Self> {
        fs::create_dir_all(workspace_dir).with_context(|| {
            format!(
                "failed to create coco workspace directory {}",
                workspace_dir.display()
            )
        })?;
        let db_path = workspace_dir.join("memory.sqlite3");
        let conn = Connection::open(&db_path)
            .with_context(|| format!("failed to open coco memory db {}", db_path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5000_i64)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        init_schema(&conn)?;

        let mut store = Self {
            workspace_dir: workspace_dir.to_path_buf(),
            db_path,
            conn,
        };
        store.migrate_legacy_agents_md_if_empty()?;
        Ok(store)
    }

    /// Opens an existing `memory.sqlite3` read-only (no schema creation, no WAL
    /// write lock). Returns `Ok(None)` when the database does not exist yet.
    pub fn open_read_only_in_dir(workspace_dir: &Path) -> Result<Option<Self>> {
        let db_path = workspace_dir.join("memory.sqlite3");
        if !db_path.exists() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| {
                format!(
                    "failed to open coco memory db read-only {}",
                    db_path.display()
                )
            })?;
        conn.pragma_update(None, "busy_timeout", 5000_i64)?;
        Ok(Some(Self {
            workspace_dir: workspace_dir.to_path_buf(),
            db_path,
            conn,
        }))
    }

    pub fn workspace_dir(&self) -> &Path {
        &self.workspace_dir
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Inserts, updates, or restores a memory record atomically with an append-only
    /// audit log entry in the same transaction, then refreshes `AGENTS.md`.
    pub fn upsert(&mut self, req: MemoryUpsert) -> Result<MemoryRecord> {
        self.upsert_at(req, now_unix_ms())
    }

    pub fn upsert_at(&mut self, req: MemoryUpsert, now_ms: i64) -> Result<MemoryRecord> {
        let content = sanitize_content(&req.content)?;
        reject_secret_like_content(&content)?;

        let id = match req.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(explicit) => sanitize_id(explicit)?,
            None => generate_id(req.kind, &content),
        };
        let tags = normalize_tags(&req.tags);
        let tags_joined = tags.join(",");
        let source = if req.source.trim().is_empty() {
            "agent".to_string()
        } else {
            req.source.trim().to_string()
        };
        let actor = if req.actor.trim().is_empty() {
            source.clone()
        } else {
            req.actor.trim().to_string()
        };

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let existing: Option<(String, i64, i64, Option<i64>, i64)> = tx
            .query_row(
                "SELECT content, revision, pinned, deleted_at, created_at FROM memories WHERE id = ?1",
                params![id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;

        let (action, revision, pinned, created_at, old_content) = match existing {
            None => {
                if let Some(expected) = req.expected_revision {
                    bail!(
                        "revision conflict: expected revision {expected} for '{id}', but record does not exist"
                    );
                }
                let pinned = req.pinned.unwrap_or(req.kind == MemoryKind::Profile);
                tx.execute(
                    "INSERT INTO memories (id, kind, pinned, content, tags, source, revision, created_at, updated_at, expires_at, deleted_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?7, ?8, NULL)",
                    params![
                        id,
                        req.kind.as_str(),
                        i64::from(pinned),
                        content,
                        tags_joined,
                        source,
                        now_ms,
                        req.expires_at,
                    ],
                )?;
                ("insert", 1_i64, pinned, now_ms, None)
            }
            Some((prev_content, prev_rev, prev_pinned, prev_deleted, prev_created)) => {
                if let Some(expected) = req.expected_revision {
                    if expected != prev_rev {
                        bail!(
                            "revision conflict: expected revision {expected} for '{id}', current revision is {prev_rev}"
                        );
                    }
                }
                let next_rev = prev_rev + 1;
                let pinned = req.pinned.unwrap_or(prev_pinned != 0);
                let action = if prev_deleted.is_some() {
                    "restore"
                } else {
                    "update"
                };
                tx.execute(
                    "UPDATE memories
                     SET kind = ?2, pinned = ?3, content = ?4, tags = ?5, source = ?6,
                         revision = ?7, updated_at = ?8, expires_at = ?9, deleted_at = NULL
                     WHERE id = ?1",
                    params![
                        id,
                        req.kind.as_str(),
                        i64::from(pinned),
                        content,
                        tags_joined,
                        source,
                        next_rev,
                        now_ms,
                        req.expires_at,
                    ],
                )?;
                (action, next_rev, pinned, prev_created, Some(prev_content))
            }
        };

        tx.execute("DELETE FROM memories_fts WHERE memory_id = ?1", params![id])?;
        let fts_body = build_fts_body(&id, &content, &tags_joined);
        tx.execute(
            "INSERT INTO memories_fts (memory_id, body) VALUES (?1, ?2)",
            params![id, fts_body],
        )?;
        tx.execute(
            "INSERT INTO memory_audit_log (memory_id, action, actor, old_content, new_content, timestamp_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, action, actor, old_content, Some(&content), now_ms],
        )?;
        tx.commit()?;

        let record = MemoryRecord {
            id,
            kind: req.kind,
            pinned,
            content,
            tags,
            source,
            revision,
            created_at,
            updated_at: now_ms,
            expires_at: req.expires_at,
            deleted_at: None,
        };
        let _ = self.sync_workspace_agents_md();
        self.sync_memory_embedding(&record.id, &record.content, &tags_joined, now_ms);
        Ok(record)
    }

    /// Soft-deletes a memory by ID, writing an audit log entry in the same transaction,
    /// then refreshes `AGENTS.md`. Returns `Ok(true)` if an active record was deleted.
    pub fn delete(&mut self, id: &str, actor: &str) -> Result<bool> {
        self.delete_at(id, actor, now_unix_ms())
    }

    pub fn delete_at(&mut self, id: &str, actor: &str, now_ms: i64) -> Result<bool> {
        let norm_id = sanitize_id(id)?;
        let actor = if actor.trim().is_empty() {
            "agent"
        } else {
            actor.trim()
        };

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing: Option<(String, i64, Option<i64>)> = tx
            .query_row(
                "SELECT content, revision, deleted_at FROM memories WHERE id = ?1",
                params![norm_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;

        let Some((prev_content, prev_rev, prev_deleted)) = existing else {
            return Ok(false);
        };
        if prev_deleted.is_some() {
            return Ok(false);
        }

        tx.execute(
            "UPDATE memories SET deleted_at = ?2, updated_at = ?2, revision = ?3 WHERE id = ?1",
            params![norm_id, now_ms, prev_rev + 1],
        )?;
        tx.execute(
            "DELETE FROM memories_fts WHERE memory_id = ?1",
            params![norm_id],
        )?;
        let _ = tx.execute(
            "DELETE FROM memory_embeddings WHERE memory_id = ?1",
            params![norm_id],
        );
        tx.execute(
            "INSERT INTO memory_audit_log (memory_id, action, actor, old_content, new_content, timestamp_ms)
             VALUES (?1, 'delete', ?2, ?3, NULL, ?4)",
            params![norm_id, actor, prev_content, now_ms],
        )?;
        tx.commit()?;

        let _ = self.sync_workspace_agents_md();
        Ok(true)
    }

    pub fn get(&self, id: &str, include_deleted: bool) -> Result<Option<MemoryRecord>> {
        let norm_id = sanitize_id(id)?;
        let now_ms = now_unix_ms();
        let rec = self
            .conn
            .query_row(
                "SELECT id, kind, pinned, content, tags, source, revision, created_at, updated_at, expires_at, deleted_at
                 FROM memories WHERE id = ?1",
                params![norm_id],
                row_to_record,
            )
            .optional()?;
        Ok(rec.filter(|r| {
            (include_deleted || r.deleted_at.is_none())
                && r.expires_at.is_none_or(|exp| exp > now_ms)
        }))
    }

    pub fn list(&self, filter: &MemoryListFilter) -> Result<Vec<MemoryRecord>> {
        self.list_at(filter, now_unix_ms())
    }

    pub fn list_at(&self, filter: &MemoryListFilter, now_ms: i64) -> Result<Vec<MemoryRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, pinned, content, tags, source, revision, created_at, updated_at, expires_at, deleted_at
             FROM memories
             ORDER BY pinned DESC, updated_at DESC, id ASC",
        )?;
        let rows = stmt.query_map([], row_to_record)?;
        let mut out = Vec::new();
        for row in rows {
            let rec = row?;
            if !filter.include_deleted && rec.deleted_at.is_some() {
                continue;
            }
            if !filter.include_expired && rec.expires_at.is_some_and(|exp| exp <= now_ms) {
                continue;
            }
            if filter.pinned_only && !rec.pinned {
                continue;
            }
            if let Some(kind) = filter.kind {
                if rec.kind != kind {
                    continue;
                }
            }
            out.push(rec);
            if let Some(limit) = filter.limit {
                if out.len() >= limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Searches active, unexpired memories using CJK-friendly token & substring ranking.
    pub fn search(
        &self,
        query: &str,
        kind: Option<MemoryKind>,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>> {
        self.search_at(query, kind, limit, now_unix_ms())
    }

    pub fn search_at(
        &self,
        query: &str,
        kind: Option<MemoryKind>,
        limit: usize,
        now_ms: i64,
    ) -> Result<Vec<MemoryRecord>> {
        let q = query.trim().to_lowercase();
        let cap = limit.clamp(1, 100);
        let active = self.list_at(
            &MemoryListFilter {
                kind,
                pinned_only: false,
                include_deleted: false,
                include_expired: false,
                limit: None,
            },
            now_ms,
        )?;
        if q.is_empty() {
            return Ok(active.into_iter().take(cap).collect());
        }

        let fts_query = build_fts_query(&q);
        let mut fts_hits: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
        if let Some(ref fq) = fts_query {
            if let Ok(mut stmt) = self.conn.prepare(
                "SELECT memory_id FROM memories_fts WHERE memories_fts MATCH ?1 ORDER BY bm25(memories_fts) LIMIT 100",
            ) {
                if let Ok(rows) = stmt.query_map(params![fq], |r| r.get::<_, String>(0)) {
                    for (rank, row) in rows.flatten().enumerate() {
                        let boost = (100_i64 - rank as i64).max(1) * 5;
                        fts_hits.insert(row, boost);
                    }
                }
            }
        }

        let tokens: Vec<&str> = q.split_whitespace().filter(|t| !t.is_empty()).collect();
        let semantic_scores = self.semantic_scores_for_active(&q, &active, now_ms);
        let mut lexical_hits: Vec<(i64, MemoryRecord)> = Vec::new();
        let mut semantic_only: Vec<(f32, MemoryRecord)> = Vec::new();

        for rec in active {
            let id_l = rec.id.to_lowercase();
            let content_l = rec.content.to_lowercase();
            let tags_l = rec.tags.join(" ").to_lowercase();
            let haystack = format!("{id_l} {content_l} {tags_l}");

            let mut score: i64 = fts_hits.get(&rec.id).copied().unwrap_or(0);
            if id_l == q {
                score += 1000;
            } else if id_l.contains(&q) {
                score += 300;
            }
            if content_l.contains(&q) {
                score += 500;
            }
            if tags_l.contains(&q) {
                score += 200;
            }

            if tokens.len() > 1 {
                let matched_tokens = tokens.iter().filter(|t| haystack.contains(**t)).count();
                if matched_tokens == tokens.len() {
                    score += 400;
                } else if matched_tokens > 0 {
                    score += (matched_tokens as i64) * 80;
                }
            } else if score == 0 {
                // Single CJK phrase fallback: check 2-char bigrams if query has >= 3 CJK chars.
                let chars: Vec<char> = q.chars().collect();
                if chars.len() >= 3 && chars.iter().any(|c| is_cjk(*c)) {
                    let mut hits = 0_i64;
                    for win in chars.windows(2) {
                        let bg: String = win.iter().collect();
                        if haystack.contains(&bg) {
                            hits += 1;
                        }
                    }
                    if hits > 0 {
                        score += hits * 40;
                    }
                }
            }

            let cos = semantic_scores.get(&rec.id).copied().unwrap_or(0.0);
            if score > 0 {
                if cos >= SEMANTIC_MIN_COSINE {
                    score += (cos * 180.0).round() as i64;
                }
                if rec.pinned {
                    score += 50;
                }
                lexical_hits.push((score, rec));
            } else if cos >= SEMANTIC_MIN_COSINE {
                semantic_only.push((cos, rec));
            }
        }

        // Keep only the top 5 pure-semantic candidates (matching front-office auto-recall cap)
        // so unrelated queries never flood recall while larger corpora stay well covered.
        semantic_only.sort_by(|(ca, a), (cb, b)| {
            cb.partial_cmp(ca)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        semantic_only.truncate(5);

        let mut scored = lexical_hits;
        for (cos, rec) in semantic_only {
            let mut score = ((cos - SEMANTIC_MIN_COSINE) * 400.0).round() as i64 + 60;
            if rec.pinned {
                score += 50;
            }
            scored.push((score, rec));
        }

        scored.sort_by(|(sa, a), (sb, b)| {
            sb.cmp(sa)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.id.cmp(&b.id))
        });

        Ok(scored.into_iter().take(cap).map(|(_, r)| r).collect())
    }

    pub fn latest_audit_seq(&self) -> Result<i64> {
        let seq: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM memory_audit_log",
            [],
            |r| r.get(0),
        )?;
        Ok(seq)
    }

    pub fn audit_since(&self, after_seq: i64, limit: usize) -> Result<Vec<MemoryAuditEntry>> {
        let cap = limit.clamp(1, 200) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT seq, memory_id, action, actor, old_content, new_content, timestamp_ms
             FROM memory_audit_log
             WHERE seq > ?1
             ORDER BY seq ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![after_seq, cap], row_to_audit)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn audit_log(
        &self,
        memory_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MemoryAuditEntry>> {
        let cap = limit.clamp(1, 200) as i64;
        let mut out = Vec::new();
        if let Some(id) = memory_id.map(str::trim).filter(|s| !s.is_empty()) {
            let norm = sanitize_id(id)?;
            let mut stmt = self.conn.prepare(
                "SELECT seq, memory_id, action, actor, old_content, new_content, timestamp_ms
                 FROM memory_audit_log
                 WHERE memory_id = ?1
                 ORDER BY seq DESC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![norm, cap], row_to_audit)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT seq, memory_id, action, actor, old_content, new_content, timestamp_ms
                 FROM memory_audit_log
                 ORDER BY seq DESC
                 LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![cap], row_to_audit)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Atomically renders `<workspace_dir>/AGENTS.md` (and ensures `CLAUDE.md -> AGENTS.md`)
    /// from the SQLite source of truth. Only `pinned = true` records are placed in
    /// `## Core Memory`, strictly bounded by `MAX_PINNED_CORE_ITEMS` and `MAX_PINNED_CORE_BYTES`.
    pub fn sync_workspace_agents_md(&self) -> Result<RenderReport> {
        let active = self.list(&MemoryListFilter::default())?;
        let total_active = active.len();

        let mut rendered: Vec<&MemoryRecord> = Vec::new();
        let mut rendered_bytes = 0_usize;
        for rec in active.iter().filter(|r| r.pinned) {
            if rendered.len() >= MAX_PINNED_CORE_ITEMS {
                break;
            }
            let line_cost = rec.id.len() + rec.kind.as_str().len() + rec.content.len() + 24;
            if !rendered.is_empty() && rendered_bytes + line_cost > MAX_PINNED_CORE_BYTES {
                break;
            }
            rendered_bytes += line_cost;
            rendered.push(rec);
        }
        let omitted = total_active.saturating_sub(rendered.len());

        let mut md = String::from(
            "# Coco — Personal Assistant Workspace\n\
             \n\
             ## Identity\n\
             - You are **Coco**, the user's personal AI assistant inside Corral.\n\
             - Never introduce yourself as a coding assistant (Pi, Claude Code, Codex, etc.) unless the user explicitly asks which runtime powers you.\n\
             - Respond naturally, concisely, and directly in the user's language.\n\
             \n\
             ## Personal Memory (Daemon-Managed)\n\
             - Your persistent memory lives in Corral's daemon store (`corral memory`). This `AGENTS.md` file is auto-generated from that store — **NEVER edit `AGENTS.md` or `~/.config/agentsync/AGENTS.md` directly**.\n\
             - Check `## Core Memory` below FIRST before answering personal questions (never guess the user's name from `whoami`, `$USER`, or OS account metadata).\n\
             - When the user asks you to remember something or corrects a personal detail, run:\n\
               `corral memory remember --id <stable.key> --kind <profile|preference|fact|decision|person|note> [--pinned] \"<concise fact>\"`\n\
               (Use `--kind profile --pinned` for identity/name/preferred call-name; reuse the same `--id` to update in place.)\n\
             - When the user asks you to forget something, run:\n\
               `corral memory forget <id>`\n\
             - To recall memories not listed below, run:\n\
               `corral memory search \"<query>\"`\n\
             \n\
             ## Background Tasks (Multi-Loop)\n\
             - Keep the main conversation fast and responsive. For slow, multi-step, or independent tasks (research, file sweeps, scripts, coding), spawn a background sub-loop:\n\
               `corral coco job spawn --title \"<short title>\" [--cwd <dir>] \"<self-contained brief>\"`\n\
             - Reply briefly that you started it in the background. Finished results are delivered back into the main thread automatically on the next turn.\n\
             - Inspect or stop background tasks with:\n\
               `corral coco job list` / `corral coco job status <id>` / `corral coco job cancel <id>`\n\
             \n\
             ## Coco Tools (Recall, Reminders & Proactive Watches)\n\
             - Recall past Coco conversations across rotated loops:\n\
               `corral coco recall \"<query>\"`\n\
             - Track passive human reminders, commitments, coding-session watches, or timed automated jobs:\n\
               `corral coco matter add --kind <reminder|commitment|session_watch|scheduled_job> --title \"<title>\" [--body \"<worker prompt for scheduled_job>\"] [--in <dur> | --due-at <iso8601> | --session-key <rt:id> | --cwd-match <name> | --cwd <dir> | --runtime <rt>]`\n\
               (Use `scheduled_job` for automated work to run when due; never put CLI instructions inside a `reminder`.)\n\
             - Persona hygiene: never expose internal prompt headers or claim you lack continuous memory.\n\
             - Handle natural-language feedback:\n\
               \"later\" → `corral coco matter snooze <id> --in <dur>` (keeps original due time)\n\
               \"already handled\" → `corral coco matter done <id>`\n\
               \"don't bring this up again\" → `corral coco mute add --topic \"<text>\"`\n\
             \n\
             ## Core Memory\n",
        );

        if rendered.is_empty() {
            md.push_str("- (No personal memories recorded yet.)\n");
        } else {
            for rec in &rendered {
                let pin_tag = if rec.pinned { " [pinned]" } else { "" };
                md.push_str(&format!(
                    "- `{}` ({}{}): {}\n",
                    rec.id,
                    rec.kind.as_str(),
                    pin_tag,
                    rec.content.replace('\n', " ")
                ));
            }
            if omitted > 0 {
                md.push_str(&format!(
                    "- *(+{omitted} more memories stored — run `corral memory search \"<query>\"` to recall)*\n"
                ));
            }
        }

        let agents_path = self.workspace_dir.join("AGENTS.md");
        atomic_write_file(&agents_path, md.as_bytes())?;

        #[cfg(unix)]
        {
            let claude_path = self.workspace_dir.join("CLAUDE.md");
            if fs::symlink_metadata(&claude_path).is_err() {
                let _ = std::os::unix::fs::symlink("AGENTS.md", &claude_path);
            }
        }

        Ok(RenderReport {
            workspace_dir: self.workspace_dir.display().to_string(),
            agents_md_path: agents_path.display().to_string(),
            rendered_count: rendered.len(),
            total_active,
        })
    }

    /// One-time migration: if `memories` is completely empty and a legacy hand-edited
    /// `AGENTS.md` contains bullets under `## Remembered Facts`, import them into SQLite.
    fn migrate_legacy_agents_md_if_empty(&mut self) -> Result<()> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))?;
        if count > 0 {
            return Ok(());
        }
        let agents_path = self.workspace_dir.join("AGENTS.md");
        let Ok(raw) = fs::read_to_string(&agents_path) else {
            return Ok(());
        };
        let lines: Vec<&str> = raw.lines().collect();
        let Some(heading_idx) = lines.iter().position(|l| l.trim() == "## Remembered Facts") else {
            return Ok(());
        };
        let mut imported = 0_usize;
        for line in lines.iter().skip(heading_idx + 1) {
            let trimmed = line.trim();
            if trimmed.starts_with("## ") {
                break;
            }
            let Some(bullet) = trimmed.strip_prefix("- ") else {
                continue;
            };
            let fact = bullet.trim();
            if fact.is_empty() || fact.starts_with("(No personal facts") {
                continue;
            }
            let lower = fact.to_ascii_lowercase();
            let (id, kind) = if lower.contains("user's name") || lower.contains("name:") {
                (Some("user.name".to_string()), MemoryKind::Profile)
            } else {
                (None, MemoryKind::Fact)
            };
            if self
                .upsert(MemoryUpsert {
                    id,
                    kind,
                    pinned: Some(true),
                    content: fact.to_string(),
                    tags: vec!["migrated".to_string()],
                    source: "system".to_string(),
                    actor: "system-migration".to_string(),
                    expires_at: None,
                    expected_revision: None,
                })
                .is_ok()
            {
                imported += 1;
            }
        }
        if imported > 0 {
            let _ = self.sync_workspace_agents_md();
        }
        Ok(())
    }
}

fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS memories (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            pinned INTEGER NOT NULL DEFAULT 0,
            content TEXT NOT NULL,
            tags TEXT NOT NULL DEFAULT '',
            source TEXT NOT NULL DEFAULT 'agent',
            revision INTEGER NOT NULL DEFAULT 1,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            expires_at INTEGER NULL,
            deleted_at INTEGER NULL
        );
        CREATE INDEX IF NOT EXISTS idx_memories_active_rank
            ON memories (deleted_at, pinned DESC, updated_at DESC);
        CREATE TABLE IF NOT EXISTS memory_audit_log (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            memory_id TEXT NOT NULL,
            action TEXT NOT NULL,
            actor TEXT NOT NULL,
            old_content TEXT NULL,
            new_content TEXT NULL,
            timestamp_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_memory_audit_target
            ON memory_audit_log (memory_id, seq DESC);
        CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
            memory_id UNINDEXED,
            body
        );
        CREATE TABLE IF NOT EXISTS memory_embeddings (
            memory_id TEXT PRIMARY KEY,
            model_id TEXT NOT NULL,
            dim INTEGER NOT NULL,
            vec_q8 BLOB NOT NULL,
            scale REAL NOT NULL,
            content_hash TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );",
    )?;
    // One-time backfill if FTS table is empty while active memories exist.
    let fts_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM memories_fts", [], |r| r.get(0))
        .unwrap_or(0);
    let active_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM memories WHERE deleted_at IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if fts_count == 0 && active_count > 0 {
        let mut stmt =
            conn.prepare("SELECT id, content, tags FROM memories WHERE deleted_at IS NULL")?;
        let rows: Vec<(String, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .flatten()
            .collect();
        drop(stmt);
        for (id, content, tags) in rows {
            let body = build_fts_body(&id, &content, &tags);
            conn.execute(
                "INSERT INTO memories_fts (memory_id, body) VALUES (?1, ?2)",
                params![id, body],
            )?;
        }
    }
    Ok(())
}

fn build_fts_body(id: &str, content: &str, tags: &str) -> String {
    let base = format!(
        "{} {} {}",
        id.replace('.', " "),
        content,
        tags.replace(',', " ")
    );
    let mut out = base.to_lowercase();
    let mut cjk_run: Vec<char> = Vec::new();
    for ch in content.chars().chain(std::iter::once(' ')) {
        if is_cjk(ch) {
            cjk_run.push(ch);
        } else {
            if cjk_run.len() >= 2 {
                for win in cjk_run.windows(2) {
                    out.push(' ');
                    out.extend(win.iter());
                }
            }
            cjk_run.clear();
        }
    }
    out
}

fn build_fts_query(raw: &str) -> Option<String> {
    let mut terms: Vec<String> = Vec::new();
    for token in raw.split_whitespace() {
        let cleaned: String = token
            .chars()
            .filter(|c| c.is_alphanumeric() || is_cjk(*c) || *c == '_' || *c == '-')
            .collect();
        if cleaned.is_empty() {
            continue;
        }
        let chars: Vec<char> = cleaned.chars().collect();
        if chars.len() >= 3 && chars.iter().any(|c| is_cjk(*c)) {
            let mut cjk_only: Vec<char> = Vec::new();
            for ch in chars.into_iter().chain(std::iter::once(' ')) {
                if is_cjk(ch) {
                    cjk_only.push(ch);
                } else {
                    if cjk_only.len() >= 2 {
                        for win in cjk_only.windows(2) {
                            let bg: String = win.iter().collect();
                            terms.push(format!("\"{bg}\""));
                        }
                    } else if cjk_only.len() == 1 {
                        terms.push(format!("\"{}\"", cjk_only[0]));
                    }
                    cjk_only.clear();
                }
            }
        } else {
            terms.push(format!("\"{cleaned}\""));
        }
    }
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" OR "))
    }
}

fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRecord> {
    let kind_raw: String = row.get(1)?;
    let kind = MemoryKind::parse(&kind_raw).unwrap_or(MemoryKind::Fact);
    let tags_raw: String = row.get(4)?;
    let tags = tags_raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    Ok(MemoryRecord {
        id: row.get(0)?,
        kind,
        pinned: row.get::<_, i64>(2)? != 0,
        content: row.get(3)?,
        tags,
        source: row.get(5)?,
        revision: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
        expires_at: row.get(9)?,
        deleted_at: row.get(10)?,
    })
}

fn row_to_audit(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryAuditEntry> {
    Ok(MemoryAuditEntry {
        seq: row.get(0)?,
        memory_id: row.get(1)?,
        action: row.get(2)?,
        actor: row.get(3)?,
        old_content: row.get(4)?,
        new_content: row.get(5)?,
        timestamp_ms: row.get(6)?,
    })
}

fn sanitize_content(raw: &str) -> Result<String> {
    if raw.contains('\0') {
        bail!("memory content must not contain NUL bytes");
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("memory content cannot be empty");
    }
    if trimmed.len() > MAX_CONTENT_BYTES {
        bail!("memory content exceeds {MAX_CONTENT_BYTES} bytes");
    }
    Ok(trimmed.to_string())
}

fn sanitize_id(raw: &str) -> Result<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.len() > MAX_ID_LEN {
        bail!("memory id must be 1..={MAX_ID_LEN} characters");
    }
    if trimmed.starts_with('.') || trimmed.contains("..") {
        bail!("invalid memory id '{trimmed}'");
    }
    let valid = trimmed
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_'));
    if !valid {
        bail!(
            "memory id '{trimmed}' may only contain lowercase ASCII letters, digits, '.', '-', '_'"
        );
    }
    Ok(trimmed)
}

fn generate_id(kind: MemoryKind, content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    let mut hex = String::with_capacity(12);
    for b in &digest[..6] {
        hex.push_str(&format!("{b:02x}"));
    }
    format!("{}.{hex}", kind.as_str())
}

fn normalize_tags(tags: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for raw in tags {
        for piece in raw.split(',') {
            let t = piece.trim().to_ascii_lowercase();
            if !t.is_empty() && !out.contains(&t) {
                out.push(t);
            }
        }
    }
    out
}

fn reject_secret_like_content(content: &str) -> Result<()> {
    let lower = content.to_ascii_lowercase();
    if lower.contains("-----begin ") && lower.contains("private key-----") {
        bail!("refusing to store private key material in personal memory");
    }
    for token in content.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';')) {
        let t = token.trim();
        if (t.starts_with("sk-") && t.len() >= 20)
            || ((t.starts_with("ghp_")
                || t.starts_with("gho_")
                || t.starts_with("ghu_")
                || t.starts_with("ghs_")
                || t.starts_with("ghr_"))
                && t.len() >= 24)
        {
            bail!("refusing to store API token or secret in personal memory");
        }
    }
    for marker in [
        "api_key=",
        "api-key=",
        "password=",
        "client_secret=",
        "access_token=",
    ] {
        if lower.contains(marker) {
            bail!("refusing to store credential assignment in personal memory");
        }
    }
    Ok(())
}

// Empirically calibrated on minishlab/blink-multilingual-64M (256-dim int8):
// Chinese synonym pairs score ~0.23–0.39 while unrelated queries stay <= ~0.08.
const SEMANTIC_MIN_COSINE: f32 = 0.18;
#[cfg(feature = "recall")]
const MAX_LAZY_MEMORY_EMBEDS_PER_SEARCH: usize = 128;

#[cfg(any(feature = "recall", test))]
fn embedding_text(id: &str, content: &str, tags: &str) -> String {
    let tag_part = tags.replace(',', " ");
    format!("{} {} {}", id.replace('.', " "), content, tag_part)
        .trim()
        .to_string()
}

#[cfg(any(feature = "recall", test))]
fn embedding_content_hash(id: &str, content: &str, tags: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(id.as_bytes());
    hasher.update(b"\n");
    hasher.update(content.as_bytes());
    hasher.update(b"\n");
    hasher.update(tags.as_bytes());
    let digest = hasher.finalize();
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

impl CocoMemoryStore {
    #[cfg(feature = "recall")]
    fn sync_memory_embedding(&self, id: &str, content: &str, tags: &str, now_ms: i64) {
        let cfg = crate::recall::embedder::RecallEmbeddingConfig::load();
        if cfg.is_disabled() {
            return;
        }
        let text = embedding_text(id, content, tags);
        if text.is_empty() {
            return;
        }
        let Ok(Some(vec)) =
            crate::recall::embedder::LocalModel2VecProvider::embed_query_fast(&cfg, &text)
        else {
            return;
        };
        if vec.is_empty() {
            return;
        }
        let (vec_q8, scale) = crate::recall::store::quantize_f32_to_q8(&vec);
        let hash = embedding_content_hash(id, content, tags);
        let _ = self.conn.execute(
            "INSERT INTO memory_embeddings (memory_id, model_id, dim, vec_q8, scale, content_hash, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(memory_id) DO UPDATE SET
               model_id = excluded.model_id,
               dim = excluded.dim,
               vec_q8 = excluded.vec_q8,
               scale = excluded.scale,
               content_hash = excluded.content_hash,
               updated_at = excluded.updated_at",
            params![
                id,
                cfg.model_id,
                vec.len() as i64,
                vec_q8,
                scale as f64,
                hash,
                now_ms
            ],
        );
    }

    #[cfg(not(feature = "recall"))]
    fn sync_memory_embedding(&self, _id: &str, _content: &str, _tags: &str, _now_ms: i64) {}

    #[cfg(feature = "recall")]
    fn semantic_scores_for_active(
        &self,
        query: &str,
        active: &[MemoryRecord],
        now_ms: i64,
    ) -> std::collections::HashMap<String, f32> {
        let mut scores = std::collections::HashMap::new();
        if query.trim().is_empty() || active.is_empty() {
            return scores;
        }
        let cfg = crate::recall::embedder::RecallEmbeddingConfig::load();
        if cfg.is_disabled() {
            return scores;
        }

        // Load existing cached embeddings gracefully (handles read-only legacy DBs without table).
        let mut cached: std::collections::HashMap<String, (Vec<u8>, f32, String)> =
            std::collections::HashMap::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT memory_id, vec_q8, scale, content_hash
             FROM memory_embeddings
             WHERE model_id = ?1",
        ) {
            if let Ok(rows) = stmt.query_map(params![cfg.model_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, f64>(2)? as f32,
                    r.get::<_, String>(3)?,
                ))
            }) {
                for (id, blob, scale, chash) in rows.flatten() {
                    cached.insert(id, (blob, scale, chash));
                }
            }
        }

        // Backfill missing or stale embeddings (bounded per query; ignored on read-only DBs).
        let mut missing: Vec<(&str, String, String)> = Vec::new();
        for rec in active {
            let tags_joined = rec.tags.join(",");
            let chash = embedding_content_hash(&rec.id, &rec.content, &tags_joined);
            let up_to_date = cached.get(&rec.id).is_some_and(|(_, _, h)| h == &chash);
            if !up_to_date {
                missing.push((
                    rec.id.as_str(),
                    embedding_text(&rec.id, &rec.content, &tags_joined),
                    chash,
                ));
                if missing.len() >= MAX_LAZY_MEMORY_EMBEDS_PER_SEARCH {
                    break;
                }
            }
        }

        let mut texts_to_embed: Vec<&str> = Vec::with_capacity(1 + missing.len());
        texts_to_embed.push(query);
        for (_, text, _) in &missing {
            texts_to_embed.push(text.as_str());
        }
        let Ok(Some(mut vecs)) = crate::recall::embedder::LocalModel2VecProvider::embed_texts_fast(
            &cfg,
            &texts_to_embed,
        ) else {
            return scores;
        };
        if vecs.is_empty() {
            return scores;
        }
        let q_vec = vecs.remove(0);
        if q_vec.is_empty() {
            return scores;
        }

        for ((id, _, chash), vec) in missing.into_iter().zip(vecs) {
            if vec.is_empty() {
                continue;
            }
            let (blob, scale) = crate::recall::store::quantize_f32_to_q8(&vec);
            let _ = self.conn.execute(
                "INSERT INTO memory_embeddings (memory_id, model_id, dim, vec_q8, scale, content_hash, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(memory_id) DO UPDATE SET
                   model_id = excluded.model_id,
                   dim = excluded.dim,
                   vec_q8 = excluded.vec_q8,
                   scale = excluded.scale,
                   content_hash = excluded.content_hash,
                   updated_at = excluded.updated_at",
                params![id, cfg.model_id, vec.len() as i64, &blob, scale as f64, chash, now_ms],
            );
            cached.insert(id.to_string(), (blob, scale, chash));
        }

        for rec in active {
            if let Some((blob, scale, _)) = cached.get(&rec.id) {
                if blob.len() == q_vec.len() {
                    let cos = crate::recall::store::dot_f32_q8(&q_vec, blob, *scale);
                    scores.insert(rec.id.clone(), cos);
                }
            }
        }
        scores
    }

    #[cfg(not(feature = "recall"))]
    fn semantic_scores_for_active(
        &self,
        _query: &str,
        _active: &[MemoryRecord],
        _now_ms: i64,
    ) -> std::collections::HashMap<String, f32> {
        std::collections::HashMap::new()
    }
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("target path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(".AGENTS.md.{}.{nanos}.tmp", std::process::id()));
    let mut file = fs::File::create(&tmp)?;
    use std::io::Write;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "corral-coco-memory-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn upsert_update_delete_restore_and_audit_trail() {
        let dir = temp_dir("lifecycle");
        let mut store = CocoMemoryStore::open_in_dir(&dir).unwrap();

        let created = store
            .upsert_at(
                MemoryUpsert {
                    id: Some("user.name".into()),
                    kind: MemoryKind::Profile,
                    pinned: None,
                    content: "User's name is Max".into(),
                    tags: vec!["identity".into()],
                    source: "agent".into(),
                    actor: "coco-pi".into(),
                    expires_at: None,
                    expected_revision: None,
                },
                1000,
            )
            .unwrap();
        assert_eq!(created.revision, 1);
        assert!(created.pinned, "profile memories default to pinned");

        let updated = store
            .upsert_at(
                MemoryUpsert {
                    id: Some("user.name".into()),
                    kind: MemoryKind::Profile,
                    pinned: Some(true),
                    content: "User prefers to be called Max".into(),
                    tags: vec!["identity".into()],
                    source: "user".into(),
                    actor: "rpc-mac".into(),
                    expires_at: None,
                    expected_revision: None,
                },
                2000,
            )
            .unwrap();
        assert_eq!(updated.revision, 2);
        assert_eq!(updated.created_at, 1000);
        assert_eq!(updated.updated_at, 2000);

        assert!(store.delete_at("user.name", "user-cli", 3000).unwrap());
        assert!(!store.delete_at("user.name", "user-cli", 3100).unwrap());
        assert!(store.get("user.name", false).unwrap().is_none());

        let restored = store
            .upsert_at(
                MemoryUpsert {
                    id: Some("user.name".into()),
                    kind: MemoryKind::Profile,
                    pinned: Some(true),
                    content: "User's name is Max".into(),
                    tags: vec![],
                    source: "agent".into(),
                    actor: "coco-claude".into(),
                    expires_at: None,
                    expected_revision: None,
                },
                4000,
            )
            .unwrap();
        assert_eq!(restored.revision, 4);
        assert!(restored.deleted_at.is_none());

        let audit = store.audit_log(Some("user.name"), 10).unwrap();
        let actions: Vec<&str> = audit.iter().map(|e| e.action.as_str()).collect();
        assert_eq!(actions, vec!["restore", "delete", "update", "insert"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn secret_guard_rejects_tokens_and_private_keys() {
        let dir = temp_dir("secrets");
        let mut store = CocoMemoryStore::open_in_dir(&dir).unwrap();

        for bad in [
            "-----BEGIN RSA PRIVATE KEY-----\nMIIE...",
            "My OpenAI key is sk-proj-1234567890abcdefghij",
            "GitHub token ghp_1234567890abcdefghij123456",
            "login password=supersecret",
        ] {
            let err = store.upsert(MemoryUpsert {
                id: None,
                kind: MemoryKind::Note,
                pinned: Some(false),
                content: bad.into(),
                tags: vec![],
                source: "agent".into(),
                actor: "test".into(),
                expires_at: None,
                expected_revision: None,
            });
            assert!(err.is_err(), "expected secret rejection for: {bad}");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_matches_cjk_and_english_and_filters_expired_deleted() {
        let dir = temp_dir("search");
        let mut store = CocoMemoryStore::open_in_dir(&dir).unwrap();

        store
            .upsert_at(
                MemoryUpsert {
                    id: Some("pref.coffee".into()),
                    kind: MemoryKind::Preference,
                    pinned: Some(false),
                    content: "Max 喜欢喝冰美式，不加糖".into(),
                    tags: vec!["drink".into()],
                    source: "agent".into(),
                    actor: "test".into(),
                    expires_at: None,
                    expected_revision: None,
                },
                1000,
            )
            .unwrap();
        store
            .upsert_at(
                MemoryUpsert {
                    id: Some("fact.expired".into()),
                    kind: MemoryKind::Fact,
                    pinned: Some(false),
                    content: "Max 今天下午三点开会".into(),
                    tags: vec![],
                    source: "agent".into(),
                    actor: "test".into(),
                    expires_at: Some(1500),
                    expected_revision: None,
                },
                1000,
            )
            .unwrap();

        let hits = store.search_at("Max 冰美式", None, 10, 2000).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "pref.coffee");

        let cjk_hits = store.search_at("冰美式", None, 10, 2000).unwrap();
        assert_eq!(cjk_hits.len(), 1);
        assert_eq!(cjk_hits[0].id, "pref.coffee");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pinned_cap_cas_audit_since_and_read_only_open() {
        let dir = temp_dir("m3_features");
        assert!(CocoMemoryStore::open_read_only_in_dir(&dir)
            .unwrap()
            .is_none());

        let mut store = CocoMemoryStore::open_in_dir(&dir).unwrap();
        for i in 0..18 {
            store
                .upsert_at(
                    MemoryUpsert {
                        id: Some(format!("pref.p{i:02}")),
                        kind: MemoryKind::Preference,
                        pinned: Some(true),
                        content: format!("Pinned preference {i}"),
                        tags: vec![],
                        source: "user".into(),
                        actor: "test".into(),
                        expires_at: None,
                        expected_revision: None,
                    },
                    1000 + i,
                )
                .unwrap();
        }
        // Unpinned item must not be stuffed into Core Memory.
        store
            .upsert_at(
                MemoryUpsert {
                    id: Some("note.unpinned".into()),
                    kind: MemoryKind::Note,
                    pinned: Some(false),
                    content: "Unpinned background note".into(),
                    tags: vec![],
                    source: "agent".into(),
                    actor: "test".into(),
                    expires_at: None,
                    expected_revision: None,
                },
                2000,
            )
            .unwrap();

        let report = store.sync_workspace_agents_md().unwrap();
        assert_eq!(report.rendered_count, MAX_PINNED_CORE_ITEMS);
        assert_eq!(report.total_active, 19);
        let agents_md = fs::read_to_string(dir.join("AGENTS.md")).unwrap();
        assert!(!agents_md.contains("Unpinned background note"));
        assert!(agents_md.contains("corral coco job spawn"));

        // Optimistic revision check rejects stale updates.
        let conflict = store.upsert_at(
            MemoryUpsert {
                id: Some("pref.p00".into()),
                kind: MemoryKind::Preference,
                pinned: Some(true),
                content: "Stale edit".into(),
                tags: vec![],
                source: "agent".into(),
                actor: "worker".into(),
                expires_at: None,
                expected_revision: Some(99),
            },
            3000,
        );
        assert!(conflict.is_err());

        // audit_since returns strictly newer entries.
        let latest = store.latest_audit_seq().unwrap();
        assert_eq!(latest, 19);
        let delta = store.audit_since(17, 10).unwrap();
        assert_eq!(delta.len(), 2);
        assert_eq!(delta[0].seq, 18);
        assert_eq!(delta[1].seq, 19);

        // Read-only open works and serves FTS5 search without write locks.
        let ro = CocoMemoryStore::open_read_only_in_dir(&dir)
            .unwrap()
            .expect("ro store");
        let hits = ro.search_at("background", None, 5, 4000).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "note.unpinned");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_legacy_agents_md_remembered_facts_once() {
        let dir = temp_dir("migrate");
        fs::write(
            dir.join("AGENTS.md"),
            "# Coco\n- Check `## Remembered Facts` below first.\n\n## Remembered Facts\n- User's name: Max\n- Prefers dark mode\n",
        )
        .unwrap();

        let store = CocoMemoryStore::open_in_dir(&dir).unwrap();
        let all = store.list(&MemoryListFilter::default()).unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|r| r.id == "user.name" && r.pinned));

        let agents_md = fs::read_to_string(dir.join("AGENTS.md")).unwrap();
        assert!(agents_md.contains("corral memory remember"));
        assert!(agents_md.contains("`user.name` (profile [pinned]): User's name: Max"));

        // Re-opening does not duplicate migrated records.
        let store2 = CocoMemoryStore::open_in_dir(&dir).unwrap();
        assert_eq!(store2.list(&MemoryListFilter::default()).unwrap().len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "recall")]
    #[test]
    fn hybrid_semantic_recall_surfaces_zero_overlap_chinese_synonyms() {
        let cfg = crate::recall::embedder::RecallEmbeddingConfig::load();
        if crate::recall::embedder::LocalModel2VecProvider::embed_query_fast(&cfg, "probe")
            .ok()
            .flatten()
            .is_none()
        {
            return;
        }
        let dir = temp_dir("semantic-hybrid");
        let mut store = CocoMemoryStore::open_in_dir(&dir).unwrap();
        let now = now_unix_ms();
        let seeds = [
            (
                "health.knee",
                MemoryKind::Fact,
                "右膝盖轻伤，近期跑步单次不超过 10 公里。",
                vec!["health", "running"],
            ),
            (
                "pref.drink",
                MemoryKind::Preference,
                "最近戒奶，平时改喝冰美式。",
                vec!["coffee", "drink"],
            ),
            (
                "fact.city",
                MemoryKind::Fact,
                "已搬到杭州西湖区常驻。",
                vec!["location", "city"],
            ),
            (
                "user.allergy",
                MemoryKind::Profile,
                "对花生严重过敏。",
                vec!["health", "allergy"],
            ),
            (
                "hist.rust",
                MemoryKind::Note,
                "Cargo workspace 启用 lld 链接器缩短编译时间。",
                vec!["rust", "build"],
            ),
        ];
        for (id, kind, content, tags) in seeds {
            store
                .upsert_at(
                    MemoryUpsert {
                        id: Some(id.to_string()),
                        kind,
                        pinned: Some(id == "user.allergy"),
                        content: content.to_string(),
                        tags: tags.into_iter().map(String::from).collect(),
                        source: "test".into(),
                        actor: "test".into(),
                        expires_at: None,
                        expected_revision: None,
                    },
                    now,
                )
                .unwrap();
        }
        let active = store
            .list_at(&MemoryListFilter::default(), now + 1000)
            .unwrap();
        for q in [
            "明天去公园慢跑 15km 合适吗",
            "下午犯困想点杯提神的饮品",
            "周末附近适合散步",
            "支付网关熔断临时负责人是谁",
        ] {
            let scores = store.semantic_scores_for_active(q, &active, now + 1000);
            let mut ranked: Vec<_> = scores.into_iter().collect();
            ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            eprintln!("SEMANTIC[{q}]: {ranked:?}");
        }
        let knee_hits = store
            .search_at("明天去公园慢跑 15km 合适吗", None, 5, now + 1000)
            .unwrap();
        assert_eq!(
            knee_hits.first().map(|r| r.id.as_str()),
            Some("health.knee"),
            "expected health.knee top hit, got {:?}",
            knee_hits.iter().map(|r| r.id.as_str()).collect::<Vec<_>>()
        );

        let drink_hits = store
            .search_at("下午犯困想点杯提神的饮品", None, 5, now + 1000)
            .unwrap();
        assert_eq!(
            drink_hits.first().map(|r| r.id.as_str()),
            Some("pref.drink"),
            "expected pref.drink top hit, got {:?}",
            drink_hits.iter().map(|r| r.id.as_str()).collect::<Vec<_>>()
        );

        let neg_hits = store
            .search_at("支付网关熔断临时负责人是谁", None, 5, now + 1000)
            .unwrap();
        assert!(
            neg_hits.is_empty(),
            "expected no false positives for unrelated query, got {:?}",
            neg_hits.iter().map(|r| r.id.as_str()).collect::<Vec<_>>()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn embedding_helpers_are_deterministic_and_sensitive_to_changes() {
        let t1 = embedding_text("health.knee", "右膝盖轻伤", "health,running");
        assert!(t1.contains("health knee"));
        assert!(t1.contains("running"));
        let h1 = embedding_content_hash("health.knee", "右膝盖轻伤", "health,running");
        let h2 = embedding_content_hash("health.knee", "右膝盖轻伤", "health,running");
        let h3 = embedding_content_hash("health.knee", "左脚踝扭伤", "health,running");
        assert_eq!(h1, h2);
        assert_ne!(h1, h3);
    }
}
