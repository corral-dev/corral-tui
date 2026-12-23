//! Background archiver for local images cited in active and recent sessions.
//!
//! Runs on a low-priority daemon thread (`corral-media-archiver`) so screenshots
//! and generated previews written to ephemeral `/tmp` or `$TMPDIR` paths are
//! copied into `corral-core::media_archive` before a reboot or cleanup wipes them.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use corral_core::chat_projection::{load_session_conversation, MAX_OUTPUT_CHARS};
use corral_core::media_archive::{
    extract_local_image_refs, normalize_local_ref, MediaArchive, MAX_ARCHIVE_FILE_BYTES,
};
use corral_core::snapshot::SidebarSnapshot;

pub const DEFAULT_MEDIA_ARCHIVE_INTERVAL_SECS: u64 = 15;
const INITIAL_RECENT_SESSIONS_CAP: usize = 30;
const MAX_SESSIONS_PER_PASS: usize = 20;
const MAX_IMAGES_PER_PASS: usize = 100;

const ACTIVE_RUNTIMES: &[&str] = &["claude", "codex", "opencode", "cursor", "pi", "antigravity"];

/// Lightweight session descriptor copied out of a daemon snapshot tick.
#[derive(Clone, Debug)]
pub struct ArchiveCandidate {
    pub session_key: String,
    pub source: String,
    pub id: String,
    pub path: String,
    pub cwd: String,
    pub file_mtime_ms: u64,
    pub size_bytes: u64,
}

#[derive(Default)]
struct SeenState {
    initialized: bool,
    by_session: HashMap<String, (u64, u64)>,
}

fn seen_state() -> &'static Mutex<SeenState> {
    static STATE: OnceLock<Mutex<SeenState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(SeenState::default()))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MediaArchivePassStats {
    pub sessions_scanned: usize,
    pub images_archived: usize,
}

/// Selects changed sessions (and up to 30 most recent sessions on the first pass)
/// across the 6 active runtimes from `snapshot`.
pub fn collect_candidates(snapshot: &SidebarSnapshot) -> Vec<ArchiveCandidate> {
    let Ok(mut state) = seen_state().lock() else {
        return Vec::new();
    };
    collect_candidates_with_state(snapshot, &mut state)
}

fn collect_candidates_with_state(
    snapshot: &SidebarSnapshot,
    state: &mut SeenState,
) -> Vec<ArchiveCandidate> {
    let mut rows: Vec<ArchiveCandidate> = snapshot
        .sessions
        .values()
        .flatten()
        .filter(|s| ACTIVE_RUNTIMES.contains(&s.source.as_str()) && !s.path.trim().is_empty())
        .map(|s| ArchiveCandidate {
            session_key: s.key(),
            source: s.source.clone(),
            id: s.id.clone(),
            path: s.path.clone(),
            cwd: s.cwd.clone(),
            file_mtime_ms: (s.file_mtime.max(0.0) * 1000.0) as u64,
            size_bytes: s.size_bytes,
        })
        .collect();

    rows.sort_by_key(|a| std::cmp::Reverse(a.file_mtime_ms));

    let mut out = Vec::new();
    if !state.initialized {
        state.initialized = true;
        for row in rows.into_iter().take(INITIAL_RECENT_SESSIONS_CAP) {
            out.push(row);
        }
        return out;
    }

    for row in rows {
        let stamp = (row.file_mtime_ms, row.size_bytes);
        if state.by_session.get(&row.session_key) != Some(&stamp) {
            out.push(row);
            if out.len() >= MAX_SESSIONS_PER_PASS {
                break;
            }
        }
    }
    out
}

fn resolve_candidate_path(raw_ref: &str, cwd: &str) -> Option<PathBuf> {
    let normalized = normalize_local_ref(raw_ref);
    if normalized.is_empty() {
        return None;
    }
    let mut path = PathBuf::from(&normalized);
    if !path.is_absolute() {
        let base = cwd.trim();
        if base.is_empty() {
            return None;
        }
        let expanded_base = normalize_local_ref(base);
        path = PathBuf::from(expanded_base).join(path);
    }
    if !path.is_file() {
        return None;
    }
    fs::canonicalize(&path).ok().or(Some(path))
}

/// Scans `candidates`, archives newly cited local images into `archive`, and
/// records processed session stamps in `seen_state()`.
pub fn run_archive_pass(
    candidates: &[ArchiveCandidate],
    archive: &MediaArchive,
) -> MediaArchivePassStats {
    if !archive.is_enabled() || candidates.is_empty() {
        return MediaArchivePassStats::default();
    }
    let mut state_updates: Vec<(String, (u64, u64))> = Vec::new();
    let stats = archive_sessions_pass(candidates, archive, &mut state_updates);
    if !state_updates.is_empty() {
        if let Ok(mut state) = seen_state().lock() {
            for (key, stamp) in state_updates {
                state.by_session.insert(key, stamp);
            }
            if state.by_session.len() > 2048 {
                state.by_session.clear();
                state.initialized = true;
            }
        }
    }
    stats
}

fn archive_sessions_pass(
    candidates: &[ArchiveCandidate],
    archive: &MediaArchive,
    processed_stamps: &mut Vec<(String, (u64, u64))>,
) -> MediaArchivePassStats {
    let mut stats = MediaArchivePassStats::default();
    'sessions: for cand in candidates.iter().take(MAX_SESSIONS_PER_PASS) {
        stats.sessions_scanned += 1;
        let Some(conv) =
            load_session_conversation(&cand.source, &cand.id, &cand.path, MAX_OUTPUT_CHARS)
        else {
            processed_stamps.push((
                cand.session_key.clone(),
                (cand.file_mtime_ms, cand.size_bytes),
            ));
            continue;
        };
        let mut hit_image_cap = false;
        for msg in &conv.messages {
            if msg.text.is_empty() {
                continue;
            }
            let refs = extract_local_image_refs(&msg.text);
            for raw_ref in refs {
                if stats.images_archived >= MAX_IMAGES_PER_PASS {
                    hit_image_cap = true;
                    break;
                }
                if archive.contains(&cand.session_key, &raw_ref) {
                    continue;
                }
                let Some(resolved) = resolve_candidate_path(&raw_ref, &cand.cwd) else {
                    continue;
                };
                if archive.contains(&cand.session_key, &resolved.to_string_lossy()) {
                    continue;
                }
                let Ok(meta) = fs::metadata(&resolved) else {
                    continue;
                };
                if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_ARCHIVE_FILE_BYTES as u64
                {
                    continue;
                }
                let Ok(bytes) = fs::read(&resolved) else {
                    continue;
                };
                if archive.store(&cand.session_key, &raw_ref, &resolved, &bytes) {
                    stats.images_archived += 1;
                }
            }
            if hit_image_cap {
                break;
            }
        }
        if hit_image_cap {
            // Do not mark this session seen so the next pass finishes remaining refs.
            break 'sessions;
        }
        processed_stamps.push((
            cand.session_key.clone(),
            (cand.file_mtime_ms, cand.size_bytes),
        ));
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use corral_core::snapshot::SnapshotSession;
    use std::collections::BTreeMap;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tiny_png() -> Vec<u8> {
        vec![
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, b'I', b'D', b'A', b'T', 0x78,
            0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00,
            0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
        ]
    }

    #[test]
    fn archives_ephemeral_images_from_session_transcript_and_skips_unchanged_sessions() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-archiver-test-{nanos}"));
        fs::create_dir_all(&root).unwrap();

        let img = root.join("coco-studio.png");
        let png = tiny_png();
        fs::write(&img, &png).unwrap();

        let transcript = root.join("2026-12-21T00-00-00-000Z_abc12345.jsonl");
        let header = serde_json::json!({
            "type": "session",
            "version": 3,
            "id": "abc12345",
            "timestamp": "2026-12-21T00:00:00.000Z",
            "cwd": root.display().to_string(),
        });
        let msg = serde_json::json!({
            "type": "message",
            "id": "m1",
            "parentId": null,
            "timestamp": "2026-12-21T00:00:01.000Z",
            "message": {
                "role": "assistant",
                "content": [{
                    "type": "text",
                    "text": format!("直接看图。\n\n![Coco 新版]( {} )", img.display()),
                }],
            },
        });
        fs::write(&transcript, format!("{header}\n{msg}\n")).unwrap();

        let session = SnapshotSession {
            source: "pi".into(),
            id: "abc12345".into(),
            short_id: "abc12345".into(),
            keepalive_name: None,
            path: transcript.display().to_string(),
            cwd: root.display().to_string(),
            cwd_display: "~/tmp".into(),
            mtime: 100.0,
            display_time: "now".into(),
            time_source: "event".into(),
            event_time: Some(100.0),
            file_mtime: 100.0,
            size_bytes: fs::metadata(&transcript).unwrap().len(),
            size_kb: 0.2,
            native_title: None,
            fallback_title: "Archiver test".into(),
            status_tag: String::new(),
            live: false,
            pid: None,
            pid_started_at: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            last_msg_role: Some("assistant".into()),
            loop_count: None,
            viewed_at: None,
            completion_id: String::new(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
        };
        let mut map = BTreeMap::new();
        map.insert("pi".to_string(), vec![session]);
        let snapshot = SidebarSnapshot {
            version: 1,
            order: vec!["pi:abc12345".to_string()],
            sessions: map,
        };

        let archive = MediaArchive::with_root_and_limit(root.join("archive"), 10 * 1024 * 1024);
        let mut seen = SeenState::default();
        let cands = collect_candidates_with_state(&snapshot, &mut seen);
        assert_eq!(cands.len(), 1);

        let mut updates = Vec::new();
        let stats = archive_sessions_pass(&cands, &archive, &mut updates);
        assert_eq!(stats.sessions_scanned, 1);
        assert_eq!(stats.images_archived, 1);
        for (k, st) in updates {
            seen.by_session.insert(k, st);
        }

        // Delete the ephemeral source file and confirm archive still serves it.
        fs::remove_file(&img).unwrap();
        let loaded = archive
            .load("pi:abc12345", &img.display().to_string())
            .expect("archived image must survive deletion");
        assert_eq!(loaded.bytes, png);

        // Second pass with unchanged session must skip it completely.
        let cands2 = collect_candidates_with_state(&snapshot, &mut seen);
        assert!(cands2.is_empty(), "unchanged session must be skipped");

        let _ = fs::remove_dir_all(&root);
    }
}
