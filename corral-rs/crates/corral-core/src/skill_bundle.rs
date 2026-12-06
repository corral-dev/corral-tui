//! Bundled agent skill management (`corral skills status|install|uninstall`).
//!
//! Port of legacy `corral.skill_bundle`: installs Corral's bundled `corral` skill
//! (`SKILL.md` + `references/reference.md`) into each active runtime's user skill
//! root (deduplicated by canonical path), tracks ownership in
//! `~/.config/corral/skills/registrations.json`, and never overwrites user-modified skills.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::paths::{config_dir, home_dir, sha256_hex_prefix24};
use crate::shell_env;

pub const BUNDLE_NAMES: &[&str] = &["corral"];
pub const LEGACY_BUNDLE_NAMES: &[&str] = &["corral-search", "corral-delegate"];

const BUNDLED_CORRAL_SKILL_MD: &str = include_str!("../../../../skills/corral/SKILL.md");
const BUNDLED_CORRAL_REF_MD: &str =
    include_str!("../../../../skills/corral/references/reference.md");

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeSkillRoot {
    pub runtime: String,
    pub root: PathBuf,
    pub resolved_root: PathBuf,
    pub available: bool,
    pub root_exists: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SkillActionEntry {
    pub skill: String,
    pub path: PathBuf,
    pub runtimes: Vec<String>,
    pub action: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

pub fn bundle_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

pub fn skills_manifest_path() -> PathBuf {
    config_dir().join("skills").join("registrations.json")
}

pub fn bundled_files(name: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if name == "corral" {
        map.insert("SKILL.md".to_string(), BUNDLED_CORRAL_SKILL_MD.to_string());
        map.insert(
            "references/reference.md".to_string(),
            BUNDLED_CORRAL_REF_MD.to_string(),
        );
    }
    map
}

pub fn file_hashes(files: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    files
        .iter()
        .map(|(k, v)| (k.clone(), sha256_hex_prefix24(v)))
        .collect()
}

pub fn bundle_digest(files: &BTreeMap<String, String>) -> String {
    if files.len() == 1 && files.contains_key("SKILL.md") {
        return sha256_hex_prefix24(&files["SKILL.md"]);
    }
    let hashes = file_hashes(files);
    let payload = serde_json::to_string(&hashes).unwrap_or_default();
    sha256_hex_prefix24(&payload)
}

fn env_path_or(var: &str, default: PathBuf) -> PathBuf {
    std::env::var(var)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or(default)
}

pub fn runtime_roots() -> Vec<RuntimeSkillRoot> {
    let home = home_dir();
    let shared = home.join(".agents").join("skills");
    let xdg = env_path_or("XDG_CONFIG_HOME", home.join(".config"));
    let pi_dir = env_path_or("PI_CODING_AGENT_DIR", home.join(".pi").join("agent"));
    let ag_dir = env_path_or(
        "ANTIGRAVITY_APP_DATA_DIR",
        home.join(".gemini").join("antigravity-cli"),
    );

    let pairs = [
        (
            "claude",
            env_path_or("CLAUDE_CONFIG_DIR", home.join(".claude")).join("skills"),
            "claude",
        ),
        (
            "codex",
            if shared.is_dir() {
                shared.clone()
            } else {
                env_path_or("CODEX_HOME", home.join(".codex")).join("skills")
            },
            "codex",
        ),
        ("opencode", xdg.join("opencode").join("skills"), "opencode"),
        (
            "cursor",
            home.join(".cursor").join("skills"),
            "cursor-agent",
        ),
        (
            "pi",
            if shared.is_dir() {
                shared
            } else {
                pi_dir.join("skills")
            },
            "pi",
        ),
        ("antigravity", ag_dir.join("skills"), "agy"),
    ];

    pairs
        .into_iter()
        .map(|(rt, root, bin)| {
            let resolved = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
            let available = shell_env::which(bin).is_some()
                || (rt == "cursor" && shell_env::which("agent").is_some());
            let root_exists = resolved.is_dir();
            RuntimeSkillRoot {
                runtime: rt.to_string(),
                root,
                resolved_root: resolved,
                available,
                root_exists,
            }
        })
        .collect()
}

fn now_unix_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn load_manifest(path: &Path) -> Value {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}))
}

fn save_manifest(path: &Path, data: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(data)?;
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp)?;
    f.write_all(&bytes)?;
    let _ = f.sync_all();
    fs::rename(&tmp, path).with_context(|| {
        let _ = fs::remove_file(&tmp);
        format!("failed committing {}", path.display())
    })?;
    Ok(())
}

fn recorded_files(record: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(files) = record.get("files").and_then(Value::as_object) {
        for (k, v) in files {
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), s.to_string());
            }
        }
    } else if let Some(h) = record
        .get("hash")
        .or_else(|| record.get("digest"))
        .and_then(Value::as_str)
    {
        out.insert("SKILL.md".to_string(), h.to_string());
    }
    out
}

fn is_symlink_path(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
}

fn inspect_skill_state(skill_dir: &Path, name: &str, manifest: &Value) -> String {
    if is_symlink_path(skill_dir)
        || is_symlink_path(&skill_dir.join("SKILL.md"))
        || is_symlink_path(&skill_dir.join("references"))
    {
        return "conflict".to_string();
    }
    if !skill_dir.exists() {
        return "missing".to_string();
    }
    let key = skill_dir.to_string_lossy().into_owned();
    let record = manifest.pointer("/installed").and_then(|m| m.get(&key));
    let Some(rec) = record else {
        return "conflict".to_string();
    };
    if !skill_dir.is_dir() {
        return "conflict".to_string();
    }
    let expected_files = recorded_files(rec);
    if expected_files.is_empty() {
        return "conflict".to_string();
    }
    for (rel, expected_hash) in &expected_files {
        let target = skill_dir.join(rel);
        if is_symlink_path(&target) {
            return "conflict".to_string();
        }
        if !target.is_file() {
            return "modified".to_string();
        }
        let Ok(content) = fs::read_to_string(&target) else {
            return "conflict".to_string();
        };
        if sha256_hex_prefix24(&content) != *expected_hash {
            return "modified".to_string();
        }
    }
    if !BUNDLE_NAMES.contains(&name) {
        return "outdated".to_string();
    }
    let target_hashes = file_hashes(&bundled_files(name));
    if expected_files != target_hashes {
        return "outdated".to_string();
    }
    "current".to_string()
}

fn deduplicated_targets(runtime: Option<&str>) -> Vec<(PathBuf, Vec<String>, Vec<PathBuf>)> {
    let mut order: Vec<PathBuf> = Vec::new();
    let mut map: BTreeMap<PathBuf, (Vec<String>, Vec<PathBuf>)> = BTreeMap::new();
    for entry in runtime_roots() {
        if let Some(rt) = runtime {
            if entry.runtime != rt {
                continue;
            }
        }
        if !entry.available && !entry.root_exists {
            continue;
        }
        let key = entry.resolved_root.clone();
        if !map.contains_key(&key) {
            order.push(key.clone());
        }
        let val = map.entry(key).or_insert_with(|| (Vec::new(), Vec::new()));
        val.0.push(entry.runtime);
        val.1.push(entry.root);
    }
    order
        .into_iter()
        .filter_map(|k| map.remove(&k).map(|(rts, roots)| (k, rts, roots)))
        .collect()
}

pub fn status(runtime: Option<&str>) -> Value {
    let manifest_p = skills_manifest_path();
    let manifest = load_manifest(&manifest_p);
    let targets: Vec<Value> = deduplicated_targets(runtime)
        .into_iter()
        .map(|(resolved_root, runtimes, roots)| {
            let mut skills = serde_json::Map::new();
            for &name in BUNDLE_NAMES {
                let state = inspect_skill_state(&resolved_root.join(name), name, &manifest);
                skills.insert(name.to_string(), Value::String(state));
            }
            json!({
                "resolved_root": resolved_root,
                "runtimes": runtimes,
                "roots": roots,
                "skills": skills,
            })
        })
        .collect();
    let rts: Vec<RuntimeSkillRoot> = runtime_roots()
        .into_iter()
        .filter(|r| runtime.is_none_or(|rt| r.runtime == rt))
        .collect();
    json!({
        "bundle_version": bundle_version(),
        "skills": BUNDLE_NAMES,
        "targets": targets,
        "runtimes": rts,
        "manifest": manifest_p,
        "note": "File presence is not proof that a runtime loaded the skill; start a fresh session to verify.",
    })
}

pub fn install(dry_run: bool, runtime: Option<&str>) -> Result<Value> {
    let manifest_p = skills_manifest_path();
    let mut manifest = load_manifest(&manifest_p);
    let mut actions = Vec::new();
    let mut conflicts = Vec::new();
    let mut dirty = false;

    for (resolved_root, runtimes, _) in deduplicated_targets(runtime) {
        for &name in BUNDLE_NAMES {
            let skill_dir = resolved_root.join(name);
            let state = inspect_skill_state(&skill_dir, name, &manifest);
            let action = match state.as_str() {
                "missing" => "create",
                "outdated" => "update",
                "current" => "unchanged",
                _ => "conflict",
            };
            let files = bundled_files(name);
            let fhashes = file_hashes(&files);
            let digest = bundle_digest(&files);
            let key = skill_dir.to_string_lossy().into_owned();

            let mut entry = SkillActionEntry {
                skill: name.to_string(),
                path: skill_dir.clone(),
                runtimes: runtimes.clone(),
                action: action.to_string(),
                state,
                hint: None,
            };

            if action == "conflict" {
                entry.hint = Some(
                    "A same-name skill Corral did not write (or one edited since) exists; Corral leaves it untouched. Remove or rename it, then run corral skills install."
                        .to_string(),
                );
                conflicts.push(serde_json::to_value(&entry)?);
            } else if !dry_run {
                if action == "create" || action == "update" {
                    fs::create_dir_all(&skill_dir)?;
                    for (rel, content) in &files {
                        let dest = skill_dir.join(rel);
                        if let Some(p) = dest.parent() {
                            fs::create_dir_all(p)?;
                        }
                        fs::write(&dest, content)?;
                    }
                    dirty = true;
                }
                let installed = manifest
                    .as_object_mut()
                    .unwrap()
                    .entry("installed")
                    .or_insert_with(|| json!({}));
                if let Some(map) = installed.as_object_mut() {
                    map.insert(
                        key,
                        json!({
                            "skill": name,
                            "hash": digest,
                            "digest": digest,
                            "files": fhashes,
                            "version": bundle_version(),
                            "at": now_unix_f64(),
                        }),
                    );
                    dirty = true;
                }
            }
            actions.push(serde_json::to_value(&entry)?);
        }
    }

    if dirty && !dry_run {
        if let Some(obj) = manifest.as_object_mut() {
            obj.insert("bundle_version".to_string(), json!(bundle_version()));
            obj.insert("checked_at".to_string(), json!(now_unix_f64()));
        }
        save_manifest(&manifest_p, &manifest)?;
    }

    let changed = actions.iter().any(|a| {
        matches!(
            a.get("action").and_then(Value::as_str),
            Some("create" | "update")
        )
    });
    let st = if dry_run {
        "planned"
    } else if changed {
        "applied"
    } else {
        "unchanged"
    };
    Ok(json!({
        "dry_run": dry_run,
        "status": st,
        "actions": actions,
        "conflicts": conflicts,
        "bundle_version": bundle_version(),
    }))
}

pub fn uninstall(dry_run: bool, runtime: Option<&str>) -> Result<Value> {
    let manifest_p = skills_manifest_path();
    let mut manifest = load_manifest(&manifest_p);
    let mut actions = Vec::new();
    let mut to_remove = Vec::new();
    let allowed_roots: BTreeSet<PathBuf> = deduplicated_targets(runtime)
        .into_iter()
        .map(|(r, _, _)| r)
        .collect();

    let installed_keys: Vec<String> = manifest
        .pointer("/installed")
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();

    for path_str in installed_keys {
        let skill_dir = PathBuf::from(&path_str);
        if runtime.is_some()
            && !skill_dir
                .parent()
                .is_some_and(|p| allowed_roots.contains(p))
        {
            continue;
        }
        let name = manifest
            .pointer("/installed")
            .and_then(|m| m.get(&path_str))
            .and_then(|r| r.get("skill"))
            .and_then(Value::as_str)
            .unwrap_or("corral")
            .to_string();
        let state = inspect_skill_state(&skill_dir, &name, &manifest);
        let removable = matches!(state.as_str(), "current" | "outdated");
        let action = if removable {
            "remove"
        } else if state == "missing" {
            "forget"
        } else {
            "keep_modified"
        };
        if !dry_run && (removable || state == "missing") {
            if removable {
                let rec = manifest
                    .pointer("/installed")
                    .and_then(|m| m.get(&path_str))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                for rel in recorded_files(&rec).keys() {
                    let _ = fs::remove_file(skill_dir.join(rel));
                }
                let refs = skill_dir.join("references");
                if refs.is_dir() && fs::read_dir(&refs).is_ok_and(|mut d| d.next().is_none()) {
                    let _ = fs::remove_dir(&refs);
                }
                if skill_dir.is_dir()
                    && fs::read_dir(&skill_dir).is_ok_and(|mut d| d.next().is_none())
                {
                    let _ = fs::remove_dir(&skill_dir);
                }
            }
            to_remove.push(path_str.clone());
        }
        actions.push(json!({
            "skill": name,
            "path": skill_dir,
            "action": action,
            "state": state,
        }));
    }

    if !dry_run && !to_remove.is_empty() {
        if let Some(map) = manifest
            .pointer_mut("/installed")
            .and_then(Value::as_object_mut)
        {
            for k in to_remove {
                map.remove(&k);
            }
        }
        save_manifest(&manifest_p, &manifest)?;
    }

    Ok(json!({
        "dry_run": dry_run,
        "actions": actions,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_corral_skill_and_digest_are_non_empty() {
        let files = bundled_files("corral");
        assert!(files.contains_key("SKILL.md"));
        assert!(files.contains_key("references/reference.md"));
        assert_eq!(bundle_digest(&files).len(), 24);
    }

    #[test]
    fn inspect_detects_missing_current_and_modified() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-skill-bundle-{nanos}"));
        let skill_dir = root.join("corral");
        let files = bundled_files("corral");
        let hashes = file_hashes(&files);
        let manifest = json!({
            "installed": {
                skill_dir.to_string_lossy().to_string(): {
                    "skill": "corral",
                    "files": hashes,
                }
            }
        });
        assert_eq!(
            inspect_skill_state(&skill_dir, "corral", &manifest),
            "missing"
        );

        fs::create_dir_all(skill_dir.join("references")).unwrap();
        for (rel, content) in &files {
            fs::write(skill_dir.join(rel), content).unwrap();
        }
        assert_eq!(
            inspect_skill_state(&skill_dir, "corral", &manifest),
            "current"
        );

        fs::write(skill_dir.join("SKILL.md"), "user edited").unwrap();
        assert_eq!(
            inspect_skill_state(&skill_dir, "corral", &manifest),
            "modified"
        );
        let _ = fs::remove_dir_all(root);
    }
}
