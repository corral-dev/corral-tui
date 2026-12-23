//! Composer completions (`session.skills` and `session.files`) with full
//! multi-runtime skill discovery, `git ls-files` respect for `.gitignore`,
//! `dir` metadata, and fuzzy ranking.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

const SKILLS_CACHE_TTL: Duration = Duration::from_secs(15);

#[derive(Clone)]
struct CachedSkillEntry {
    name: String,
    name_lower: String,
    segments: Vec<String>,
    initials: String,
    description: String,
    desc_lower: String,
    scope: &'static str,
    path: String,
}

struct CachedSkillBucket {
    fetched_at: Instant,
    dir_mtimes: Vec<Option<SystemTime>>,
    items: Vec<CachedSkillEntry>,
}

type SkillCacheMap = HashMap<Vec<(PathBuf, &'static str)>, CachedSkillBucket>;

fn skills_cache() -> &'static Mutex<SkillCacheMap> {
    static CACHE: OnceLock<Mutex<SkillCacheMap>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn snapshot_dir_mtimes(roots: &[(PathBuf, &'static str)]) -> Vec<Option<SystemTime>> {
    roots
        .iter()
        .map(|(root, _)| fs::metadata(root).and_then(|m| m.modified()).ok())
        .collect()
}

fn extract_skill_description(skill_md: &Path) -> String {
    let Ok(raw) = fs::read_to_string(skill_md) else {
        return String::new();
    };
    let mut in_frontmatter = false;
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if idx == 0 && trimmed == "---" {
            in_frontmatter = true;
            continue;
        }
        if in_frontmatter {
            if trimmed == "---" {
                break;
            }
            if let Some(rest) = trimmed.strip_prefix("description:") {
                return rest.trim().trim_matches('"').trim_matches('\'').to_string();
            }
        }
    }
    String::new()
}

fn load_all_skills_cached(roots: &[(PathBuf, &'static str)]) -> Vec<CachedSkillEntry> {
    let key: Vec<(PathBuf, &'static str)> = roots.to_vec();
    let mtimes = snapshot_dir_mtimes(roots);
    {
        let guard = skills_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(bucket) = guard.get(&key) {
            if bucket.fetched_at.elapsed() < SKILLS_CACHE_TTL && bucket.dir_mtimes == mtimes {
                return bucket.items.clone();
            }
        }
    }

    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for (root, scope) in roots {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let skill_md = path.join("SKILL.md");
            if !skill_md.is_file() {
                continue;
            }
            let name_lower = name.to_ascii_lowercase();
            if !seen.insert(name_lower.clone()) {
                continue;
            }
            let description = extract_skill_description(&skill_md);
            let desc_lower = description.to_ascii_lowercase();
            let segments = skill_name_segments(name);
            let initials = skill_initials(&segments);
            items.push(CachedSkillEntry {
                name: name.to_string(),
                name_lower,
                segments,
                initials,
                description,
                desc_lower,
                scope,
                path: skill_md.display().to_string(),
            });
        }
    }

    let mut guard = skills_cache().lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() > 64 {
        guard.clear();
    }
    guard.insert(
        key,
        CachedSkillBucket {
            fetched_at: Instant::now(),
            dir_mtimes: mtimes,
            items: items.clone(),
        },
    );
    items
}

fn skill_name_segments(name: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut prev_is_lower = false;

    for ch in name.chars() {
        if !ch.is_alphanumeric() {
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
            prev_is_lower = false;
            continue;
        }
        if !current.is_empty() && prev_is_lower && ch.is_uppercase() {
            segments.push(std::mem::take(&mut current));
        }
        for lower in ch.to_lowercase() {
            current.push(lower);
        }
        prev_is_lower = ch.is_lowercase();
    }
    if !current.is_empty() {
        segments.push(current);
    }
    segments
}

fn skill_initials(segments: &[String]) -> String {
    segments.iter().filter_map(|s| s.chars().next()).collect()
}

fn matches_multi_segment(segments: &[String], q: &str) -> bool {
    if segments.len() < 2 {
        return false;
    }
    if q.chars().any(|c| !c.is_alphanumeric()) {
        let q_tokens: Vec<&str> = q
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| !t.is_empty())
            .collect();
        if q_tokens.len() < 2 {
            return false;
        }
        let mut seg_idx = 0usize;
        for token in q_tokens {
            let mut matched = false;
            while seg_idx < segments.len() {
                let candidate = &segments[seg_idx];
                seg_idx += 1;
                if candidate.starts_with(token) {
                    matched = true;
                    break;
                }
            }
            if !matched {
                return false;
            }
        }
        return true;
    }

    let q_chars: Vec<char> = q.chars().collect();
    if q_chars.len() < 2 {
        return false;
    }
    let seg_chars: Vec<Vec<char>> = segments.iter().map(|s| s.chars().collect()).collect();
    let q_len = q_chars.len();
    let mut visited = vec![false; (seg_chars.len() + 1) * (q_len + 1) * 3];

    fn dfs(
        seg_chars: &[Vec<char>],
        q_chars: &[char],
        seg_idx: usize,
        q_idx: usize,
        matched_segs: usize,
        visited: &mut [bool],
    ) -> bool {
        let m = matched_segs.min(2);
        if q_idx == q_chars.len() {
            return m >= 2;
        }
        if seg_idx == seg_chars.len() {
            return false;
        }
        let q_stride = q_chars.len() + 1;
        let visit_idx = (seg_idx * q_stride + q_idx) * 3 + m;
        if visited[visit_idx] {
            return false;
        }
        if dfs(seg_chars, q_chars, seg_idx + 1, q_idx, m, visited) {
            return true;
        }
        let seg = &seg_chars[seg_idx];
        let max_take = seg.len().min(q_chars.len() - q_idx);
        for take in 0..max_take {
            if seg[take] != q_chars[q_idx + take] {
                break;
            }
            if dfs(
                seg_chars,
                q_chars,
                seg_idx + 1,
                q_idx + take + 1,
                (m + 1).min(2),
                visited,
            ) {
                return true;
            }
        }
        visited[visit_idx] = true;
        false
    }

    dfs(&seg_chars, &q_chars, 0, 0, 0, &mut visited)
}

fn skill_match_tier_prepared(
    name_lower: &str,
    segments: &[String],
    initials: &str,
    desc_lower: &str,
    q: &str,
) -> Option<u8> {
    if q.is_empty() {
        return Some(0);
    }
    if name_lower == q {
        return Some(0);
    }
    if name_lower.starts_with(q) {
        return Some(1);
    }
    if segments.iter().any(|s| s == q) {
        return Some(2);
    }
    if segments.iter().any(|s| s.starts_with(q)) {
        return Some(3);
    }
    if q.chars().count() >= 2 {
        if initials == q {
            return Some(4);
        }
        if initials.starts_with(q) {
            return Some(5);
        }
        if matches_multi_segment(segments, q) {
            return Some(6);
        }
    }
    if name_lower.contains(q) {
        return Some(7);
    }
    if desc_lower.contains(q) {
        return Some(8);
    }
    None
}

/// Computes the match priority tier (`0` = exact name, `8` = description substring)
/// for a skill against `query`. Returns `None` when the skill does not match.
pub fn skill_match_tier(name: &str, description: &str, query: &str) -> Option<u8> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Some(0);
    }
    let name_lower = name.to_lowercase();
    let segments = skill_name_segments(name);
    let initials = skill_initials(&segments);
    let desc_lower = description.to_lowercase();
    skill_match_tier_prepared(&name_lower, &segments, &initials, &desc_lower, &q)
}

pub fn list_session_skills_in(
    roots: &[(PathBuf, &'static str)],
    query: &str,
    limit: usize,
) -> Vec<Value> {
    let q = query.trim().to_lowercase();
    let cap = limit.clamp(1, 500);
    let items = load_all_skills_cached(roots);

    let mut rows: Vec<(u8, &CachedSkillEntry)> = items
        .iter()
        .filter_map(|item| {
            skill_match_tier_prepared(
                &item.name_lower,
                &item.segments,
                &item.initials,
                &item.desc_lower,
                &q,
            )
            .map(|tier| (tier, item))
        })
        .collect();

    rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name.cmp(&b.1.name)));
    rows.truncate(cap);
    rows.into_iter()
        .map(|(_, item)| {
            json!({
                "name": item.name,
                "description": item.description,
                "scope": item.scope,
                "path": item.path,
            })
        })
        .collect()
}

pub fn list_session_skills(runtime: &str, cwd: &str, query: &str, limit: usize) -> Vec<Value> {
    let home = crate::paths::home_dir();
    let mut roots: Vec<(PathBuf, &'static str)> = Vec::new();

    if !cwd.trim().is_empty() {
        let base = PathBuf::from(cwd);
        roots.push((base.join(".agents").join("skills"), "project"));
        roots.push((base.join(".claude").join("skills"), "project"));
        roots.push((base.join(".codex").join("skills"), "project"));
        roots.push((base.join(".cursor").join("skills"), "project"));
        roots.push((base.join(".opencode").join("skills"), "project"));
    }

    let rt = runtime.trim().to_ascii_lowercase();
    match rt.as_str() {
        "claude" => roots.push((home.join(".claude").join("skills"), "user")),
        "codex" => roots.push((home.join(".codex").join("skills"), "user")),
        "opencode" => roots.push((home.join(".config").join("opencode").join("skills"), "user")),
        "cursor" => roots.push((home.join(".cursor").join("skills"), "user")),
        "pi" => roots.push((home.join(".pi").join("agent").join("skills"), "user")),
        "antigravity" => {
            roots.push((
                home.join(".gemini").join("antigravity-cli").join("skills"),
                "user",
            ));
            roots.push((home.join(".gemini").join("config").join("skills"), "user"));
        }
        _ => {}
    }

    roots.push((home.join(".agents").join("skills"), "user"));
    roots.push((home.join(".claude").join("skills"), "user"));
    roots.push((home.join(".codex").join("skills"), "user"));
    roots.push((home.join(".config").join("opencode").join("skills"), "user"));
    roots.push((home.join(".cursor").join("skills"), "user"));
    roots.push((home.join(".pi").join("agent").join("skills"), "user"));
    roots.push((
        home.join(".gemini").join("antigravity-cli").join("skills"),
        "user",
    ));

    let mut deduped: Vec<(PathBuf, &'static str)> = Vec::with_capacity(roots.len());
    let mut seen_roots: HashSet<PathBuf> = HashSet::new();
    for (r, scope) in roots {
        if seen_roots.insert(r.clone()) {
            deduped.push((r, scope));
        }
    }
    list_session_skills_in(&deduped, query, limit)
}

fn fuzzy_score(path: &str, q: &str) -> Option<i32> {
    if q.is_empty() {
        return Some(0);
    }
    let lower = path.to_ascii_lowercase();
    let file_name = Path::new(&lower)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&lower);
    if file_name == q {
        return Some(1000);
    }
    if file_name.starts_with(q) {
        return Some(800 - (path.len() as i32).min(200));
    }
    if file_name.contains(q) {
        return Some(600 - (path.len() as i32).min(200));
    }
    if lower.contains(q) {
        return Some(400 - (path.len() as i32).min(200));
    }
    let mut qi = q.chars();
    let mut cur = qi.next()?;
    for ch in lower.chars() {
        if ch == cur {
            if let Some(next) = qi.next() {
                cur = next;
            } else {
                return Some(200 - (path.len() as i32).min(150));
            }
        }
    }
    None
}

fn walk_fallback(root: &Path, cur: &Path, depth: usize, out: &mut Vec<(String, bool)>) {
    if depth > 6 || out.len() >= 4000 {
        return;
    }
    let Ok(entries) = fs::read_dir(cur) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with('.')
            || matches!(
                name,
                "node_modules" | "target" | "dist" | "build" | "__pycache__" | ".git" | ".venv"
            )
        {
            continue;
        }
        let Ok(rel) = p.strip_prefix(root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().to_string();
        if p.is_dir() {
            out.push((rel_str, true));
            walk_fallback(root, &p, depth + 1, out);
        } else {
            out.push((rel_str, false));
        }
    }
}

pub fn list_workspace_files(cwd: &str, query: &str, limit: usize) -> Vec<Value> {
    let root = Path::new(cwd);
    if cwd.trim().is_empty() || !root.is_dir() {
        return Vec::new();
    }
    let cap = limit.clamp(1, 500);
    let q = query.trim().to_ascii_lowercase();

    let mut entries: Vec<(String, bool)> = Vec::new();
    let mut used_git = false;
    if let Ok(out) = Command::new("git")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_PREFIX")
        .args([
            "-C",
            cwd,
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .output()
    {
        if out.status.success() {
            used_git = true;
            let mut dirs = HashSet::new();
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let rel = line.trim();
                if rel.is_empty() {
                    continue;
                }
                if let Some(parent) = Path::new(rel).parent() {
                    let pstr = parent.to_string_lossy().to_string();
                    if !pstr.is_empty() && dirs.insert(pstr.clone()) {
                        entries.push((pstr, true));
                    }
                }
                entries.push((rel.to_string(), false));
            }
        }
    }
    if !used_git {
        walk_fallback(root, root, 0, &mut entries);
    }

    let mut scored: Vec<(i32, String, bool)> = entries
        .into_iter()
        .filter_map(|(rel, is_dir)| fuzzy_score(&rel, &q).map(|score| (score, rel, is_dir)))
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.truncate(cap);

    scored
        .into_iter()
        .map(|(_, rel, is_dir)| {
            json!({
                "path": rel,
                "dir": is_dir,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_and_filters_skills_with_dedupe() {
        let tmp = std::env::temp_dir().join(format!("corral-skills-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let r1 = tmp.join("project");
        let r2 = tmp.join("user");
        fs::create_dir_all(r1.join("alpha")).unwrap();
        fs::write(
            r1.join("alpha/SKILL.md"),
            "---\nname: alpha\ndescription: Project alpha\n---\n",
        )
        .unwrap();
        fs::create_dir_all(r2.join("alpha")).unwrap();
        fs::write(
            r2.join("alpha/SKILL.md"),
            "---\nname: alpha\ndescription: User alpha\n---\n",
        )
        .unwrap();
        fs::create_dir_all(r2.join("beta")).unwrap();
        fs::write(
            r2.join("beta/SKILL.md"),
            "---\nname: beta\ndescription: Beta helper\n---\n",
        )
        .unwrap();

        let all = list_session_skills_in(&[(r1.clone(), "project"), (r2.clone(), "user")], "", 20);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0]["name"], "alpha");
        assert_eq!(all[0]["scope"], "project");

        let filtered = list_session_skills_in(&[(r1, "project"), (r2, "user")], "beta", 20);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0]["name"], "beta");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn skill_ranking_puts_segment_matches_before_description_matches() {
        let tmp = std::env::temp_dir().join(format!("corral-skills-rank-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let root = tmp.join("user");
        let fixtures = [
            (
                "agents-md-edit",
                "Update AGENTS.md; for docs use repomem-sync",
            ),
            ("repomem-compact", "Compact cards; not for repomem-sync"),
            ("repomem-sync", "Capture session decisions into memory"),
            ("repomem-xray", "Onboard repo; do not use for repomem-sync"),
            ("corral-smartlist", "Smart session list"),
            ("product-demo", "Record product walkthrough demos"),
            ("version-bump", "Bump release versions"),
            ("macos-window-screenshot", "Capture macOS windows"),
            ("apple-app-icon-pack", "Design Apple app icons"),
        ];
        for (name, desc) in fixtures {
            fs::create_dir_all(root.join(name)).unwrap();
            fs::write(
                root.join(name).join("SKILL.md"),
                format!("---\nname: {name}\ndescription: {desc}\n---\n"),
            )
            .unwrap();
        }
        let roots = [(root, "user")];

        let sync_names: Vec<String> = list_session_skills_in(&roots, "sync", 20)
            .into_iter()
            .filter_map(|v| v["name"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(sync_names[0], "repomem-sync");
        assert_eq!(
            &sync_names[1..],
            &["agents-md-edit", "repomem-compact", "repomem-xray"]
        );

        let rs_rows = list_session_skills_in(&roots, "rs", 20);
        let rs_names: Vec<&str> = rs_rows.iter().filter_map(|v| v["name"].as_str()).collect();
        assert_eq!(rs_names, vec!["repomem-sync", "version-bump"]);
        assert!(!rs_names.contains(&"corral-smartlist"));
        assert!(!rs_names.contains(&"product-demo"));

        let rsy_rows = list_session_skills_in(&roots, "rsy", 20);
        assert_eq!(rsy_rows.len(), 1);
        assert_eq!(rsy_rows[0]["name"], "repomem-sync");

        let dash_rows = list_session_skills_in(&roots, "r-s", 20);
        assert_eq!(dash_rows.len(), 1);
        assert_eq!(dash_rows[0]["name"], "repomem-sync");

        let resy_rows = list_session_skills_in(&roots, "re-sy", 20);
        assert_eq!(resy_rows.len(), 1);
        assert_eq!(resy_rows[0]["name"], "repomem-sync");

        let mws_rows = list_session_skills_in(&roots, "mws", 20);
        assert_eq!(mws_rows[0]["name"], "macos-window-screenshot");

        let ms_rows = list_session_skills_in(&roots, "ms", 20);
        assert_eq!(ms_rows[0]["name"], "macos-window-screenshot");

        let aa_rows = list_session_skills_in(&roots, "aa", 20);
        assert_eq!(aa_rows[0]["name"], "apple-app-icon-pack");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn skill_match_tier_covers_full_precedence_and_camelcase() {
        assert_eq!(skill_match_tier("sync", "", "sync"), Some(0));
        assert_eq!(skill_match_tier("sync-tool", "", "sync"), Some(1));
        assert_eq!(skill_match_tier("repomem-sync", "", "sync"), Some(2));
        assert_eq!(skill_match_tier("repomem-syncing", "", "sync"), Some(3));
        assert_eq!(skill_match_tier("repomem-sync", "", "rs"), Some(4));
        assert_eq!(
            skill_match_tier("macos-window-screenshot", "", "mw"),
            Some(5)
        );
        assert_eq!(
            skill_match_tier("macos-window-screenshot", "", "ms"),
            Some(6)
        );
        assert_eq!(skill_match_tier("repomem-sync", "", "rsy"), Some(6));
        assert_eq!(skill_match_tier("repomem-sync", "", "r-s"), Some(6));
        assert_eq!(skill_match_tier("repomem-sync", "", "re-sy"), Some(6));
        assert_eq!(skill_match_tier("version-bump", "", "rs"), Some(7));
        assert_eq!(
            skill_match_tier("agents-md-edit", "Use repomem-sync", "sync"),
            Some(8)
        );
        assert_eq!(skill_match_tier("corral-smartlist", "", "rs"), None);
        assert_eq!(skill_match_tier("mySkillTool", "", "mst"), Some(4));
        assert_eq!(skill_match_tier("alpha", "", ""), Some(0));
    }

    #[test]
    fn workspace_files_includes_dir_flag() {
        let tmp = std::env::temp_dir().join(format!("corral-files-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();
        fs::write(tmp.join("src/main.rs"), "fn main() {}\n").unwrap();
        let rows = list_workspace_files(tmp.to_str().unwrap(), "main", 20);
        assert!(rows
            .iter()
            .any(|r| r["path"] == "src/main.rs" && r["dir"] == false));
        let all = list_workspace_files(tmp.to_str().unwrap(), "", 20);
        assert!(all.iter().any(|r| r["path"] == "src" && r["dir"] == true));
        let _ = fs::remove_dir_all(&tmp);
    }
}
