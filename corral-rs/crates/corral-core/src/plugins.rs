//! External plugin registry, manifest/index management, CLI dispatch, and
//! stdio JSON-RPC bridge compatible with `~/.config/corral/plugins/`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::paths::plugins_dir;

pub const PLUGIN_INDEX_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ExternalDep {
    pub name: String,
    #[serde(default)]
    pub minimum_version: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PluginManifest {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub core_api: String,
    #[serde(default)]
    pub runtime: String,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub entrypoint: String,
    #[serde(default)]
    pub rpc_args: Vec<String>,
    #[serde(default)]
    pub describe_file: Option<String>,
    #[serde(default)]
    pub skills_dir: Option<String>,
    #[serde(default)]
    pub session_hide_prefixes: Vec<String>,
    #[serde(default)]
    pub remote_namespaces: Vec<String>,
    #[serde(default)]
    pub external_dependencies: Vec<ExternalDep>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub source: Option<Value>,
}

fn default_schema_version() -> u32 {
    PLUGIN_INDEX_SCHEMA_VERSION
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PluginIndexEntry {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub core_api: String,
    #[serde(default)]
    pub runtime: String,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub entrypoint: String,
    #[serde(default)]
    pub rpc_args: Vec<String>,
    #[serde(default)]
    pub describe_file: Option<String>,
    #[serde(default)]
    pub skills_dir: Option<String>,
    #[serde(default)]
    pub session_hide_prefixes: Vec<String>,
    #[serde(default)]
    pub remote_namespaces: Vec<String>,
    #[serde(default)]
    pub external_dependencies: Vec<ExternalDep>,
    #[serde(default)]
    pub plugin_dir: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub source: Option<Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PluginIndex {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub generated_at: String,
    #[serde(default)]
    pub commands: BTreeMap<String, String>,
    #[serde(default)]
    pub session_hide_prefixes: Vec<String>,
    #[serde(default)]
    pub remote_namespaces: BTreeMap<String, String>,
    #[serde(default)]
    pub plugins: BTreeMap<String, PluginIndexEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginDoctorEntry {
    pub name: String,
    pub version: String,
    pub enabled: bool,
    pub runtime: String,
    pub entrypoint: String,
    pub entrypoint_exists: bool,
    pub entrypoint_executable: bool,
    pub describe_exists: bool,
    pub commands: Vec<String>,
    pub missing_dependencies: Vec<String>,
    pub ok: bool,
}

fn resolve_rel(base: &Path, rel: &str) -> String {
    let p = Path::new(rel);
    if p.is_absolute() {
        rel.to_string()
    } else {
        base.join(p).to_string_lossy().into_owned()
    }
}

fn now_iso_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{secs}")
}

fn find_in_path(bin: &str) -> bool {
    crate::shell_env::which(bin).is_some()
}

fn parse_semver_tuple(raw: &str) -> Option<Vec<u64>> {
    for token in raw.split(|c: char| c.is_whitespace() || c == ',' || c == ';') {
        let clean = token.trim_start_matches(['v', 'V']);
        if clean.chars().next().is_some_and(|c| c.is_ascii_digit()) && clean.contains('.') {
            let nums: Vec<u64> = clean
                .split('.')
                .map(|part| {
                    part.chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect::<String>()
                })
                .filter(|s| !s.is_empty())
                .filter_map(|s| s.parse().ok())
                .collect();
            if !nums.is_empty() {
                return Some(nums);
            }
        }
    }
    None
}

fn meets_minimum_version(found: &[u64], min_req: &[u64]) -> bool {
    let max_len = found.len().max(min_req.len());
    for i in 0..max_len {
        let a = *found.get(i).unwrap_or(&0);
        let b = *min_req.get(i).unwrap_or(&0);
        if a != b {
            return a > b;
        }
    }
    true
}

fn check_dep_minimum_version(bin: &str, min_version: &str) -> Option<String> {
    let min_tuple = parse_semver_tuple(min_version)?;
    let exe = crate::shell_env::which(bin)?;
    let out = Command::new(exe)
        .arg("--version")
        .env("PATH", crate::shell_env::resolved_path())
        .output()
        .ok()?;
    let text = format!(
        "{} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let found = parse_semver_tuple(&text)?;
    if meets_minimum_version(&found, &min_tuple) {
        None
    } else {
        let found_str = found
            .iter()
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(".");
        Some(format!("{bin} ({found_str} < {min_version})"))
    }
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Scans `plugins_root/*/plugin.json` and builds a `PluginIndex` in memory.
pub fn scan_plugins_in(plugins_root: &Path) -> PluginIndex {
    let mut index = PluginIndex {
        schema_version: PLUGIN_INDEX_SCHEMA_VERSION,
        generated_at: now_iso_utc(),
        ..Default::default()
    };
    let Ok(entries) = std::fs::read_dir(plugins_root) else {
        return index;
    };
    let mut hide_set = BTreeSet::new();
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();

    for dir in dirs {
        let manifest_path = dir.join("plugin.json");
        let Ok(raw) = std::fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<PluginManifest>(&raw) else {
            continue;
        };
        if manifest.name.trim().is_empty() {
            continue;
        }
        let entrypoint = if manifest.entrypoint.trim().is_empty() {
            String::new()
        } else {
            resolve_rel(&dir, &manifest.entrypoint)
        };
        let describe_file = manifest
            .describe_file
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| resolve_rel(&dir, s));
        let skills_dir = manifest
            .skills_dir
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| resolve_rel(&dir, s));

        if manifest.enabled {
            for cmd in &manifest.commands {
                if !cmd.trim().is_empty() {
                    index.commands.insert(cmd.clone(), manifest.name.clone());
                }
            }
            for prefix in &manifest.session_hide_prefixes {
                if !prefix.is_empty() {
                    hide_set.insert(prefix.clone());
                }
            }
            for ns in &manifest.remote_namespaces {
                if !ns.trim().is_empty() {
                    index
                        .remote_namespaces
                        .insert(ns.clone(), manifest.name.clone());
                }
            }
        }

        index.plugins.insert(
            manifest.name.clone(),
            PluginIndexEntry {
                version: manifest.version,
                description: manifest.description,
                core_api: manifest.core_api,
                runtime: manifest.runtime,
                commands: manifest.commands,
                entrypoint,
                rpc_args: manifest.rpc_args,
                describe_file,
                skills_dir,
                session_hide_prefixes: manifest.session_hide_prefixes,
                remote_namespaces: manifest.remote_namespaces,
                external_dependencies: manifest.external_dependencies,
                plugin_dir: dir.to_string_lossy().into_owned(),
                enabled: manifest.enabled,
                source: manifest.source,
            },
        );
    }

    index.session_hide_prefixes = hide_set.into_iter().collect();
    index
}

/// Loads `index.json` from `plugins_root`, falling back to scanning `*/plugin.json`.
pub fn load_plugin_index_from(plugins_root: &Path) -> PluginIndex {
    let idx_path = plugins_root.join("index.json");
    if let Ok(raw) = std::fs::read_to_string(&idx_path) {
        if let Ok(idx) = serde_json::from_str::<PluginIndex>(&raw) {
            return idx;
        }
    }
    scan_plugins_in(plugins_root)
}

pub fn load_plugin_index() -> PluginIndex {
    load_plugin_index_from(&plugins_dir())
}

/// Rebuilds `index.json` atomically from `plugins_root/*/plugin.json`.
pub fn rebuild_plugin_index_in(plugins_root: &Path) -> Result<PluginIndex> {
    std::fs::create_dir_all(plugins_root)
        .with_context(|| format!("failed creating plugins dir {}", plugins_root.display()))?;
    let idx = scan_plugins_in(plugins_root);
    let idx_path = plugins_root.join("index.json");
    let tmp = plugins_root.join(format!("index.json.tmp-{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(&idx)?;
    std::fs::write(&tmp, &bytes)?;
    std::fs::rename(&tmp, &idx_path)?;
    Ok(idx)
}

pub fn rebuild_plugin_index() -> Result<PluginIndex> {
    rebuild_plugin_index_in(&plugins_dir())
}

/// Resolves an enabled plugin that owns top-level CLI subcommand `cmd`.
pub fn resolve_command_plugin_in(
    plugins_root: &Path,
    cmd: &str,
) -> Option<(String, PluginIndexEntry)> {
    let idx = load_plugin_index_from(plugins_root);
    let name = idx.commands.get(cmd)?;
    let entry = idx.plugins.get(name)?;
    if !entry.enabled {
        return None;
    }
    Some((name.clone(), entry.clone()))
}

pub fn resolve_command_plugin(cmd: &str) -> Option<(String, PluginIndexEntry)> {
    resolve_command_plugin_in(&plugins_dir(), cmd)
}

/// Resolves an enabled plugin that owns a remote RPC method namespace (e.g. `smartlist.`).
pub fn resolve_remote_namespace_plugin_in(
    plugins_root: &Path,
    method: &str,
) -> Option<(String, PluginIndexEntry)> {
    let idx = load_plugin_index_from(plugins_root);
    for (ns, name) in &idx.remote_namespaces {
        if method.starts_with(ns) {
            if let Some(entry) = idx.plugins.get(name) {
                if entry.enabled {
                    return Some((name.clone(), entry.clone()));
                }
            }
        }
    }
    None
}

pub fn resolve_remote_namespace_plugin(method: &str) -> Option<(String, PluginIndexEntry)> {
    resolve_remote_namespace_plugin_in(&plugins_dir(), method)
}

/// Returns all active `session_hide_prefixes` declared by enabled plugins.
pub fn session_hide_prefixes_from(plugins_root: &Path) -> Vec<String> {
    load_plugin_index_from(plugins_root).session_hide_prefixes
}

pub fn session_hide_prefixes() -> Vec<String> {
    session_hide_prefixes_from(&plugins_dir())
}

pub fn is_hidden_session(text: &str, prefixes: &[String]) -> bool {
    let trimmed = text.trim_start();
    prefixes
        .iter()
        .any(|p| !p.is_empty() && trimmed.starts_with(p))
}

/// Enables or disables an installed plugin by updating its `plugin.json` and rebuilding `index.json`.
pub fn set_plugin_enabled_in(
    plugins_root: &Path,
    name: &str,
    enabled: bool,
) -> Result<PluginIndexEntry> {
    let manifest_path = plugins_root.join(name).join("plugin.json");
    if !manifest_path.is_file() {
        bail!("plugin not found: {name}");
    }
    let raw = std::fs::read_to_string(&manifest_path)?;
    let mut val: Value = serde_json::from_str(&raw)?;
    if let Some(obj) = val.as_object_mut() {
        obj.insert("enabled".to_string(), Value::Bool(enabled));
    }
    let tmp = manifest_path.with_extension(format!("json.tmp-{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(&val)?)?;
    std::fs::rename(&tmp, &manifest_path)?;
    let idx = rebuild_plugin_index_in(plugins_root)?;
    idx.plugins
        .get(name)
        .cloned()
        .context("plugin disappeared after index rebuild")
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let fname = entry.file_name();
        if matches!(
            fname.to_str(),
            Some(".venv" | "__pycache__" | ".pytest_cache" | ".DS_Store")
        ) {
            continue;
        }
        let ty = entry.file_type()?;
        let dst_path = dst.join(fname);
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &dst_path)?;
        } else if ty.is_file() {
            std::fs::copy(entry.path(), &dst_path)?;
            #[cfg(unix)]
            if let Ok(meta) = entry.metadata() {
                let _ = std::fs::set_permissions(&dst_path, meta.permissions());
            }
        }
    }
    Ok(())
}

/// Installs a plugin from a local directory containing `plugin.json`.
pub fn install_plugin_from_dir(
    src_dir: &Path,
    plugins_root: &Path,
    name_override: Option<&str>,
) -> Result<(String, PluginIndexEntry)> {
    let manifest_path = src_dir.join("plugin.json");
    if !manifest_path.is_file() {
        bail!("source directory lacks plugin.json: {}", src_dir.display());
    }
    let raw = std::fs::read_to_string(&manifest_path)?;
    let manifest: PluginManifest = serde_json::from_str(&raw)?;
    let name = name_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(manifest.name.trim())
        .to_string();
    if name.is_empty() || name.contains('/') || name.contains("..") {
        bail!("invalid plugin name: {name}");
    }
    let dst_dir = plugins_root.join(&name);
    if dst_dir.exists() {
        std::fs::remove_dir_all(&dst_dir)?;
    }
    copy_dir_recursive(src_dir, &dst_dir)?;
    provision_python_venv_if_needed(&dst_dir, &manifest);
    let idx = rebuild_plugin_index_in(plugins_root)?;
    let entry = idx
        .plugins
        .get(&name)
        .cloned()
        .context("installed plugin missing from rebuilt index")?;
    if entry.enabled {
        if let Some(ref sd) = entry.skills_dir {
            let _ = crate::skill_sync::sync_plugin_skills(&name, Some(Path::new(sd)), false);
        }
    }
    Ok((name, entry))
}

/// Installs a plugin from a local directory and writes/overrides `source` metadata.
fn install_plugin_from_dir_with_source(
    src_dir: &Path,
    plugins_root: &Path,
    name_override: Option<&str>,
    source_meta: Value,
) -> Result<(String, PluginIndexEntry)> {
    let manifest_path = src_dir.join("plugin.json");
    if !manifest_path.is_file() {
        bail!("source directory lacks plugin.json: {}", src_dir.display());
    }
    let raw = std::fs::read_to_string(&manifest_path)?;
    let mut val: Value = serde_json::from_str(&raw)?;
    let manifest: PluginManifest = serde_json::from_value(val.clone())?;
    let name = name_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(manifest.name.trim())
        .to_string();
    if name.is_empty() || name.contains('/') || name.contains("..") {
        bail!("invalid plugin name: {name}");
    }
    let dst_dir = plugins_root.join(&name);
    if dst_dir.exists() {
        std::fs::remove_dir_all(&dst_dir)?;
    }
    copy_dir_recursive(src_dir, &dst_dir)?;
    if let Some(obj) = val.as_object_mut() {
        if !obj.contains_key("source") {
            obj.insert("source".to_string(), source_meta);
            let _ = std::fs::write(
                dst_dir.join("plugin.json"),
                serde_json::to_vec_pretty(&val)?,
            );
        }
    }
    provision_python_venv_if_needed(&dst_dir, &manifest);
    let idx = rebuild_plugin_index_in(plugins_root)?;
    let entry = idx
        .plugins
        .get(&name)
        .cloned()
        .context("installed plugin missing from rebuilt index")?;
    if entry.enabled {
        if let Some(ref sd) = entry.skills_dir {
            let _ = crate::skill_sync::sync_plugin_skills(&name, Some(Path::new(sd)), false);
        }
    }
    Ok((name, entry))
}

/// Enables or disables an installed plugin (updating `plugin.json`, `index.json`, and skill sync).
pub fn toggle_plugin_enabled_in(
    plugins_root: &Path,
    name: &str,
    enabled: bool,
) -> Result<PluginIndexEntry> {
    let entry = set_plugin_enabled_in(plugins_root, name, enabled)?;
    if let Some(ref sd) = entry.skills_dir {
        if enabled {
            let _ = crate::skill_sync::sync_plugin_skills(name, Some(Path::new(sd)), false);
        } else {
            let _ = crate::skill_sync::unsync_plugin_skills(name, Some(Path::new(sd)), false);
        }
    }
    Ok(entry)
}

/// Removes an installed plugin directory and rebuilds `index.json`.
pub fn remove_plugin_in(plugins_root: &Path, name: &str) -> Result<bool> {
    if name.trim().is_empty() || name.contains('/') || name.contains("..") {
        bail!("invalid plugin name: {name}");
    }
    let dst = plugins_root.join(name);
    if !dst.exists() {
        return Ok(false);
    }
    if let Ok(raw) = std::fs::read_to_string(dst.join("plugin.json")) {
        if let Ok(m) = serde_json::from_str::<PluginManifest>(&raw) {
            if let Some(sd) = m.skills_dir.as_deref().filter(|s| !s.trim().is_empty()) {
                let sdir = PathBuf::from(resolve_rel(&dst, sd));
                let _ = crate::skill_sync::unsync_plugin_skills(name, Some(&sdir), false);
            }
        }
    }
    std::fs::remove_dir_all(&dst)?;
    if is_default_enabled_official_plugin(name) {
        mark_default_plugin_bootstrapped_in(plugins_root, name);
    }
    let _ = rebuild_plugin_index_in(plugins_root)?;
    Ok(true)
}

/// Audits all installed plugins (entrypoint, executable bit, describe.json, external deps).
pub fn doctor_plugins_in(plugins_root: &Path) -> Vec<PluginDoctorEntry> {
    let idx = load_plugin_index_from(plugins_root);
    let mut out = Vec::new();
    for (name, entry) in idx.plugins {
        let ep = Path::new(&entry.entrypoint);
        let ep_exists = !entry.entrypoint.is_empty() && ep.is_file();
        let ep_exec = ep_exists && is_executable(ep);
        let desc_exists = entry
            .describe_file
            .as_deref()
            .is_some_and(|p| Path::new(p).is_file());
        let mut missing_deps = Vec::new();
        for dep in &entry.external_dependencies {
            if crate::external_deps::is_supported_dependency(&dep.name) {
                let check = crate::external_deps::check_dependency(
                    &dep.name,
                    dep.minimum_version.as_deref(),
                );
                if !check.ok {
                    missing_deps.push(check.issue.unwrap_or_else(|| dep.name.clone()));
                }
            } else if !find_in_path(&dep.name) {
                missing_deps.push(dep.name.clone());
            } else if let Some(ref min_ver) = dep.minimum_version {
                if let Some(mismatch) = check_dep_minimum_version(&dep.name, min_ver) {
                    missing_deps.push(mismatch);
                }
            }
        }
        let venv_ok = if entry.runtime == "python-venv" {
            let pdir = Path::new(&entry.plugin_dir);
            let py = pdir.join(".venv/bin/python");
            py.is_file() || (!entry.entrypoint.is_empty() && ep_exists && ep_exec)
        } else {
            true
        };
        let ok = ep_exists && ep_exec && venv_ok && missing_deps.is_empty();
        out.push(PluginDoctorEntry {
            name,
            version: entry.version,
            enabled: entry.enabled,
            runtime: entry.runtime,
            entrypoint: entry.entrypoint,
            entrypoint_exists: ep_exists,
            entrypoint_executable: ep_exec,
            describe_exists: desc_exists,
            commands: entry.commands,
            missing_dependencies: missing_deps,
            ok,
        });
    }
    out
}

/// Formats a concise human-readable issue summary for a single unhealthy doctor entry.
pub fn format_doctor_issue(doc: &PluginDoctorEntry) -> Option<String> {
    if doc.ok {
        return None;
    }
    let mut parts = Vec::new();
    if !doc.entrypoint_exists {
        parts.push("entrypoint missing".to_string());
    } else if !doc.entrypoint_executable {
        parts.push("entrypoint not executable".to_string());
    }
    if !doc.missing_dependencies.is_empty() {
        parts.push(format!(
            "missing dependencies: {}",
            doc.missing_dependencies.join(", ")
        ));
    }
    if parts.is_empty() {
        parts.push("runtime environment unhealthy".to_string());
    }
    Some(parts.join("; "))
}

/// Attempts automated plugin repairs (index rebuild, executable bit, reinstalling broken official plugins),
/// then returns `(checks, repaired, remaining_issues)`.
pub fn repair_plugins_in(
    plugins_root: &Path,
) -> (Vec<PluginDoctorEntry>, Vec<String>, Vec<String>) {
    let mut repaired = Vec::new();
    if rebuild_plugin_index_in(plugins_root).is_ok() {
        repaired.push("index.json".to_string());
    }
    let idx = load_plugin_index_from(plugins_root);
    let initial = doctor_plugins_in(plugins_root);
    for doc in initial {
        if doc.ok {
            continue;
        }
        #[cfg(unix)]
        if doc.entrypoint_exists && !doc.entrypoint_executable {
            use std::os::unix::fs::PermissionsExt;
            let ep = Path::new(&doc.entrypoint);
            if std::fs::set_permissions(ep, std::fs::Permissions::from_mode(0o755)).is_ok() {
                repaired.push(format!("{}:chmod", doc.name));
                continue;
            }
        }
        if !doc.missing_dependencies.is_empty() {
            if let Some(entry) = idx.plugins.get(&doc.name) {
                for dep in &entry.external_dependencies {
                    if crate::external_deps::is_supported_dependency(&dep.name) {
                        let res = crate::external_deps::ensure_dependency_force(
                            &dep.name,
                            dep.minimum_version.as_deref(),
                        );
                        if res.repaired {
                            repaired.push(format!("{}:dep:{}", doc.name, dep.name));
                        }
                    }
                }
            }
        }
        if (!doc.entrypoint_exists || doc.missing_dependencies.is_empty())
            && upgrade_plugin_in(plugins_root, &doc.name).is_ok()
        {
            repaired.push(format!("{}:reinstalled", doc.name));
        }
    }
    let checks = doctor_plugins_in(plugins_root);
    let issues = checks
        .iter()
        .filter(|c| c.enabled && !c.ok)
        .filter_map(|c| format_doctor_issue(c).map(|msg| format!("{}: {msg}", c.name)))
        .collect();
    (checks, repaired, issues)
}

/// Ensures allowlisted external dependencies for all enabled plugins (respecting backoff).
/// Returns the names of dependencies that were installed or upgraded.
pub fn ensure_enabled_plugin_dependencies_in(plugins_root: &Path) -> Vec<String> {
    let idx = load_plugin_index_from(plugins_root);
    let mut repaired = Vec::new();
    for entry in idx.plugins.values() {
        if !entry.enabled {
            continue;
        }
        for dep in &entry.external_dependencies {
            if crate::external_deps::is_supported_dependency(&dep.name) {
                let res = crate::external_deps::ensure_dependency(
                    &dep.name,
                    dep.minimum_version.as_deref(),
                );
                if res.repaired {
                    repaired.push(dep.name.clone());
                }
            }
        }
    }
    repaired
}

/// Spawns a non-blocking background thread to heal enabled plugins' external dependencies
/// without delaying `corral serve` startup.
pub fn spawn_enabled_plugin_dependency_recovery() {
    let _ = std::thread::Builder::new()
        .name("corral-plugin-deps".to_string())
        .spawn(|| {
            let root = crate::paths::plugins_dir();
            let _ = ensure_enabled_plugin_dependencies_in(&root);
        });
}

/// Dispatches a top-level CLI invocation to a plugin executable.
pub fn dispatch_plugin_cli(entry: &PluginIndexEntry, args: &[String]) -> Result<i32> {
    let ep = Path::new(&entry.entrypoint);
    if !ep.is_file() {
        bail!("plugin entrypoint not found: {}", ep.display());
    }
    let mut cmd = Command::new(ep);
    cmd.args(args);
    crate::shell_env::apply_to_command(&mut cmd);
    for (k, v) in crate::external_deps::dependency_env_vars(&entry.external_dependencies, true) {
        cmd.env(k, v);
    }
    if let Ok(exe) = std::env::current_exe() {
        cmd.env("CORRAL_BIN", exe);
    }
    cmd.env("CORRAL_STATE_DIR", crate::paths::config_state_dir());
    let status = cmd
        .status()
        .with_context(|| format!("failed launching plugin entrypoint {}", ep.display()))?;
    Ok(status.code().unwrap_or(1))
}

/// Calls a plugin's stdio JSON-RPC bridge (`rpc_args`, e.g. `["--rpc-stdio"]`).
/// Reusable by `corral-remote` and CLI tooling.
pub fn call_plugin_rpc(entry: &PluginIndexEntry, method: &str, params: Value) -> Result<Value> {
    let ep = Path::new(&entry.entrypoint);
    if !ep.is_file() {
        bail!("plugin entrypoint not found: {}", ep.display());
    }
    let mut cmd = Command::new(ep);
    cmd.args(&entry.rpc_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::shell_env::apply_to_command(&mut cmd);
    if let Ok(exe) = std::env::current_exe() {
        cmd.env("CORRAL_BIN", exe);
    }
    cmd.env("CORRAL_STATE_DIR", crate::paths::config_state_dir());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed spawning plugin rpc {}", ep.display()))?;
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    if let Some(mut stdin) = child.stdin.take() {
        writeln!(stdin, "{}", serde_json::to_string(&req)?)?;
        stdin.flush()?;
    }
    let stdout = child.stdout.take().context("plugin stdout unavailable")?;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let _ = child.wait();
    if line.trim().is_empty() {
        bail!("empty RPC response from plugin {}", ep.display());
    }
    let resp: Value = serde_json::from_str(line.trim())
        .with_context(|| format!("invalid JSON-RPC response from {}", ep.display()))?;
    if let Some(err) = resp.get("error").filter(|v| !v.is_null()) {
        bail!("plugin RPC error: {err}");
    }
    Ok(resp.get("result").cloned().unwrap_or(resp))
}

/// Sets up `.venv` and executable `bin/<entrypoint>` wrappers for `python-venv` plugins.
/// Plugins that already ship an executable `bin/<entrypoint>` (such as zero-dependency stdlib
/// `smartlist`) skip slow `.venv` / network pip provisioning so fresh installs work offline
/// and start in milliseconds.
fn provision_python_venv_if_needed(dst_dir: &Path, manifest: &PluginManifest) {
    let pyproject = dst_dir.join("pyproject.toml");
    let bin_dir = dst_dir.join("bin");
    if !pyproject.is_file() {
        return;
    }
    let ep_trimmed = manifest.entrypoint.trim();
    let ep_name = if ep_trimmed.is_empty() {
        manifest.name.as_str()
    } else {
        Path::new(ep_trimmed)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(ep_trimmed)
    };
    let target_bin = bin_dir.join(ep_name);
    if target_bin.is_file() && is_executable(&target_bin) {
        return;
    }
    let venv_dir = dst_dir.join(".venv");
    if !venv_dir.is_dir() {
        let uv_bin = crate::shell_env::which("uv");
        let uv_ok = uv_bin.as_ref().is_some_and(|uv| {
            std::process::Command::new(uv)
                .args(["venv", ".venv"])
                .current_dir(dst_dir)
                .env("PATH", crate::shell_env::resolved_path())
                .status()
                .is_ok_and(|st| st.success())
        });
        if uv_ok {
            if let Some(uv) = uv_bin {
                let _ = std::process::Command::new(uv)
                    .args(["pip", "install", "--python", ".venv/bin/python", "-e", "."])
                    .current_dir(dst_dir)
                    .env("PATH", crate::shell_env::resolved_path())
                    .status();
            }
        } else if let Some(py3) = crate::shell_env::which("python3") {
            let py_ok = std::process::Command::new(py3)
                .args(["-m", "venv", ".venv"])
                .current_dir(dst_dir)
                .env("PATH", crate::shell_env::resolved_path())
                .status()
                .is_ok_and(|st| st.success());
            if py_ok {
                let _ = std::process::Command::new(venv_dir.join("bin/pip"))
                    .args(["install", "-e", "."])
                    .current_dir(dst_dir)
                    .env("PATH", crate::shell_env::resolved_path())
                    .status();
            }
        }
    }
    let _ = std::fs::create_dir_all(&bin_dir);
    let venv_script = venv_dir.join("bin").join(ep_name);
    if !target_bin.exists() && venv_script.is_file() {
        let wrapper = format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", venv_script.display());
        if std::fs::write(&target_bin, wrapper).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(&target_bin, std::fs::Permissions::from_mode(0o755));
            }
        }
    }
}

pub const OFFICIAL_CATALOG_NAMES: &[&str] = &["workflow", "smartlist", "subswap", "a2a"];
/// Official plugins automatically provisioned once on fresh setups so brand-new users get
/// them enabled out of the box without overriding later user disable/remove decisions.
pub const DEFAULT_ENABLED_OFFICIAL_PLUGINS: &[&str] = &["smartlist"];

pub fn is_default_enabled_official_plugin(name: &str) -> bool {
    DEFAULT_ENABLED_OFFICIAL_PLUGINS.contains(&name)
}

const BOOTSTRAP_STATE_FILE: &str = ".bootstrap-state.json";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PluginBootstrapState {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
    #[serde(default)]
    bootstrapped: BTreeSet<String>,
}

fn load_bootstrap_state_from(plugins_root: &Path) -> PluginBootstrapState {
    let path = plugins_root.join(BOOTSTRAP_STATE_FILE);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<PluginBootstrapState>(&raw).ok())
        .unwrap_or_else(|| PluginBootstrapState {
            schema_version: PLUGIN_INDEX_SCHEMA_VERSION,
            bootstrapped: BTreeSet::new(),
        })
}

fn save_bootstrap_state_in(plugins_root: &Path, state: &PluginBootstrapState) {
    if std::fs::create_dir_all(plugins_root).is_err() {
        return;
    }
    let path = plugins_root.join(BOOTSTRAP_STATE_FILE);
    let tmp = plugins_root.join(format!("{BOOTSTRAP_STATE_FILE}.tmp-{}", std::process::id()));
    if let Ok(bytes) = serde_json::to_vec_pretty(state) {
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

fn mark_default_plugin_bootstrapped_in(plugins_root: &Path, name: &str) {
    let mut state = load_bootstrap_state_from(plugins_root);
    if state.bootstrapped.insert(name.to_string()) {
        state.schema_version = PLUGIN_INDEX_SCHEMA_VERSION;
        save_bootstrap_state_in(plugins_root, &state);
    }
}

/// Ensures default-enabled official plugins (currently `smartlist`) are installed once on fresh
/// setups while preserving any later explicit user `disable` or `remove`.
pub fn ensure_default_plugins_installed_in(plugins_root: &Path) -> Vec<String> {
    if crate::paths::corral_env("DISABLE_DEFAULT_PLUGIN_BOOTSTRAP").as_deref() == Some("1") {
        return Vec::new();
    }
    let mut state = load_bootstrap_state_from(plugins_root);
    let idx = load_plugin_index_from(plugins_root);
    let mut installed = Vec::new();
    let mut state_dirty = false;

    for &name in DEFAULT_ENABLED_OFFICIAL_PLUGINS {
        if state.bootstrapped.contains(name) {
            continue;
        }
        if idx.plugins.contains_key(name) {
            state.bootstrapped.insert(name.to_string());
            state_dirty = true;
            continue;
        }
        if let Some(src) = find_official_plugin_source(name) {
            if install_plugin_from_dir_with_source(
                &src,
                plugins_root,
                Some(name),
                json!({"type": "official", "official_name": name, "path": src}),
            )
            .is_ok()
            {
                state.bootstrapped.insert(name.to_string());
                state_dirty = true;
                installed.push(name.to_string());
            }
        }
    }

    if state_dirty {
        state.schema_version = PLUGIN_INDEX_SCHEMA_VERSION;
        save_bootstrap_state_in(plugins_root, &state);
    }
    installed
}

pub fn ensure_default_plugins_installed() -> Vec<String> {
    ensure_default_plugins_installed_in(&plugins_dir())
}

fn find_official_plugin_source(name: &str) -> Option<PathBuf> {
    if !OFFICIAL_CATALOG_NAMES.contains(&name) {
        return None;
    }
    let mut candidates = Vec::new();
    if let Some(env_root) = crate::paths::corral_env("PLUGINS_SOURCE_DIR")
        .or_else(|| crate::paths::corral_env("PLUGIN_SOURCE_DIR"))
    {
        candidates.push(PathBuf::from(env_root).join(name));
    }
    if let Ok(exe) = std::env::current_exe() {
        let resolved = std::fs::canonicalize(&exe).unwrap_or(exe);
        for anc in resolved.ancestors().take(6) {
            candidates.push(anc.join("share/corral/plugins").join(name));
            candidates.push(anc.join("plugins").join(name));
        }
    }
    #[cfg(test)]
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../../plugins")
            .join(name),
    );
    if let Ok(cwd) = std::env::current_dir() {
        for anc in cwd.ancestors().take(4) {
            candidates.push(anc.join("plugins").join(name));
        }
    }
    if let Some(xdg_data) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(xdg_data).join("corral/plugins").join(name));
    }
    candidates.push(
        crate::paths::home_dir()
            .join(".local/share/corral/plugins")
            .join(name),
    );
    candidates.push(
        crate::paths::home_dir()
            .join("Codes/Corral/cli/plugins")
            .join(name),
    );
    candidates
        .into_iter()
        .find(|cand| cand.join("plugin.json").is_file())
}

/// Resolves a plugin spec (local directory OR official catalog name) and installs it.
pub fn install_plugin_spec(
    spec: &str,
    plugins_root: &Path,
    name_override: Option<&str>,
) -> Result<(String, PluginIndexEntry)> {
    let trimmed = spec.trim();
    let direct = Path::new(trimmed);
    if direct.is_dir() {
        let abs = std::fs::canonicalize(direct).unwrap_or_else(|_| direct.to_path_buf());
        return install_plugin_from_dir_with_source(
            &abs,
            plugins_root,
            name_override,
            json!({"type": "local", "path": abs}),
        );
    }
    if let Some(cand) = find_official_plugin_source(trimmed) {
        return install_plugin_from_dir_with_source(
            &cand,
            plugins_root,
            name_override.or(Some(trimmed)),
            json!({"type": "official", "official_name": trimmed, "path": cand}),
        );
    }
    bail!("plugin source directory not found for spec: {trimmed}")
}

/// Upgrades a single installed plugin from its recorded `source` (or official catalog).
/// Preserves the plugin's `enabled` state and re-runs skill synchronization.
pub fn upgrade_plugin_in(plugins_root: &Path, name: &str) -> Result<(String, PluginIndexEntry)> {
    let idx = load_plugin_index_from(plugins_root);
    let Some(entry) = idx.plugins.get(name) else {
        bail!("plugin not installed: {name}");
    };
    let was_enabled = entry.enabled;
    let source_spec = entry
        .source
        .as_ref()
        .and_then(|s| {
            s.get("official_name")
                .or_else(|| s.get("path"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| {
            OFFICIAL_CATALOG_NAMES
                .contains(&name)
                .then(|| name.to_string())
        })
        .with_context(|| format!("plugin '{name}' has no recorded source path"))?;

    let (installed_name, installed_entry) =
        install_plugin_spec(&source_spec, plugins_root, Some(name))?;
    if !was_enabled {
        let final_entry = set_plugin_enabled_in(plugins_root, &installed_name, false)?;
        if let Some(ref sd) = final_entry.skills_dir {
            let _ = crate::skill_sync::unsync_plugin_skills(
                &installed_name,
                Some(Path::new(sd)),
                false,
            );
        }
        return Ok((installed_name, final_entry));
    }
    Ok((installed_name, installed_entry))
}

/// Upgrades all installed plugins that have a resolvable source.
pub fn upgrade_plugin(
    plugins_root: &Path,
    name: Option<&str>,
) -> Result<Vec<(String, PluginIndexEntry)>> {
    if let Some(target) = name.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(vec![upgrade_plugin_in(plugins_root, target)?]);
    }
    let idx = load_plugin_index_from(plugins_root);
    let mut upgraded = Vec::new();
    for pname in idx.plugins.keys() {
        upgraded.push(upgrade_plugin_in(plugins_root, pname)?);
    }
    Ok(upgraded)
}

/// Bootstraps any available official catalog plugins that are not yet installed.
pub fn bootstrap_plugins_in(plugins_root: &Path) -> Result<Vec<(String, PluginIndexEntry)>> {
    let idx = load_plugin_index_from(plugins_root);
    let mut installed = Vec::new();
    for &name in OFFICIAL_CATALOG_NAMES {
        if idx.plugins.contains_key(name) {
            continue;
        }
        if let Some(src) = find_official_plugin_source(name) {
            installed.push(install_plugin_from_dir_with_source(
                &src,
                plugins_root,
                Some(name),
                json!({"type": "official", "official_name": name, "path": src}),
            )?);
        }
    }
    Ok(installed)
}

/// Scaffolds a new plugin directory with `plugin.json`, `describe.json`, entrypoint, and optional skill/RPC stubs.
pub fn init_plugin_in(
    target_dir: &Path,
    name: &str,
    runtime: &str,
    with_skill: bool,
    with_rpc: bool,
) -> Result<PathBuf> {
    let clean = name.trim();
    if clean.is_empty() || clean.contains('/') || clean.contains("..") {
        bail!("invalid plugin name: {clean}");
    }
    if target_dir.exists() && std::fs::read_dir(target_dir).is_ok_and(|mut d| d.next().is_some()) {
        bail!(
            "target directory already exists and is not empty: {}",
            target_dir.display()
        );
    }
    std::fs::create_dir_all(target_dir)?;

    let pkg_name = format!("corral_{}", clean.replace('-', "_"));
    let mut manifest = json!({
        "schema_version": PLUGIN_INDEX_SCHEMA_VERSION,
        "name": clean,
        "version": "0.1.0",
        "description": format!("Custom Corral plugin for {clean}."),
        "core_api": ">=1.0,<2.0",
        "runtime": runtime,
        "commands": [clean],
        "entrypoint": format!("bin/corral-{clean}"),
        "describe_file": "describe.json",
    });
    if with_skill {
        manifest["skills_dir"] = json!("skills");
    }
    if with_rpc {
        manifest["rpc_args"] = json!(["--rpc-stdio"]);
        manifest["remote_namespaces"] = json!([format!("{clean}.")]);
    }
    std::fs::write(
        target_dir.join("plugin.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    std::fs::write(
        target_dir.join("describe.json"),
        serde_json::to_vec_pretty(&json!({
            "schema_version": 1,
            "commands": [{
                "name": clean,
                "summary": format!("Run the {clean} plugin"),
            }]
        }))?,
    )?;

    if runtime == "executable" {
        let ep = target_dir.join("bin").join(format!("corral-{clean}"));
        std::fs::create_dir_all(ep.parent().unwrap())?;
        let script = format!(
            "#!/usr/bin/env python3\nimport json, sys\nprint(json.dumps({{\"ok\": True, \"plugin\": \"{clean}\", \"argv\": sys.argv[1:]}}))\n"
        );
        std::fs::write(&ep, script)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&ep, std::fs::Permissions::from_mode(0o755))?;
        }
    } else {
        let pkg_dir = target_dir.join("src").join(&pkg_name);
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("__init__.py"), "")?;
        std::fs::write(
            pkg_dir.join("cli.py"),
            format!(
                "import json, sys\ndef main(argv=None):\n    print(json.dumps({{\"ok\": True, \"plugin\": \"{clean}\"}}))\n    return 0\n"
            ),
        )?;
        std::fs::write(
            target_dir.join("pyproject.toml"),
            format!(
                "[build-system]\nrequires = [\"setuptools>=68\"]\nbuild-backend = \"setuptools.build_meta\"\n\n[project]\nname = \"corral-plugin-{clean}\"\nversion = \"0.1.0\"\nrequires-python = \">=3.11\"\n\n[project.scripts]\n\"corral-{clean}\" = \"{pkg_name}.cli:main\"\n\n[tool.setuptools.packages.find]\nwhere = [\"src\"]\n"
            ),
        )?;
    }

    if with_skill {
        let skill_dir = target_dir.join("skills").join(format!("corral-{clean}"));
        std::fs::create_dir_all(&skill_dir)?;
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: corral-{clean}\ndescription: Use the {clean} plugin.\n---\n\n# {clean}\n"),
        )?;
    }

    Ok(target_dir.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("corral-core-plugins-{tag}-{nanos}"))
    }

    #[test]
    fn rebuilds_index_routes_commands_and_hides_prefixes() {
        let root = temp_dir("index");
        let wf_dir = root.join("workflow");
        std::fs::create_dir_all(wf_dir.join("bin")).unwrap();
        std::fs::write(wf_dir.join("bin/corral-wf"), "#!/bin/sh\necho ok\n").unwrap();
        std::fs::write(
            wf_dir.join("plugin.json"),
            serde_json::to_string_pretty(&json!({
                "schema_version": 1,
                "name": "workflow",
                "version": "0.1.0",
                "description": "Workflow test",
                "runtime": "executable",
                "commands": ["workflow", "wf"],
                "entrypoint": "bin/corral-wf",
                "session_hide_prefixes": ["[corral-wf:"],
                "remote_namespaces": ["workflow."],
                "enabled": true
            }))
            .unwrap(),
        )
        .unwrap();

        let idx = rebuild_plugin_index_in(&root).unwrap();
        assert_eq!(idx.commands.get("wf").map(String::as_str), Some("workflow"));
        assert_eq!(idx.session_hide_prefixes, vec!["[corral-wf:"]);
        assert!(resolve_command_plugin_in(&root, "wf").is_some());
        assert!(resolve_remote_namespace_plugin_in(&root, "workflow.list").is_some());
        assert!(is_hidden_session(
            "[corral-wf:run1] step",
            &idx.session_hide_prefixes
        ));
        assert!(!is_hidden_session(
            "Normal title",
            &idx.session_hide_prefixes
        ));

        // Disable plugin -> command and hide prefix disappear
        set_plugin_enabled_in(&root, "workflow", false).unwrap();
        assert!(resolve_command_plugin_in(&root, "wf").is_none());
        assert!(session_hide_prefixes_from(&root).is_empty());

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn init_install_upgrade_and_minimum_version_doctor_work() {
        let root = temp_dir("lifecycle");
        let src_dir = root.join("src-sample");
        let plugins_root = root.join("plugins");

        init_plugin_in(&src_dir, "sample", "executable", true, true).unwrap();
        let (name, entry) =
            install_plugin_spec(&src_dir.display().to_string(), &plugins_root, None).unwrap();
        assert_eq!(name, "sample");
        assert!(entry.enabled);
        assert!(entry.source.is_some());

        // Bump version in source and upgrade while disabled -> disabled state stays preserved
        let mut manifest_val: Value =
            serde_json::from_str(&std::fs::read_to_string(src_dir.join("plugin.json")).unwrap())
                .unwrap();
        manifest_val["version"] = json!("0.2.0");
        std::fs::write(
            src_dir.join("plugin.json"),
            serde_json::to_vec_pretty(&manifest_val).unwrap(),
        )
        .unwrap();
        set_plugin_enabled_in(&plugins_root, "sample", false).unwrap();

        let upgraded = upgrade_plugin(&plugins_root, Some("sample")).unwrap();
        assert_eq!(upgraded[0].1.version, "0.2.0");
        assert!(!upgraded[0].1.enabled);

        assert!(meets_minimum_version(&[1, 10, 0], &[1, 2, 0]));
        assert!(!meets_minimum_version(&[1, 1, 9], &[1, 2, 0]));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ensure_default_plugins_installs_once_and_respects_disable_and_remove() {
        let root = temp_dir("default-bootstrap");
        let plugins_root = root.join("plugins");

        let first = ensure_default_plugins_installed_in(&plugins_root);
        assert_eq!(first, vec!["smartlist".to_string()]);
        let idx = load_plugin_index_from(&plugins_root);
        let entry = idx.plugins.get("smartlist").expect("smartlist installed");
        assert!(entry.enabled);
        assert!(Path::new(&entry.entrypoint).is_file());
        assert!(is_executable(Path::new(&entry.entrypoint)));
        // Zero-dependency shipped wrapper skips creating .venv
        assert!(!plugins_root.join("smartlist/.venv").exists());

        // Second run is a no-op
        assert!(ensure_default_plugins_installed_in(&plugins_root).is_empty());

        // Disabling stays disabled across subsequent calls
        set_plugin_enabled_in(&plugins_root, "smartlist", false).unwrap();
        assert!(ensure_default_plugins_installed_in(&plugins_root).is_empty());
        assert!(!load_plugin_index_from(&plugins_root).plugins["smartlist"].enabled);

        // Removing stays removed across subsequent calls
        assert!(remove_plugin_in(&plugins_root, "smartlist").unwrap());
        assert!(ensure_default_plugins_installed_in(&plugins_root).is_empty());
        assert!(!load_plugin_index_from(&plugins_root)
            .plugins
            .contains_key("smartlist"));

        let _ = std::fs::remove_dir_all(root);
    }
}
