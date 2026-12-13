//! Query-adaptive Gated RRF + MaxSim session aggregation + pitfall & recency scoring.

use std::collections::{HashMap, HashSet};

use super::store::{DenseChunkHit, FtsChunkHit, HydratedChunk, RecallSessionRecord};
use super::tokenizer::{tokenize_cjk_code_vec, QueryProfile};

const RRF_K: f64 = 60.0;

/// Options controlling ranking modifiers.
#[derive(Clone, Debug)]
pub struct RankOptions {
    pub profile: QueryProfile,
    pub pitfalls_boost: bool,
    pub now_ts: i64,
    pub top_sessions: usize,
    pub chunks_per_session: usize,
}

/// Intermediate ranked session with its best supporting chunk IDs.
#[derive(Clone, Debug)]
pub struct RankedSession {
    pub session_key: String,
    pub final_score: f64,
    pub bm25_rank: Option<usize>,
    pub dense_rank: Option<usize>,
    pub best_dense_cos: Option<f64>,
    pub best_bm25: Option<f64>,
    pub top_chunk_ids: Vec<i64>,
}

/// Aggregates chunk-level scores into session-level rankings via MaxSim (+ 0.15 * 2nd best),
/// then fuses BM25 and Dense rankings via query-adaptive weighted RRF.
pub fn fuse_rankings(
    fts_hits: &[FtsChunkHit],
    dense_hits: &[DenseChunkHit],
    opts: &RankOptions,
) -> Vec<RankedSession> {
    // 1. Aggregate FTS hits per session (MaxSim + 0.15 * second_max)
    let mut fts_by_sess: HashMap<&str, Vec<(i64, f64)>> = HashMap::new();
    for h in fts_hits {
        fts_by_sess
            .entry(h.session_key.as_str())
            .or_default()
            .push((h.chunk_id, h.bm25_score));
    }
    let mut fts_ranked: Vec<(&str, f64)> = fts_by_sess
        .iter_mut()
        .map(|(&sk, list)| {
            list.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            let s1 = list.first().map(|x| x.1).unwrap_or(0.0);
            let s2 = list.get(1).map(|x| x.1).unwrap_or(0.0);
            (sk, s1 + 0.15 * s2)
        })
        .collect();
    fts_ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    // 2. Aggregate Dense hits per session (MaxSim + 0.15 * second_max)
    let mut dense_by_sess: HashMap<&str, Vec<(i64, f64)>> = HashMap::new();
    for h in dense_hits {
        dense_by_sess
            .entry(h.session_key.as_str())
            .or_default()
            .push((h.chunk_id, h.cosine));
    }
    let mut dense_ranked: Vec<(&str, f64)> = dense_by_sess
        .iter_mut()
        .map(|(&sk, list)| {
            list.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            let s1 = list.first().map(|x| x.1).unwrap_or(0.0);
            let s2 = list.get(1).map(|x| x.1).unwrap_or(0.0);
            (sk, s1 + 0.15 * s2)
        })
        .collect();
    dense_ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    // 3. Weighted RRF Fusion
    let (w_bm25, w_dense) = if dense_ranked.is_empty() {
        (1.0, 0.0)
    } else if fts_ranked.is_empty() {
        (0.0, 1.0)
    } else {
        opts.profile.rrf_weights()
    };

    let mut acc: HashMap<&str, RankedSession> = HashMap::new();

    for (idx, &(sk, score)) in fts_ranked.iter().enumerate() {
        let rank = idx + 1;
        let entry = acc.entry(sk).or_insert_with(|| RankedSession {
            session_key: sk.to_string(),
            final_score: 0.0,
            bm25_rank: None,
            dense_rank: None,
            best_dense_cos: None,
            best_bm25: None,
            top_chunk_ids: Vec::new(),
        });
        entry.final_score += w_bm25 / (RRF_K + rank as f64);
        entry.bm25_rank = Some(rank);
        entry.best_bm25 = Some(score);
    }

    for (idx, &(sk, score)) in dense_ranked.iter().enumerate() {
        let rank = idx + 1;
        let entry = acc.entry(sk).or_insert_with(|| RankedSession {
            session_key: sk.to_string(),
            final_score: 0.0,
            bm25_rank: None,
            dense_rank: None,
            best_dense_cos: None,
            best_bm25: None,
            top_chunk_ids: Vec::new(),
        });
        entry.final_score += w_dense / (RRF_K + rank as f64);
        entry.dense_rank = Some(rank);
        entry.best_dense_cos = Some(score);
    }

    // Collect top supporting chunk IDs per session (interleaving FTS & Dense top chunks)
    let mut results: Vec<RankedSession> = acc
        .into_iter()
        .map(|(sk, mut rs)| {
            let mut seen = HashSet::new();
            let fts_list = fts_by_sess.get(sk);
            let dense_list = dense_by_sess.get(sk);
            let max_c = opts.chunks_per_session.max(1);
            for i in 0..max_c {
                if let Some(list) = fts_list {
                    if let Some(&(cid, _)) = list.get(i) {
                        if seen.insert(cid) {
                            rs.top_chunk_ids.push(cid);
                        }
                    }
                }
                if rs.top_chunk_ids.len() >= max_c {
                    break;
                }
                if let Some(list) = dense_list {
                    if let Some(&(cid, _)) = list.get(i) {
                        if seen.insert(cid) {
                            rs.top_chunk_ids.push(cid);
                        }
                    }
                }
                if rs.top_chunk_ids.len() >= max_c {
                    break;
                }
            }
            rs
        })
        .collect();

    results.sort_by(|a, b| {
        b.final_score
            .partial_cmp(&a.final_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    // Keep a small oversampling buffer before applying recency + pitfall modifiers
    results.truncate((opts.top_sessions * 3).max(30));
    results
}

/// Applies mild recency decay, title-overlap boost, matched-chunk distinct term coverage,
/// and optional `--pitfalls` boost using hydrated metadata, then sorts and truncates.
pub fn apply_post_modifiers(
    ranked: &mut Vec<RankedSession>,
    sessions: &HashMap<String, RecallSessionRecord>,
    chunks: &HashMap<i64, HydratedChunk>,
    query_tokens: &[String],
    opts: &RankOptions,
) {
    let qset: HashSet<&str> = query_tokens.iter().map(|s| s.as_str()).collect();
    let title_denom = qset.len().clamp(1, 6) as f64;
    let chunk_denom = qset.len().clamp(1, 8) as f64;

    for rs in ranked.iter_mut() {
        if let Some(sess) = sessions.get(&rs.session_key) {
            let age_secs = (opts.now_ts - sess.updated_at).max(0) as f64;
            let age_days = age_secs / 86_400.0;
            // Gentle 8% max boost for fresh sessions (30-day half-life)
            let recency_mul = 1.0 + 0.08 * (-age_days / 30.0).exp();
            rs.final_score *= recency_mul;

            // Title token overlap boost (up to +20%): rewards sessions whose title matches the topic
            // over unrelated mega-sessions that happen to mention one generic keyword.
            if !qset.is_empty() && !sess.title.is_empty() {
                let title_toks: HashSet<String> =
                    tokenize_cjk_code_vec(&sess.title).into_iter().collect();
                let hits = title_toks
                    .iter()
                    .filter(|t| qset.contains(t.as_str()))
                    .count();
                if hits > 0 {
                    let frac = (hits as f64 / title_denom).min(1.0);
                    rs.final_score *= 1.0 + 0.20 * frac;
                }
            }
        }

        // Distinct query-term coverage across top matched chunks (up to +15%)
        if !qset.is_empty() {
            let mut covered: HashSet<&str> = HashSet::new();
            for cid in &rs.top_chunk_ids {
                if let Some(ch) = chunks.get(cid) {
                    for tok in tokenize_cjk_code_vec(&ch.snippet) {
                        if let Some(&qt) = qset.get(tok.as_str()) {
                            covered.insert(qt);
                        }
                    }
                }
            }
            if !covered.is_empty() {
                let frac = (covered.len() as f64 / chunk_denom).min(1.0);
                rs.final_score *= 1.0 + 0.15 * frac;
            }
        }

        if opts.pitfalls_boost {
            let has_pitfall = rs
                .top_chunk_ids
                .iter()
                .any(|cid| chunks.get(cid).is_some_and(|c| c.has_pitfall));
            if has_pitfall {
                rs.final_score *= 1.15;
            }
        }
    }
    ranked.sort_by(|a, b| {
        b.final_score
            .partial_cmp(&a.final_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    ranked.truncate(opts.top_sessions);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rrf_promotes_consensus_session() {
        let fts = vec![
            FtsChunkHit {
                chunk_id: 1,
                session_key: "s1".into(),
                bm25_score: 10.0,
            },
            FtsChunkHit {
                chunk_id: 2,
                session_key: "s2".into(),
                bm25_score: 9.0,
            },
        ];
        let dense = vec![
            DenseChunkHit {
                chunk_id: 3,
                session_key: "s2".into(),
                cosine: 0.9,
            },
            DenseChunkHit {
                chunk_id: 4,
                session_key: "s3".into(),
                cosine: 0.85,
            },
        ];
        let opts = RankOptions {
            profile: QueryProfile::Mixed,
            pitfalls_boost: false,
            now_ts: 1_000_000,
            top_sessions: 5,
            chunks_per_session: 2,
        };
        let out = fuse_rankings(&fts, &dense, &opts);
        assert_eq!(out[0].session_key, "s2");
        assert!(out[0].bm25_rank.is_some() && out[0].dense_rank.is_some());
    }

    #[test]
    fn post_modifiers_promote_title_and_multi_term_coverage() {
        let mut ranked = vec![
            RankedSession {
                session_key: "s_noise".into(),
                final_score: 0.030,
                bm25_rank: Some(2),
                dense_rank: Some(2),
                best_dense_cos: Some(0.40),
                best_bm25: Some(8.0),
                top_chunk_ids: vec![1],
            },
            RankedSession {
                session_key: "s_target".into(),
                final_score: 0.029,
                bm25_rank: Some(3),
                dense_rank: Some(3),
                best_dense_cos: Some(0.39),
                best_bm25: Some(7.5),
                top_chunk_ids: vec![2],
            },
        ];
        let mut sessions = HashMap::new();
        sessions.insert(
            "s_noise".into(),
            RecallSessionRecord {
                session_key: "s_noise".into(),
                runtime: "pi".into(),
                session_id: "1".into(),
                project_path: "/tmp".into(),
                title: "排查GitHub组织被标记原因".into(),
                updated_at: 1_000_000,
                source_signature: "sig".into(),
            },
        );
        sessions.insert(
            "s_target".into(),
            RecallSessionRecord {
                session_key: "s_target".into(),
                runtime: "pi".into(),
                session_id: "2".into(),
                project_path: "/tmp".into(),
                title: "审查内购Paywall与审核条款".into(),
                updated_at: 1_000_000,
                source_signature: "sig".into(),
            },
        );
        let mut chunks = HashMap::new();
        chunks.insert(
            1,
            HydratedChunk {
                chunk_id: 1,
                session_key: "s_noise".into(),
                chunk_index: 0,
                start_line: 0,
                end_line: 1,
                role_summary: "user+assistant".into(),
                snippet: "退订 GitHub Pro 订阅".into(),
                has_pitfall: false,
            },
        );
        chunks.insert(
            2,
            HydratedChunk {
                chunk_id: 2,
                session_key: "s_target".into(),
                chunk_index: 0,
                start_line: 0,
                end_line: 1,
                role_summary: "user+assistant".into(),
                snippet: "Paywall 内购 恢复购买 审核条款 3.1.2".into(),
                has_pitfall: false,
            },
        );
        let qtoks = tokenize_cjk_code_vec("订阅页 Paywall 内购 恢复购买 审核条款");
        let opts = RankOptions {
            profile: QueryProfile::Mixed,
            pitfalls_boost: false,
            now_ts: 1_000_000,
            top_sessions: 5,
            chunks_per_session: 2,
        };
        apply_post_modifiers(&mut ranked, &sessions, &chunks, &qtoks, &opts);
        assert_eq!(ranked[0].session_key, "s_target");
    }
}
