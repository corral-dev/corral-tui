use super::*;

// ---------------------------------------------------------------------------
// 1. Pi Inspector (`_inspect_pi` + `_merge_pi_claim_phase`)
// ---------------------------------------------------------------------------

pub(super) fn find_matching_pi_claim<'a>(
    session: &SnapshotSession,
    pi_claims: &'a [PiClaim],
) -> Option<&'a PiClaim> {
    if pi_claims.is_empty() {
        return None;
    }
    let mut best: Option<(&'a PiClaim, f64)> = None;
    for claim in pi_claims {
        let id_match = !claim.session_id.is_empty()
            && (claim.session_id == session.id
                || (!session.short_id.is_empty() && claim.session_id == session.short_id)
                || session.id.starts_with(&claim.session_id)
                || claim.session_id.starts_with(&session.id));
        let file_match = !claim.session_file.is_empty()
            && !session.path.is_empty()
            && claim.session_file == session.path;
        if !id_match && !file_match {
            continue;
        }
        let ts = parse_timestamp_value(claim.agent_phase_at.as_ref())
            .or_else(|| parse_timestamp_value(claim.updated_at.as_ref()))
            .unwrap_or(0.0);
        if best.is_none_or(|(_, prev)| ts >= prev) {
            best = Some((claim, ts));
        }
    }
    best.map(|(c, _)| c)
}

pub(super) fn merge_pi_claim_phase(
    session: &SnapshotSession,
    history: AttentionEvidence,
    pi_claims: &[PiClaim],
) -> AttentionEvidence {
    if !session.live {
        return history;
    }
    if history.phase == "waiting" && history.question_token.is_some() {
        return history;
    }
    let Some(claim) = find_matching_pi_claim(session, pi_claims) else {
        return history;
    };
    let claim_phase = claim.agent_phase.as_deref().map(str::trim).unwrap_or("");
    let claim_ts = parse_timestamp_value(claim.agent_phase_at.as_ref())
        .or_else(|| parse_timestamp_value(claim.updated_at.as_ref()))
        .unwrap_or_else(|| {
            if history.observed_at > 0.0 {
                history.observed_at
            } else {
                stable_observed_at(session)
            }
        });
    if claim_phase == "working" {
        // Stale claim working must not override a newer completed assistant stop.
        if history.phase == "idle"
            && history.activity_token.is_some()
            && history.observed_at > claim_ts
        {
            return history;
        }
        // Keep `history.activity_token` intact so a transient claim `working` never fabricates
        // a synthetic unread token if no new final assistant reply is written.
        return AttentionEvidence {
            phase: "working".to_string(),
            activity_token: history.activity_token,
            question_token: None,
            observed_at: claim_ts.max(history.observed_at),
            source: "observer".to_string(),
            background_only: false,
            stale_pre_birth: false,
        };
    }
    if claim_phase == "idle"
        && ((history.phase == "idle" && claim_ts >= history.observed_at)
            || (matches!(history.phase.as_str(), "working" | "unknown")
                && claim_ts > history.observed_at))
    {
        // Propagate `agent_settled` observer timestamp so a prior claim `working` row
        // (or an interrupted `toolUse` tail predating `agent_settled`) transitions
        // cleanly back to `idle` even if no new JSONL stop message was written.
        return AttentionEvidence {
            phase: "idle".to_string(),
            activity_token: history.activity_token,
            question_token: None,
            observed_at: claim_ts,
            source: "observer".to_string(),
            background_only: false,
            stale_pre_birth: false,
        };
    }
    history
}

pub fn inspect_pi(session: &SnapshotSession, pi_claims: &[PiClaim]) -> AttentionEvidence {
    let entries = read_jsonl_tail(Path::new(&session.path));
    let mut phase = "unknown";
    let mut activity_token: Option<String> = None;
    let mut observed_at = stable_observed_at(session);
    let mut seen_any = false;

    for entry in &entries {
        seen_any = true;
        if entry.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(message) = entry.get("message").and_then(Value::as_object) else {
            continue;
        };
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        let native = event_native(entry, &["id", "timestamp"]);
        let ts_val = message.get("timestamp").or_else(|| entry.get("timestamp"));

        if role == "user" {
            // User prompt is not execution evidence and must never mutate activity_token.
            observed_at = advance_observed(observed_at, &[ts_val]);
            continue;
        }
        if role != "assistant" {
            continue;
        }

        let has_tool_calls = content_parts(entry)
            .iter()
            .any(|p| p.get("type").and_then(Value::as_str) == Some("toolCall"));
        let stop_reason = message
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("");
        if has_tool_calls || stop_reason == "toolUse" {
            phase = "working";
        } else if matches!(stop_reason, "stop" | "error" | "aborted" | "length") {
            phase = "idle";
            if let Some(tok) = native
                .as_deref()
                .and_then(|n| make_token("pi", "assistant", n))
            {
                activity_token = Some(tok);
            }
        }
        observed_at = advance_observed(observed_at, &[ts_val]);
    }

    if !seen_any {
        return merge_pi_claim_phase(
            session,
            AttentionEvidence::unknown(stable_observed_at(session)),
            pi_claims,
        );
    }
    let final_phase = finalize_history_phase(phase, session.live);
    let history = AttentionEvidence::history(final_phase, activity_token, None, observed_at);
    merge_pi_claim_phase(session, history, pi_claims)
}
