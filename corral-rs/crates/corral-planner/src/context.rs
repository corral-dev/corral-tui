//! Context enrichment helpers for planner nodes:
//! 1. Curated local skill resolution (`SKILL.md` path + frontmatter description)
//! 2. Automatic `corral recall` pitfall injection (read-only against `agent-search-v1.sqlite3`)

use crate::schema::PlanNode;
use corral_core::recall::{RecallEngine, RecallMode, RecallQuery};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_RECALL_PITFALLS: usize = 3;
const MAX_PITFALL_SNIPPET_CHARS: usize = 240;
const MAX_PITFALL_SECTION_CHARS: usize = 900;
const MAX_QUERY_GOAL_CHARS: usize = 120;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSkill {
    pub name: String,
    pub path: Option<PathBuf>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PitfallNote {
    pub session_key: String,
    pub title: String,
    pub snippet: String,
}

fn is_safe_skill_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && !trimmed.contains('/')
        && !trimmed.contains('\\')
        && !trimmed.contains("..")
        && !trimmed.starts_with('.')
}

/// Canonical skill search roots (project-local first, then user global synced directories).
pub fn default_skill_roots(repo_path: &Path) -> Vec<PathBuf> {
    let mut roots = vec![
        repo_path.join(".agents").join("skills"),
        repo_path.join(".claude").join("skills"),
    ];
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        roots.push(PathBuf::from(xdg).join("agentsync").join("skills"));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let h = PathBuf::from(home);
        let agentsync = h.join(".config").join("agentsync").join("skills");
        if !roots.contains(&agentsync) {
            roots.push(agentsync);
        }
        roots.push(h.join(".gemini").join("antigravity-cli").join("skills"));
        roots.push(h.join(".claude").join("skills"));
        roots.push(h.join(".codex").join("skills"));
        roots.push(h.join(".agents").join("skills"));
    }
    roots
}

/// Extracts `description:` from a `SKILL.md` YAML frontmatter block if present.
pub fn parse_skill_description(raw: &str) -> Option<String> {
    let mut lines = raw.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut collecting_folded = false;
    let mut collected = String::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            break;
        }
        if collecting_folded {
            if line.starts_with(' ') || line.starts_with('\t') {
                if !collected.is_empty() {
                    collected.push(' ');
                }
                collected.push_str(trimmed);
                continue;
            } else {
                break;
            }
        }
        if let Some(rest) = trimmed.strip_prefix("description:") {
            let val = rest.trim();
            if val == ">" || val == "|" || val == ">-" || val == "|-" {
                collecting_folded = true;
                continue;
            }
            let unquoted = val
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| val.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                .unwrap_or(val)
                .trim();
            if !unquoted.is_empty() {
                return Some(truncate_chars(unquoted, 220));
            }
        }
    }
    let final_desc = collected.trim();
    if final_desc.is_empty() {
        None
    } else {
        Some(truncate_chars(final_desc, 220))
    }
}

/// Resolves each declared skill name to a local `SKILL.md` path + description when installed.
pub fn resolve_curated_skills(
    skills: &[String],
    repo_path: &Path,
    extra_roots: &[PathBuf],
) -> Vec<ResolvedSkill> {
    let mut roots: Vec<PathBuf> = extra_roots.to_vec();
    roots.extend(default_skill_roots(repo_path));

    let mut out = Vec::with_capacity(skills.len());
    for raw_name in skills {
        let name = raw_name.trim();
        if name.is_empty() {
            continue;
        }
        if !is_safe_skill_name(name) {
            out.push(ResolvedSkill {
                name: name.to_string(),
                path: None,
                description: None,
            });
            continue;
        }
        let mut found: Option<(PathBuf, Option<String>)> = None;
        for root in &roots {
            let candidate = root.join(name).join("SKILL.md");
            if candidate.is_file() {
                let desc = fs::read_to_string(&candidate)
                    .ok()
                    .and_then(|body| parse_skill_description(&body));
                found = Some((candidate, desc));
                break;
            }
        }
        match found {
            Some((path, description)) => out.push(ResolvedSkill {
                name: name.to_string(),
                path: Some(path),
                description,
            }),
            None => out.push(ResolvedSkill {
                name: name.to_string(),
                path: None,
                description: None,
            }),
        }
    }
    out
}

pub fn format_curated_skills_section(
    skills: &[String],
    repo_path: &Path,
    extra_roots: &[PathBuf],
) -> Option<String> {
    let resolved = resolve_curated_skills(skills, repo_path, extra_roots);
    if resolved.is_empty() {
        return None;
    }
    let mut section = String::from(
        "\nCurated Skill Bindings (read any installed SKILL.md before editing/verifying):\n",
    );
    for item in resolved {
        match (item.path, item.description) {
            (Some(path), Some(desc)) => {
                section.push_str(&format!("- {} ({}): {}\n", item.name, path.display(), desc));
            }
            (Some(path), None) => {
                section.push_str(&format!("- {} ({})\n", item.name, path.display()));
            }
            (None, _) => {
                section.push_str(&format!("- {} (not installed locally)\n", item.name));
            }
        }
    }
    Some(section)
}

/// Builds a concise pitfall query from node metadata.
pub fn build_recall_query_text(node: &PlanNode) -> String {
    let goal_prefix = truncate_chars(node.goal.trim(), MAX_QUERY_GOAL_CHARS);
    let mut parts = Vec::new();
    if !node.title.trim().is_empty() {
        parts.push(node.title.trim().to_string());
    }
    if !node.role.trim().is_empty() && node.role.trim() != "specialist" {
        parts.push(node.role.trim().to_string());
    }
    if !goal_prefix.is_empty() {
        parts.push(goal_prefix);
    }
    parts.join(" ")
}

/// Queries the local `corral recall` index strictly read-only for prior pitfalls
/// relevant to this project and node. Returns empty on missing/empty index or errors.
pub fn query_recall_pitfalls(
    repo_path: &str,
    node: &PlanNode,
    engine_override: Option<&RecallEngine>,
) -> Vec<PitfallNote> {
    if engine_override.is_none()
        && std::env::var("CORRAL_PLANNER_DISABLE_RECALL")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
    {
        return Vec::new();
    }

    let query = build_recall_query_text(node);
    if query.trim().is_empty() {
        return Vec::new();
    }

    let owned_default;
    let engine = match engine_override {
        Some(e) => e,
        None => {
            owned_default = RecallEngine::default_engine();
            &owned_default
        }
    };

    let project_filter = Path::new(repo_path)
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let req = RecallQuery {
        query,
        mode: RecallMode::Hybrid,
        top: MAX_RECALL_PITFALLS * 2,
        chunks_per_session: 2,
        runtime: None,
        project: project_filter,
        since_ts: None,
        until_ts: None,
        pitfalls: true,
    };

    let Ok(resp) = engine.search(&req) else {
        return Vec::new();
    };

    let mut notes = Vec::new();
    let mut total_chars = 0usize;
    for hit in resp.hits {
        let Some(chunk) = hit.top_chunks.iter().find(|c| c.has_pitfall) else {
            continue;
        };
        let snippet =
            normalize_single_line(&truncate_chars(&chunk.snippet, MAX_PITFALL_SNIPPET_CHARS));
        if snippet.is_empty() {
            continue;
        }
        let title = normalize_single_line(&truncate_chars(&hit.title, 72));
        let added = title.chars().count() + snippet.chars().count() + hit.session_key.len() + 12;
        if !notes.is_empty() && total_chars + added > MAX_PITFALL_SECTION_CHARS {
            break;
        }
        total_chars += added;
        notes.push(PitfallNote {
            session_key: hit.session_key,
            title,
            snippet,
        });
        if notes.len() >= MAX_RECALL_PITFALLS {
            break;
        }
    }
    notes
}

pub fn format_recall_pitfalls_section(
    repo_path: &str,
    node: &PlanNode,
    engine_override: Option<&RecallEngine>,
) -> Option<String> {
    let notes = query_recall_pitfalls(repo_path, node, engine_override);
    if notes.is_empty() {
        return None;
    }
    let mut section = String::from(
        "\nRelevant Past Pitfalls (from local `corral recall --pitfalls` for this project):\n",
    );
    for note in notes {
        section.push_str(&format!(
            "- [{} | {}] {}\n",
            note.session_key, note.title, note.snippet
        ));
    }
    Some(section)
}

fn normalize_single_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{NodeAcceptance, NodeKind};
    use corral_core::recall::chunker::SessionChunk;
    use corral_core::recall::embedder::RecallEmbeddingConfig;
    use corral_core::recall::store::RecallSessionRecord;
    use tempfile::tempdir;

    fn dummy_node() -> PlanNode {
        PlanNode {
            id: "api".into(),
            title: "SQLite WAL Locking Fix".into(),
            kind: NodeKind::Agent,
            role: "backend".into(),
            goal: "Prevent busy timeout errors under concurrent writers".into(),
            inputs: vec![],
            outputs: vec![],
            acceptance: NodeAcceptance::default(),
            skills: vec![],
            target: None,
            session_mode: None,
            session_slot: None,
            reset_session: false,
            review_gate: false,
        }
    }

    #[test]
    fn resolves_curated_skills_parses_frontmatter_and_blocks_traversal() {
        let dir = tempdir().unwrap();
        let skill_dir = dir.path().join("custom-audit");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: custom-audit\ndescription: \"Run independent security and diff audits.\"\n---\n# Body\n",
        )
        .unwrap();

        let skills = vec![
            "custom-audit".to_string(),
            "../escape".to_string(),
            "missing-skill-xyz-999".to_string(),
        ];
        let resolved = resolve_curated_skills(&skills, dir.path(), &[dir.path().to_path_buf()]);
        assert_eq!(resolved.len(), 3);
        assert_eq!(resolved[0].name, "custom-audit");
        assert_eq!(
            resolved[0].path.as_deref(),
            Some(skill_dir.join("SKILL.md").as_path())
        );
        assert_eq!(
            resolved[0].description.as_deref(),
            Some("Run independent security and diff audits.")
        );
        assert!(resolved[1].path.is_none());
        assert!(resolved[2].path.is_none());

        let formatted =
            format_curated_skills_section(&skills, dir.path(), &[dir.path().to_path_buf()])
                .unwrap();
        assert!(formatted.contains("Curated Skill Bindings"));
        assert!(formatted.contains("custom-audit"));
        assert!(formatted.contains("Run independent security and diff audits."));
        assert!(formatted.contains("missing-skill-xyz-999 (not installed locally)"));
    }

    #[test]
    fn injects_project_scoped_recall_pitfalls_only_when_has_pitfall_is_true() {
        let dir = tempdir().unwrap();
        let recall_db = dir.path().join("agent-search-v1.sqlite3");
        let engine = RecallEngine::with_paths(
            recall_db,
            dir.path().join("search.sqlite3"),
            dir.path().join("snap.json"),
            dir.path().join("titles.json"),
            RecallEmbeddingConfig::default(),
        );
        engine.store().init().unwrap();
        let rec = RecallSessionRecord {
            session_key: "codex:sess-wal".into(),
            runtime: "codex".into(),
            session_id: "sess-wal".into(),
            title: "Fix SQLite WAL locking".into(),
            project_path: "/tmp/demo-proj".into(),
            updated_at: 1_760_000_000,
            source_signature: "sig1".into(),
        };
        let chunks = vec![
            SessionChunk {
                chunk_index: 0,
                start_line: 1,
                end_line: 4,
                role_summary: "U+A".into(),
                has_pitfall: true,
                full_text: "Root cause: SQLite WAL busy_timeout was unset causing SQLITE_BUSY locking failure under concurrent writers.".into(),
                snippet: "Root cause: SQLite WAL busy_timeout was unset causing SQLITE_BUSY locking failure.".into(),
                content_hash: "hash-wal-1".into(),
            },
        ];
        engine
            .store()
            .upsert_sessions_batch(&[(rec, chunks)])
            .unwrap();

        let node = dummy_node();
        let section =
            format_recall_pitfalls_section("/tmp/demo-proj", &node, Some(&engine)).unwrap();
        assert!(section.contains("Relevant Past Pitfalls"));
        assert!(section.contains("codex:sess-wal"));
        assert!(section.contains("SQLITE_BUSY"));

        // Different project should not leak unrelated pitfalls
        let other = format_recall_pitfalls_section("/tmp/unrelated-repo", &node, Some(&engine));
        assert!(other.is_none());
    }
}
