//! Agent-oriented hybrid session recall engine (`corral recall`).
//!
//! Combines:
//! 1. **CJK + Code Dual-Stream FTS5 BM25** (`tokenizer.rs` + `store.rs`)
//! 2. **Local-first Pure-Rust Multilingual Static Vectors** (`embedder.rs`, `model2vec-rs` + int8 quantization)
//! 3. **Turn-Pair Semantic Chunker + Pitfall Signal Detector** (`chunker.rs`)
//! 4. **Query-Adaptive Gated RRF + MaxSim + Recency/Pitfall Scoring** (`ranker.rs`)
//!
//! Derived state lives in `~/.cache/corral/agent-search-v1.sqlite3` (WAL, single-writer,
//! `SQLITE_OPEN_READ_ONLY` for query paths). Consumes cleaned session transcripts from
//! `~/.cache/corral/search-index.sqlite3` (never duplicates SeshKit runtime parsers).

pub mod chunker;
pub mod embedder;
pub mod ranker;
pub mod store;
pub mod tokenizer;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::paths;
use crate::search_index::IndexedEntry;
use crate::snapshot::{load_titles, SidebarSnapshot};

use self::chunker::{chunk_session_lines, compact_snippet};
use self::embedder::{EmbeddingProvider, LocalModel2VecProvider, RecallEmbeddingConfig};
use self::ranker::{apply_post_modifiers, fuse_rankings, RankOptions};
use self::store::{
    now_unix_secs, quantize_f32_to_q8, RecallIndexStats, RecallSessionRecord, RecallStore,
};
use self::tokenizer::{build_fts5_query, classify_query};

/// Search execution mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecallMode {
    /// Combines FTS5 BM25 + local semantic vectors via query-adaptive RRF.
    /// Gracefully degrades to `Lexical` if vectors are not yet built.
    Hybrid,
    /// Pure CJK+Code FTS5 BM25 (zero vector scan).
    Lexical,
    /// Pure dense semantic similarity scan.
    Semantic,
}

impl RecallMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hybrid => "hybrid",
            Self::Lexical => "lexical",
            Self::Semantic => "semantic",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "hybrid" | "auto" => Some(Self::Hybrid),
            "lexical" | "bm25" | "keyword" => Some(Self::Lexical),
            "semantic" | "dense" | "vector" => Some(Self::Semantic),
            _ => None,
        }
    }
}

/// Query parameters for `RecallEngine::search`.
#[derive(Clone, Debug)]
pub struct RecallQuery {
    pub query: String,
    pub mode: RecallMode,
    pub top: usize,
    pub chunks_per_session: usize,
    pub runtime: Option<String>,
    pub project: Option<String>,
    pub since_ts: Option<i64>,
    pub until_ts: Option<i64>,
    pub pitfalls: bool,
}

impl Default for RecallQuery {
    fn default() -> Self {
        Self {
            query: String::new(),
            mode: RecallMode::Hybrid,
            top: 8,
            chunks_per_session: 2,
            runtime: None,
            project: None,
            since_ts: None,
            until_ts: None,
            pitfalls: false,
        }
    }
}

/// A matched chunk excerpt within a recalled session.
#[derive(Clone, Debug, Serialize)]
pub struct RecallChunkHit {
    pub chunk_index: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub role_summary: String,
    pub has_pitfall: bool,
    pub snippet: String,
}

/// A recalled session ranked for an AI agent.
#[derive(Clone, Debug, Serialize)]
pub struct RecallHit {
    pub session_key: String,
    pub corral_id: String,
    pub link: String,
    pub runtime: String,
    pub session_id: String,
    pub title: String,
    pub project_path: String,
    pub updated_at: i64,
    pub score: f64,
    pub bm25_rank: Option<usize>,
    pub dense_rank: Option<usize>,
    pub dense_cosine: Option<f64>,
    pub match_reasons: Vec<String>,
    pub top_chunks: Vec<RecallChunkHit>,
    pub next_command: String,
}

/// Full recall response returned to CLI / JSON consumers.
#[derive(Clone, Debug, Serialize)]
pub struct RecallResponse {
    pub query: String,
    pub mode_requested: String,
    pub mode_used: String,
    pub query_profile: String,
    pub elapsed_ms: u64,
    pub indexed_sessions: usize,
    pub embedded_chunks: usize,
    pub embed_model_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    pub hits: Vec<RecallHit>,
}

/// Summary report returned after an indexing pass.
#[derive(Clone, Debug, Serialize)]
pub struct RecallIndexReport {
    pub source_sessions: usize,
    pub indexed_sessions: usize,
    pub skipped_unchanged: usize,
    pub pruned_sessions: usize,
    pub new_chunks: usize,
    pub embedded_chunks: usize,
    pub embed_model_id: Option<String>,
    pub lexical_ms: u64,
    pub embed_ms: u64,
    pub total_ms: u64,
    pub stats: RecallIndexStats,
}

/// Options for incremental indexing.
#[derive(Clone, Debug)]
pub struct IndexOptions {
    /// If true, compute local semantic vectors after FTS5 indexing.
    pub with_vectors: bool,
    /// If true, allow downloading the local model once into `~/.cache/corral/models/` if missing.
    pub allow_model_download: bool,
    /// If true, force re-indexing all sessions regardless of signature.
    pub force_rebuild: bool,
    /// Optional cap on how many sessions to process in a single incremental pass (useful for daemon ticks).
    pub max_sessions: Option<usize>,
    /// Optional cap on how many unembedded chunks to vectorize in this pass.
    pub max_embed_chunks: Option<usize>,
}

impl Default for IndexOptions {
    fn default() -> Self {
        Self {
            with_vectors: true,
            allow_model_download: true,
            force_rebuild: false,
            max_sessions: None,
            max_embed_chunks: None,
        }
    }
}

/// High-level facade for Corral's local-first hybrid agent recall engine.
pub struct RecallEngine {
    store: RecallStore,
    search_cache_path: PathBuf,
    snapshot_path: PathBuf,
    titles_path: PathBuf,
    embed_cfg: RecallEmbeddingConfig,
}

impl RecallEngine {
    pub fn default_engine() -> Self {
        Self {
            store: RecallStore::new(paths::agent_search_db_path()),
            search_cache_path: paths::search_index_db_path(),
            snapshot_path: paths::sidebar_snapshot_path(),
            titles_path: paths::titles_path(),
            embed_cfg: RecallEmbeddingConfig::load(),
        }
    }

    pub fn with_paths(
        recall_db_path: PathBuf,
        search_cache_path: PathBuf,
        snapshot_path: PathBuf,
        titles_path: PathBuf,
        embed_cfg: RecallEmbeddingConfig,
    ) -> Self {
        Self {
            store: RecallStore::new(recall_db_path),
            search_cache_path,
            snapshot_path,
            titles_path,
            embed_cfg,
        }
    }

    pub fn store(&self) -> &RecallStore {
        &self.store
    }

    pub fn embed_config(&self) -> &RecallEmbeddingConfig {
        &self.embed_cfg
    }

    pub fn stats(&self) -> Result<RecallIndexStats> {
        self.store.stats()
    }

    /// Incrementally builds/updates `agent-search-v1.sqlite3` from `search-index.sqlite3`
    /// plus metadata from `sidebar-snapshot.json` and `titles.json`.
    pub fn index_incremental(&self, opts: &IndexOptions) -> Result<RecallIndexReport> {
        let t_total = Instant::now();
        self.store.init()?;

        let existing_sigs = if opts.force_rebuild {
            HashMap::new()
        } else {
            self.store.existing_signatures()?
        };

        // Load optional sidebar snapshot + custom titles for rich session metadata
        let mut meta_by_key: HashMap<String, (String, String, i64)> = HashMap::new();
        let custom_titles = load_titles(&self.titles_path);
        if let Ok(snap) = SidebarSnapshot::read_from(&self.snapshot_path) {
            for s in snap.sessions.into_values().flatten() {
                let key = format!("{}:{}", s.source, s.id);
                let title = custom_titles
                    .get(&key)
                    .cloned()
                    .or(s.native_title.clone())
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| s.fallback_title.clone());
                let updated_at = s.event_time.unwrap_or(s.mtime) as i64;
                meta_by_key.insert(key, (title, s.cwd.clone(), updated_at));
            }
        }

        // Open search-index.sqlite3 strictly read-only
        let t_lex = Instant::now();
        let mut source_sessions = 0usize;
        let mut indexed_sessions = 0usize;
        let mut skipped_unchanged = 0usize;
        let mut new_chunks = 0usize;
        let mut seen_keys: HashSet<String> = HashSet::new();

        if self.search_cache_path.is_file() {
            let src_conn = Connection::open_with_flags(
                &self.search_cache_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .with_context(|| {
                format!(
                    "failed to open search cache read-only: {}",
                    self.search_cache_path.display()
                )
            })?;
            src_conn.busy_timeout(Duration::from_millis(3000))?;

            let mut stmt = src_conn.prepare(
                "SELECT session_key, signature, payload, accessed_at FROM search_entries ORDER BY accessed_at DESC",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                    r.get::<_, f64>(3).unwrap_or(0.0) as i64,
                ))
            })?;

            let mut batch: Vec<(RecallSessionRecord, Vec<chunker::SessionChunk>)> =
                Vec::with_capacity(64);

            for row in rows {
                let (session_key, signature, blob, accessed_at) = row?;
                source_sessions += 1;
                seen_keys.insert(session_key.clone());

                if !opts.force_rebuild
                    && existing_sigs
                        .get(&session_key)
                        .is_some_and(|s| s == &signature)
                {
                    skipped_unchanged += 1;
                    continue;
                }

                if let Some(cap) = opts.max_sessions {
                    if indexed_sessions >= cap {
                        continue;
                    }
                }

                let Some(entry) = IndexedEntry::from_cache_blob(signature.clone(), &blob) else {
                    continue;
                };
                let lines = entry.decode_lines();
                if lines.is_empty() {
                    continue;
                }

                let (runtime, session_id) = split_session_key(&session_key);
                let (title, project_path, updated_at) =
                    if let Some((t, p, u)) = meta_by_key.get(&session_key) {
                        (t.clone(), p.clone(), *u)
                    } else {
                        let fallback_t =
                            custom_titles.get(&session_key).cloned().unwrap_or_else(|| {
                                lines
                                    .iter()
                                    .find(|l| l.role.eq_ignore_ascii_case("user"))
                                    .or_else(|| lines.first())
                                    .map(|l| compact_snippet(&l.text, 80))
                                    .unwrap_or_else(|| session_id.clone())
                            });
                        let fallback_ts =
                            lines.iter().filter_map(|l| l.ts).fold(0.0f64, f64::max) as i64;
                        let ts = if fallback_ts > 0 {
                            fallback_ts
                        } else {
                            accessed_at
                        };
                        (fallback_t, String::new(), ts)
                    };

                let chunks = chunk_session_lines(&lines);
                if chunks.is_empty() {
                    continue;
                }
                new_chunks += chunks.len();
                indexed_sessions += 1;

                batch.push((
                    RecallSessionRecord {
                        session_key,
                        runtime,
                        session_id,
                        project_path,
                        title,
                        updated_at,
                        source_signature: signature,
                    },
                    chunks,
                ));

                if batch.len() >= 100 {
                    self.store.upsert_sessions_batch(&batch)?;
                    batch.clear();
                }
            }

            if !batch.is_empty() {
                self.store.upsert_sessions_batch(&batch)?;
            }
        }

        let pruned_sessions = if opts.max_sessions.is_none() && !seen_keys.is_empty() {
            self.store.prune_missing_sessions(&seen_keys)?
        } else {
            0
        };
        let lexical_ms = t_lex.elapsed().as_millis() as u64;

        // Stage 2: Local semantic vectorization (optional, batched)
        let t_emb = Instant::now();
        let mut embedded_chunks = 0usize;
        let mut embed_model_id = None;

        if opts.with_vectors && !self.embed_cfg.is_disabled() {
            if let Some(provider) =
                LocalModel2VecProvider::try_load(&self.embed_cfg, opts.allow_model_download)?
            {
                let mid = provider.model_id().to_string();
                let dim = provider.dim();
                embed_model_id = Some(mid.clone());

                let mut remaining = opts.max_embed_chunks.unwrap_or(usize::MAX);
                while remaining > 0 {
                    let batch_size = remaining.min(512);
                    let pending = self.store.unembedded_chunks(&mid, batch_size)?;
                    if pending.is_empty() {
                        break;
                    }
                    let texts: Vec<String> = pending.iter().map(|(_, t)| t.clone()).collect();
                    let vecs = provider.embed_batch(&texts)?;
                    let mut q8_rows = Vec::with_capacity(vecs.len());
                    for ((chunk_id, _), v) in pending.iter().zip(vecs.iter()) {
                        let (q8, scale) = quantize_f32_to_q8(v);
                        q8_rows.push((*chunk_id, q8, scale));
                    }
                    self.store.upsert_vectors_batch(&mid, dim, &q8_rows)?;
                    embedded_chunks += q8_rows.len();
                    remaining = remaining.saturating_sub(q8_rows.len());
                }
            }
        }
        let embed_ms = t_emb.elapsed().as_millis() as u64;
        let stats = self.store.stats()?;

        Ok(RecallIndexReport {
            source_sessions,
            indexed_sessions,
            skipped_unchanged,
            pruned_sessions,
            new_chunks,
            embedded_chunks,
            embed_model_id,
            lexical_ms,
            embed_ms,
            total_ms: t_total.elapsed().as_millis() as u64,
            stats,
        })
    }

    /// Executes a hybrid/lexical/semantic agent recall query.
    pub fn search(&self, q: &RecallQuery) -> Result<RecallResponse> {
        let t0 = Instant::now();
        let profile = classify_query(&q.query);

        if !self.store.exists() {
            return Ok(RecallResponse {
                query: q.query.clone(),
                mode_requested: q.mode.as_str().to_string(),
                mode_used: "none".to_string(),
                query_profile: profile.as_str().to_string(),
                elapsed_ms: t0.elapsed().as_millis() as u64,
                indexed_sessions: 0,
                embedded_chunks: 0,
                embed_model_id: None,
                hint: Some(
                    "Recall index not initialized yet. Run `corral recall index` to build it."
                        .to_string(),
                ),
                hits: Vec::new(),
            });
        }

        let stats = self.store.stats()?;
        let allowed_sessions = self.store.filter_session_keys(
            q.runtime.as_deref(),
            q.project.as_deref(),
            q.since_ts,
            q.until_ts,
        )?;

        if let Some(ref allowed) = allowed_sessions {
            if allowed.is_empty() {
                return Ok(RecallResponse {
                    query: q.query.clone(),
                    mode_requested: q.mode.as_str().to_string(),
                    mode_used: q.mode.as_str().to_string(),
                    query_profile: profile.as_str().to_string(),
                    elapsed_ms: t0.elapsed().as_millis() as u64,
                    indexed_sessions: stats.sessions,
                    embedded_chunks: stats.embedded_chunks,
                    embed_model_id: stats.embed_model_id,
                    hint: Some("No indexed sessions matched the requested filters.".to_string()),
                    hits: Vec::new(),
                });
            }
        }

        // 1. Lexical FTS5 BM25 retrieval
        let fts_hits = if q.mode != RecallMode::Semantic {
            if let Some(fts_expr) = build_fts5_query(&q.query, 32) {
                self.store
                    .search_fts5(&fts_expr, allowed_sessions.as_ref(), 150)?
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        // 2. Local dense vector retrieval (strictly offline on query path)
        let mut dense_hits = Vec::new();
        let mut hint = None;
        let mut used_dense = false;

        if q.mode != RecallMode::Lexical {
            if stats.embedded_chunks > 0 {
                let target_model = stats
                    .embed_model_id
                    .clone()
                    .unwrap_or_else(|| self.embed_cfg.model_id.clone());
                let mut cfg = self.embed_cfg.clone();
                cfg.model_id = target_model.clone();
                match LocalModel2VecProvider::embed_query_fast(&cfg, &q.query) {
                    Ok(Some(qvec)) => {
                        dense_hits = self.store.search_dense_q8(
                            &target_model,
                            &qvec,
                            allowed_sessions.as_ref(),
                            150,
                        )?;
                        used_dense = true;
                    }
                    Ok(None) => {
                        hint = Some(format!(
                            "Local embedding model '{}' not cached locally; fell back to lexical BM25. Run `corral recall index` to enable hybrid semantic search.",
                            target_model
                        ));
                    }
                    Err(err) => {
                        hint = Some(format!(
                            "Local embedding model unavailable ({err}); fell back to lexical BM25."
                        ));
                    }
                }
            } else if q.mode == RecallMode::Hybrid || q.mode == RecallMode::Semantic {
                hint = Some(
                    "Semantic vectors not built yet; using CJK+Code BM25. Run `corral recall index` to enable local semantic vectors."
                        .to_string(),
                );
            }
        }

        let mode_used = match q.mode {
            RecallMode::Lexical => "lexical",
            RecallMode::Semantic => {
                if used_dense {
                    "semantic"
                } else {
                    "none"
                }
            }
            RecallMode::Hybrid => {
                if used_dense {
                    "hybrid"
                } else {
                    "lexical"
                }
            }
        };

        // 3. Fuse rankings + hydrate top sessions and chunks
        let rank_opts = RankOptions {
            profile,
            pitfalls_boost: q.pitfalls,
            now_ts: now_unix_secs(),
            top_sessions: q.top.max(1),
            chunks_per_session: q.chunks_per_session.max(1),
        };
        let mut ranked = fuse_rankings(&fts_hits, &dense_hits, &rank_opts);

        let sess_keys: Vec<String> = ranked.iter().map(|r| r.session_key.clone()).collect();
        let chunk_ids: Vec<i64> = ranked
            .iter()
            .flat_map(|r| r.top_chunk_ids.iter().copied())
            .collect();

        let sess_map = self.store.load_sessions_by_keys(&sess_keys)?;
        let chunk_map = self.store.load_chunks_by_ids(&chunk_ids)?;

        let query_tokens = tokenizer::tokenize_cjk_code_vec(&q.query);
        apply_post_modifiers(
            &mut ranked,
            &sess_map,
            &chunk_map,
            &query_tokens,
            &rank_opts,
        );

        let mut hits = Vec::with_capacity(ranked.len());
        for rs in ranked {
            let Some(sess) = sess_map.get(&rs.session_key) else {
                continue;
            };
            let mut top_chunks = Vec::new();
            let mut any_pitfall = false;
            for cid in &rs.top_chunk_ids {
                if let Some(ch) = chunk_map.get(cid) {
                    if ch.has_pitfall {
                        any_pitfall = true;
                    }
                    top_chunks.push(RecallChunkHit {
                        chunk_index: ch.chunk_index,
                        start_line: ch.start_line,
                        end_line: ch.end_line,
                        role_summary: ch.role_summary.clone(),
                        has_pitfall: ch.has_pitfall,
                        snippet: ch.snippet.clone(),
                    });
                }
            }

            let mut reasons = Vec::new();
            if rs.bm25_rank.is_some() {
                reasons.push("bm25".to_string());
            }
            if rs.dense_rank.is_some() {
                reasons.push("semantic".to_string());
            }
            if any_pitfall {
                reasons.push("pitfall".to_string());
            }

            let corral_id = crate::corral_id::derive_corral_id(&sess.runtime, &sess.session_id);
            let link = crate::deep_link::session_link(&sess.runtime, &sess.session_id);

            hits.push(RecallHit {
                session_key: sess.session_key.clone(),
                corral_id,
                link,
                runtime: sess.runtime.clone(),
                session_id: sess.session_id.clone(),
                title: sess.title.clone(),
                project_path: sess.project_path.clone(),
                updated_at: sess.updated_at,
                score: (rs.final_score * 10_000.0).round() / 10_000.0,
                bm25_rank: rs.bm25_rank,
                dense_rank: rs.dense_rank,
                dense_cosine: rs.best_dense_cos.map(|c| (c * 1_000.0).round() / 1_000.0),
                match_reasons: reasons,
                top_chunks,
                next_command: format!("corral show {} --top 20", sess.session_key),
            });
        }

        Ok(RecallResponse {
            query: q.query.clone(),
            mode_requested: q.mode.as_str().to_string(),
            mode_used: mode_used.to_string(),
            query_profile: profile.as_str().to_string(),
            elapsed_ms: t0.elapsed().as_millis() as u64,
            indexed_sessions: stats.sessions,
            embedded_chunks: stats.embedded_chunks,
            embed_model_id: stats.embed_model_id,
            hint,
            hits,
        })
    }
}

fn split_session_key(key: &str) -> (String, String) {
    if let Some((rt, id)) = key.split_once(':') {
        (rt.to_string(), id.to_string())
    } else {
        ("unknown".to_string(), key.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search_index::{IndexedEntry, IndexedLine, SearchCacheDb};

    fn make_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "corral-recall-test-{}-{}-{}",
            label,
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn empty_index_returns_graceful_hint() {
        let dir = make_temp_dir("empty");
        let engine = RecallEngine::with_paths(
            dir.join("agent-search-v1.sqlite3"),
            dir.join("search-index.sqlite3"),
            dir.join("sidebar-snapshot.json"),
            dir.join("titles.json"),
            RecallEmbeddingConfig {
                backend: "none".into(),
                ..Default::default()
            },
        );
        let resp = engine
            .search(&RecallQuery {
                query: "SQLite 锁表".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(resp.mode_used, "none");
        assert!(resp.hits.is_empty());
        assert!(resp
            .hint
            .as_deref()
            .unwrap_or("")
            .contains("corral recall index"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn end_to_end_index_incremental_filter_and_pitfalls() {
        let dir = make_temp_dir("e2e");
        let cache_db_path = dir.join("search-index.sqlite3");
        let recall_db_path = dir.join("agent-search-v1.sqlite3");
        let cache_db = SearchCacheDb::new(cache_db_path.clone());

        let e1 = IndexedEntry::from_lines(
            "sig-1".into(),
            vec![
                IndexedLine {
                    role: "user".into(),
                    text: "排查 CoreMLExecutionProvider 在 macOS 上为什么只卸载了 6 个节点".into(),
                    ts: Some(1_700_000_100.0),
                    msg_index: Some(0),
                },
                IndexedLine {
                    role: "assistant".into(),
                    text:
                        "根因是 ONNX BERT 算子不受 CoreML 支持，踩坑后改用纯 Rust model2vec-rs 修复"
                            .into(),
                    ts: Some(1_700_000_200.0),
                    msg_index: Some(1),
                },
            ],
        );
        let e2 = IndexedEntry::from_lines(
            "sig-2".into(),
            vec![
                IndexedLine {
                    role: "user".into(),
                    text: "帮我调整 Corral 侧栏的配色主题".into(),
                    ts: Some(1_700_000_300.0),
                    msg_index: Some(0),
                },
                IndexedLine {
                    role: "assistant".into(),
                    text: "已在 sidebar.rs 更新浅色与深色配色方案".into(),
                    ts: Some(1_700_000_400.0),
                    msg_index: Some(1),
                },
            ],
        );
        cache_db.put_entries(&[
            (
                "codex:sess-coreml".into(),
                "sig-1".into(),
                e1.to_cache_blob(),
            ),
            ("pi:sess-theme".into(), "sig-2".into(), e2.to_cache_blob()),
        ]);

        let engine = RecallEngine::with_paths(
            recall_db_path,
            cache_db_path,
            dir.join("missing-snapshot.json"),
            dir.join("missing-titles.json"),
            RecallEmbeddingConfig {
                backend: "none".into(),
                ..Default::default()
            },
        );

        // First pass indexes both sessions
        let r1 = engine
            .index_incremental(&IndexOptions {
                with_vectors: false,
                allow_model_download: false,
                force_rebuild: false,
                max_sessions: None,
                max_embed_chunks: None,
            })
            .unwrap();
        assert_eq!(r1.indexed_sessions, 2);
        assert_eq!(r1.skipped_unchanged, 0);
        assert_eq!(r1.stats.sessions, 2);
        assert_eq!(r1.stats.chunks, 2);

        // Second pass skips both unchanged sessions
        let r2 = engine
            .index_incremental(&IndexOptions {
                with_vectors: false,
                allow_model_download: false,
                force_rebuild: false,
                max_sessions: None,
                max_embed_chunks: None,
            })
            .unwrap();
        assert_eq!(r2.indexed_sessions, 0);
        assert_eq!(r2.skipped_unchanged, 2);

        // Search exact symbol + pitfalls
        let resp = engine
            .search(&RecallQuery {
                query: "CoreMLExecutionProvider 踩坑".into(),
                mode: RecallMode::Hybrid,
                pitfalls: true,
                top: 5,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(resp.mode_used, "lexical"); // graceful fallback when vectors aren't built
        assert_eq!(resp.hits.len(), 1);
        assert_eq!(resp.hits[0].session_key, "codex:sess-coreml");
        assert!(resp.hits[0].match_reasons.contains(&"pitfall".to_string()));
        assert_eq!(
            resp.hits[0].next_command,
            "corral show codex:sess-coreml --top 20"
        );

        // Runtime filter excludes codex when filtering for pi
        let filtered = engine
            .search(&RecallQuery {
                query: "CoreMLExecutionProvider".into(),
                runtime: Some("pi".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(filtered.hits.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
