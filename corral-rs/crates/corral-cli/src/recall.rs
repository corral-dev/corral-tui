//! `corral recall` — Agent-oriented local-first hybrid session search CLI.

use serde_json::json;

use corral_core::recall::{IndexOptions, RecallEngine, RecallMode, RecallQuery};

use crate::envelope::{
    ok_envelope, parse_bound, print_json, resolve_format, resolve_project_filter, truncate_chars,
    tsv_cell, CliError, OutFmt,
};

#[allow(clippy::too_many_arguments)]
pub fn cmd_recall(
    query_parts: Vec<String>,
    run_index: bool,
    show_status: bool,
    lexical_only: bool,
    force_rebuild: bool,
    no_download: bool,
    mode: Option<String>,
    top: usize,
    chunks: usize,
    runtime: Option<String>,
    project: Option<String>,
    since: Option<String>,
    until: Option<String>,
    pitfalls: bool,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(
        format.as_deref(),
        as_json,
        compact,
        &["json", "tsv", "text"],
    )?;
    let engine = RecallEngine::default_engine();

    // Support both `corral recall --status` and `corral recall status`
    let is_status = show_status
        || (!run_index
            && query_parts.len() == 1
            && query_parts[0].eq_ignore_ascii_case("status")
            && mode.is_none()
            && !pitfalls);

    // Support both `corral recall --index` and `corral recall index`
    let is_index = run_index
        || (!is_status
            && query_parts.len() == 1
            && query_parts[0].eq_ignore_ascii_case("index")
            && mode.is_none()
            && !pitfalls);

    if is_status {
        let stats = engine
            .stats()
            .map_err(|e| CliError::usage(format!("failed to read recall index stats: {e:#}")))?;
        match fmt {
            OutFmt::Json => {
                let env = ok_envelope(serde_json::to_value(&stats).unwrap_or(json!({})), None);
                print_json(&env, compact);
            }
            OutFmt::Tsv => {
                println!(
                    "sessions\tchunks\tembedded_chunks\tmodel\tdb_bytes\tdb_path\n{}\t{}\t{}\t{}\t{}\t{}",
                    stats.sessions,
                    stats.chunks,
                    stats.embedded_chunks,
                    stats.embed_model_id.as_deref().unwrap_or("-"),
                    stats.db_size_bytes,
                    stats.db_path
                );
            }
            _ => {
                println!("Recall Index Status");
                println!("  DB Path:         {}", stats.db_path);
                println!("  Sessions:        {}", stats.sessions);
                println!("  Chunks:          {}", stats.chunks);
                println!("  Embedded Chunks: {}", stats.embedded_chunks);
                println!(
                    "  Embed Model:     {}",
                    stats.embed_model_id.as_deref().unwrap_or("(none)")
                );
                println!(
                    "  DB Size:         {:.2} MiB",
                    stats.db_size_bytes as f64 / (1024.0 * 1024.0)
                );
            }
        }
        return Ok(());
    }

    if is_index {
        let opts = IndexOptions {
            with_vectors: !lexical_only,
            allow_model_download: !no_download,
            force_rebuild,
            max_sessions: None,
            max_embed_chunks: None,
        };
        let report = engine
            .index_incremental(&opts)
            .map_err(|e| CliError::usage(format!("recall indexing failed: {e:#}")))?;
        match fmt {
            OutFmt::Json => {
                let env = ok_envelope(serde_json::to_value(&report).unwrap_or(json!({})), None);
                print_json(&env, compact);
            }
            OutFmt::Tsv => {
                println!(
                    "source_sessions\tindexed_sessions\tskipped\tnew_chunks\tembedded_chunks\tlexical_ms\tembed_ms\ttotal_ms\n{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    report.source_sessions,
                    report.indexed_sessions,
                    report.skipped_unchanged,
                    report.new_chunks,
                    report.embedded_chunks,
                    report.lexical_ms,
                    report.embed_ms,
                    report.total_ms
                );
            }
            _ => {
                println!(
                    "Indexed {} sessions ({} skipped unchanged, {} pruned) -> {} new chunks in {}ms",
                    report.indexed_sessions,
                    report.skipped_unchanged,
                    report.pruned_sessions,
                    report.new_chunks,
                    report.lexical_ms
                );
                if report.embedded_chunks > 0 {
                    println!(
                        "Embedded {} chunks locally ({}) in {}ms",
                        report.embedded_chunks,
                        report.embed_model_id.as_deref().unwrap_or("local"),
                        report.embed_ms
                    );
                }
                println!(
                    "Total: {} sessions, {} chunks ({} embedded), {:.2} MiB ({}ms)",
                    report.stats.sessions,
                    report.stats.chunks,
                    report.stats.embedded_chunks,
                    report.stats.db_size_bytes as f64 / (1024.0 * 1024.0),
                    report.total_ms
                );
            }
        }
        return Ok(());
    }

    let query = query_parts.join(" ").trim().to_string();
    if query.is_empty() {
        return Err(CliError::usage(
            "missing query text (or pass `corral recall index` / `corral recall status`)",
        ));
    }

    let recall_mode = match mode.as_deref() {
        Some(m) => RecallMode::parse(m).ok_or_else(|| {
            CliError::usage(format!(
                "invalid --mode '{m}' (expected hybrid, lexical, or semantic)"
            ))
        })?,
        None => RecallMode::Hybrid,
    };

    let since_ts = parse_bound(since.as_deref(), false)?.map(|v| v as i64);
    let until_ts = parse_bound(until.as_deref(), true)?.map(|v| v as i64);
    let resolved_project = project.as_deref().map(resolve_project_filter);

    let req = RecallQuery {
        query,
        mode: recall_mode,
        top: top.max(1),
        chunks_per_session: chunks.max(1),
        runtime,
        project: resolved_project,
        since_ts,
        until_ts,
        pitfalls,
    };

    let resp = engine
        .search(&req)
        .map_err(|e| CliError::usage(format!("recall search failed: {e:#}")))?;

    match fmt {
        OutFmt::Json => {
            let env = ok_envelope(serde_json::to_value(&resp).unwrap_or(json!({})), None);
            print_json(&env, compact);
        }
        OutFmt::Tsv => {
            println!("rank\tscore\treasons\tsession_key\ttitle\tsnippet\tnext_command\tlink");
            for (idx, h) in resp.hits.iter().enumerate() {
                let snippet = h
                    .top_chunks
                    .first()
                    .map(|c| c.snippet.as_str())
                    .unwrap_or("");
                println!(
                    "{}\t{:.4}\t{}\t{}\t{}\t{}\t{}\t{}",
                    idx + 1,
                    h.score,
                    h.match_reasons.join(","),
                    tsv_cell(&h.session_key),
                    tsv_cell(&truncate_chars(&h.title, 70)),
                    tsv_cell(&truncate_chars(snippet, 120)),
                    tsv_cell(&h.next_command),
                    tsv_cell(&h.link),
                );
            }
        }
        _ => {
            println!(
                "Recall ({}, profile={}, {}ms, {} sessions / {} vectors):",
                resp.mode_used,
                resp.query_profile,
                resp.elapsed_ms,
                resp.indexed_sessions,
                resp.embedded_chunks
            );
            if let Some(ref hint) = resp.hint {
                println!("  hint: {hint}");
            }
            if resp.hits.is_empty() {
                println!("  (no matching sessions)");
            } else {
                for (idx, h) in resp.hits.iter().enumerate() {
                    println!(
                        "\n{}. [{}] {} (score={:.4}, via={})",
                        idx + 1,
                        h.session_key,
                        truncate_chars(&h.title, 80),
                        h.score,
                        h.match_reasons.join("+")
                    );
                    if !h.project_path.is_empty() {
                        println!("   cwd: {}", h.project_path);
                    }
                    for ch in &h.top_chunks {
                        let tag = if ch.has_pitfall { " [pitfall]" } else { "" };
                        println!(
                            "   L{}-{}{}: {}",
                            ch.start_line,
                            ch.end_line,
                            tag,
                            truncate_chars(&ch.snippet, 180)
                        );
                    }
                    if !h.link.is_empty() {
                        println!("   link: {}", h.link);
                    }
                    println!("   next: {}", h.next_command);
                }
            }
        }
    }

    Ok(())
}
