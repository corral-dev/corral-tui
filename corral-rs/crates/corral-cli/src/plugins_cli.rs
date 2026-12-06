//! Plugin lifecycle (`corral plugin list|doctor|install|upgrade|bootstrap|init|remove|enable|disable`)
//! and internal state-contract CLI (`corral internal lease|hidden`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Subcommand;
use corral_core::paths::{
    config_state_dir, hidden_sessions_db_path, home_dir, host_leases_db_path, plugins_dir,
};
use corral_core::plugins::{
    bootstrap_plugins_in, doctor_plugins_in, init_plugin_in, install_plugin_spec,
    load_plugin_index_from, rebuild_plugin_index_in, remove_plugin_in, toggle_plugin_enabled_in,
    upgrade_plugin_in, PluginIndexEntry,
};
use corral_core::skill_sync::{sync_plugin_skills, unsync_plugin_skills};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};

use crate::envelope::{
    now_unix, ok_envelope, print_json, resolve_format, truncate_chars, tsv_cell, CliError, OutFmt,
};

const OFFICIAL_PLUGINS: &[(&str, &[&str])] = &[
    ("workflow", &["workflow", "wf"]),
    ("smartlist", &["smartlist", "sl", "quotas"]),
    ("subswap", &["subswap"]),
    ("a2a", &["a2a", "send"]),
];

#[derive(Subcommand)]
pub enum PluginCommands {
    /// List installed plugins, routed commands, and PATH corral-* tools
    List {
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Check health of installed plugins and external dependencies
    Doctor {
        #[arg(long)]
        fix: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Install a plugin from a local directory or official catalog name
    Install {
        source: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        editable: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        python_exe: Option<PathBuf>,
        #[arg(long)]
        no_skill_sync: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Upgrade installed official or source-tracked plugins
    Upgrade {
        name: Option<String>,
        #[arg(long = "all")]
        all_plugins: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        no_skill_sync: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Install missing default official plugins (workflow, smartlist, a2a)
    Bootstrap {
        #[arg(long)]
        no_skill_sync: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Scaffold a new external Corral plugin directory
    Init {
        name: String,
        #[arg(long)]
        dest_dir: Option<PathBuf>,
        #[arg(long, default_value = "executable")]
        runtime: String,
        #[arg(long)]
        command: Option<String>,
        #[arg(long)]
        with_skill: bool,
        #[arg(long)]
        with_rpc: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Remove an installed plugin
    Remove {
        name: String,
        #[arg(long)]
        purge_state: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        no_skill_sync: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Enable an installed plugin
    Enable {
        name: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        no_skill_sync: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Disable an installed plugin
    Disable {
        name: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        no_skill_sync: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Explicitly set a plugin's enabled flag
    #[command(alias = "set_enabled")]
    SetEnabled {
        name: String,
        #[arg(action = clap::ArgAction::Set)]
        enabled: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        no_skill_sync: bool,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
}

pub fn dispatch_plugin(sub: PluginCommands) -> (Result<(), CliError>, bool, bool) {
    match sub {
        PluginCommands::List {
            format,
            json,
            compact,
        } => (cmd_plugin_list(format, json, compact), json, compact),
        PluginCommands::Doctor {
            fix,
            format,
            json,
            compact,
        } => (cmd_plugin_doctor(fix, format, json, compact), json, compact),
        PluginCommands::Install {
            source,
            name,
            editable,
            dry_run,
            python_exe,
            no_skill_sync,
            format,
            json,
            compact,
        } => (
            cmd_plugin_install(
                source,
                name,
                editable,
                dry_run,
                python_exe,
                no_skill_sync,
                format,
                json,
                compact,
            ),
            json,
            compact,
        ),
        PluginCommands::Upgrade {
            name,
            all_plugins,
            dry_run,
            no_skill_sync,
            format,
            json,
            compact,
        } => (
            cmd_plugin_upgrade(
                name,
                all_plugins,
                dry_run,
                no_skill_sync,
                format,
                json,
                compact,
            ),
            json,
            compact,
        ),
        PluginCommands::Bootstrap {
            no_skill_sync,
            format,
            json,
            compact,
        } => (
            cmd_plugin_bootstrap(no_skill_sync, format, json, compact),
            json,
            compact,
        ),
        PluginCommands::Init {
            name,
            dest_dir,
            runtime,
            command,
            with_skill,
            with_rpc,
            format,
            json,
            compact,
        } => (
            cmd_plugin_init(
                name, dest_dir, runtime, command, with_skill, with_rpc, format, json, compact,
            ),
            json,
            compact,
        ),
        PluginCommands::Remove {
            name,
            purge_state,
            dry_run,
            no_skill_sync,
            format,
            json,
            compact,
        } => (
            cmd_plugin_remove(
                name,
                purge_state,
                dry_run,
                no_skill_sync,
                format,
                json,
                compact,
            ),
            json,
            compact,
        ),
        PluginCommands::Enable {
            name,
            dry_run,
            no_skill_sync,
            format,
            json,
            compact,
        } => (
            cmd_plugin_set_enabled(name, true, dry_run, no_skill_sync, format, json, compact),
            json,
            compact,
        ),
        PluginCommands::Disable {
            name,
            dry_run,
            no_skill_sync,
            format,
            json,
            compact,
        } => (
            cmd_plugin_set_enabled(name, false, dry_run, no_skill_sync, format, json, compact),
            json,
            compact,
        ),
        PluginCommands::SetEnabled {
            name,
            enabled,
            dry_run,
            no_skill_sync,
            format,
            json,
            compact,
        } => (
            cmd_plugin_set_enabled(name, enabled, dry_run, no_skill_sync, format, json, compact),
            json,
            compact,
        ),
    }
}

pub fn discover_path_plugins() -> BTreeMap<String, PathBuf> {
    let mut found = BTreeMap::new();
    let Some(path_var) = std::env::var_os("PATH") else {
        return found;
    };
    for dir in std::env::split_paths(&path_var) {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Some(cmd) = name.strip_prefix("corral-") {
                if !cmd.is_empty() && !matches!(cmd, "rs" | "tui-rs" | "a2a" | "wf" | "sl") {
                    found.entry(cmd.to_string()).or_insert(p);
                }
            }
        }
    }
    found
}

pub fn resolve_path_plugin(cmd: &str) -> Option<PathBuf> {
    if cmd.is_empty()
        || !cmd
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return None;
    }
    let bin_name = format!("corral-{cmd}");
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(&bin_name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn resolve_disabled_command(cmd: &str) -> Option<(String, PluginIndexEntry)> {
    let idx = load_plugin_index_from(&plugins_dir());
    for (name, entry) in &idx.plugins {
        if !entry.enabled && entry.commands.iter().any(|c| c == cmd) {
            return Some((name.clone(), entry.clone()));
        }
    }
    None
}

pub fn official_hint_for_command(cmd: &str) -> Option<&'static str> {
    for (name, cmds) in OFFICIAL_PLUGINS {
        if *name == cmd || cmds.contains(&cmd) {
            return Some(name);
        }
    }
    None
}

pub fn cmd_plugin_list(
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["tsv", "text"])?;
    let idx = load_plugin_index_from(&plugins_dir());
    let items: Vec<Value> = idx
        .plugins
        .iter()
        .map(|(name, e)| {
            json!({
                "name": name,
                "version": e.version,
                "enabled": e.enabled,
                "runtime": e.runtime,
                "commands": e.commands,
                "description": e.description,
                "entrypoint": e.entrypoint,
                "session_hide_prefixes": e.session_hide_prefixes,
                "remote_namespaces": e.remote_namespaces,
            })
        })
        .collect();
    let path_plugins = discover_path_plugins();

    match fmt {
        OutFmt::Json => {
            print_json(
                &ok_envelope(
                    json!({
                        "plugins_dir": plugins_dir(),
                        "plugins": items,
                        "path_plugins": path_plugins,
                        "count": items.len(),
                    }),
                    None,
                ),
                compact,
            );
        }
        OutFmt::Tsv => {
            println!("name\tversion\tenabled\truntime\tcommands\tdescription");
            for p in &items {
                let cmds = p["commands"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str())
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .unwrap_or_default();
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    tsv_cell(p["name"].as_str().unwrap_or("")),
                    tsv_cell(p["version"].as_str().unwrap_or("")),
                    p["enabled"].as_bool().unwrap_or(false),
                    tsv_cell(p["runtime"].as_str().unwrap_or("")),
                    tsv_cell(&cmds),
                    truncate_chars(p["description"].as_str().unwrap_or(""), 72),
                );
            }
            println!("# returned={} potentially_limited=false", items.len());
        }
        OutFmt::Text | OutFmt::Jsonl => {
            if items.is_empty() {
                println!("No plugins installed in {}.", plugins_dir().display());
            } else {
                for p in &items {
                    let cmds = p["commands"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .unwrap_or_default();
                    println!(
                        "{:<12} {:<7} {:<8} {:<12} [{}]  {}",
                        p["name"].as_str().unwrap_or(""),
                        p["version"].as_str().unwrap_or(""),
                        if p["enabled"].as_bool().unwrap_or(false) {
                            "enabled"
                        } else {
                            "disabled"
                        },
                        p["runtime"].as_str().unwrap_or(""),
                        cmds,
                        truncate_chars(p["description"].as_str().unwrap_or(""), 60),
                    );
                }
            }
        }
    }
    Ok(())
}

fn parse_ver_tuple(raw: &str) -> Option<Vec<u32>> {
    let mut nums = Vec::new();
    for part in raw.split('.') {
        let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            break;
        }
        nums.push(digits.parse::<u32>().ok()?);
    }
    (!nums.is_empty()).then_some(nums)
}

fn check_dep_minimum_version(name: &str, minimum: &str) -> Option<String> {
    let out = Command::new(name).arg("--version").output().ok()?;
    let text = format!(
        "{} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let found_tok = text
        .split_whitespace()
        .find(|t| t.chars().next().is_some_and(|c| c.is_ascii_digit()))?;
    let found = parse_ver_tuple(found_tok)?;
    let req = parse_ver_tuple(minimum)?;
    if found < req {
        Some(format!("{name}>={minimum} (found {found_tok})"))
    } else {
        None
    }
}

pub fn cmd_plugin_doctor(
    fix: bool,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let pdir = plugins_dir();
    if fix {
        let _ = rebuild_plugin_index_in(&pdir);
        let idx = load_plugin_index_from(&pdir);
        #[cfg(unix)]
        for entry in idx.plugins.values() {
            use std::os::unix::fs::PermissionsExt;
            let ep = Path::new(&entry.entrypoint);
            if ep.is_file() {
                let _ = fs::set_permissions(ep, fs::Permissions::from_mode(0o755));
            }
        }
    }
    let idx = load_plugin_index_from(&pdir);
    let mut entries = doctor_plugins_in(&pdir);
    for doc in &mut entries {
        if let Some(entry) = idx.plugins.get(&doc.name) {
            for dep in &entry.external_dependencies {
                if let Some(min) = dep.minimum_version.as_deref().filter(|s| !s.is_empty()) {
                    if let Some(issue) = check_dep_minimum_version(&dep.name, min) {
                        if !doc.missing_dependencies.contains(&issue) {
                            doc.missing_dependencies.push(issue);
                            doc.ok = false;
                        }
                    }
                }
            }
        }
    }
    let all_ok = entries.iter().all(|e| e.ok);
    if fmt.is_json() {
        print_json(
            &ok_envelope(
                json!({
                    "ok": all_ok,
                    "healthy": all_ok,
                    "fixed": fix,
                    "plugins": entries,
                }),
                None,
            ),
            compact,
        );
    } else {
        for e in &entries {
            println!(
                "{:<12} ok={:<5} enabled={:<5} exec={:<5} missing_deps={:?}",
                e.name, e.ok, e.enabled, e.entrypoint_executable, e.missing_dependencies
            );
        }
    }
    Ok(())
}

fn find_official_plugin_source(name: &str) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(env_root) = std::env::var("CORRAL_PLUGINS_SOURCE_DIR") {
        candidates.push(PathBuf::from(env_root).join(name));
    }
    candidates.push(home_dir().join("Codes/Corral/cli/plugins").join(name));
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("plugins").join(name));
        candidates.push(cwd.join("cli/plugins").join(name));
    }
    candidates
        .into_iter()
        .find(|cand| cand.join("plugin.json").is_file())
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_plugin_install(
    source: String,
    name: Option<String>,
    editable: bool,
    dry_run: bool,
    _python_exe: Option<PathBuf>,
    no_skill_sync: bool,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let pdir = plugins_dir();
    if dry_run {
        let data = json!({
            "dry_run": true,
            "source": source,
            "name": name,
            "editable": editable,
            "plugins_dir": pdir,
        });
        if fmt.is_json() {
            print_json(&ok_envelope(data, None), compact);
        } else {
            println!("[dry-run] would install plugin {source}");
        }
        return Ok(());
    }
    let resolved_spec = if Path::new(&source).is_dir() {
        source.clone()
    } else if let Some(cand) = find_official_plugin_source(source.trim()) {
        cand.to_string_lossy().into_owned()
    } else {
        source.clone()
    };
    let (installed_name, entry) = install_plugin_spec(&resolved_spec, &pdir, name.as_deref())
        .map_err(|e| CliError::usage(e.to_string()))?;

    let mut skill_sync_res = Value::Null;
    if !no_skill_sync {
        if let Some(ref sd) = entry.skills_dir {
            let sync = sync_plugin_skills(&installed_name, Some(Path::new(sd)), false);
            skill_sync_res = serde_json::to_value(sync).unwrap_or(Value::Null);
        }
    }

    let data = json!({
        "name": installed_name,
        "editable": editable,
        "plugin": entry,
        "skill_sync": skill_sync_res,
    });
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!("Installed plugin {installed_name} ({})", entry.version);
    }
    Ok(())
}

pub fn cmd_plugin_upgrade(
    name: Option<String>,
    all_plugins: bool,
    dry_run: bool,
    no_skill_sync: bool,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let pdir = plugins_dir();
    let idx = load_plugin_index_from(&pdir);
    let targets: Vec<String> = if all_plugins || name.is_none() {
        idx.plugins.keys().cloned().collect()
    } else if let Some(n) = name {
        if !idx.plugins.contains_key(&n) {
            return Err(CliError::not_found(format!("plugin not installed: {n}")));
        }
        vec![n]
    } else {
        Vec::new()
    };

    let mut upgraded = Vec::new();
    let mut skipped = Vec::new();
    for pname in targets {
        if dry_run {
            upgraded.push(json!({ "name": pname, "dry_run": true }));
            continue;
        }
        match upgrade_plugin_in(&pdir, &pname) {
            Ok((nm, entry)) => {
                if no_skill_sync {
                    if let Some(ref sd) = entry.skills_dir {
                        let _ = unsync_plugin_skills(&nm, Some(Path::new(sd)), false);
                    }
                }
                upgraded.push(json!({ "name": nm, "version": entry.version }));
            }
            Err(e) => {
                skipped.push(json!({ "name": pname, "reason": e.to_string() }));
            }
        }
    }
    let data = json!({
        "dry_run": dry_run,
        "upgraded": upgraded,
        "skipped": skipped,
    });
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!(
            "Upgraded {} plugin(s), skipped {}",
            data["upgraded"].as_array().map_or(0, Vec::len),
            data["skipped"].as_array().map_or(0, Vec::len)
        );
    }
    Ok(())
}

pub fn cmd_plugin_bootstrap(
    no_skill_sync: bool,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let pdir = plugins_dir();
    let idx = load_plugin_index_from(&pdir);
    let already: Vec<String> = ["workflow", "smartlist", "subswap", "a2a"]
        .into_iter()
        .filter(|n| idx.plugins.contains_key(*n))
        .map(str::to_string)
        .collect();
    let installed_list = bootstrap_plugins_in(&pdir).map_err(|e| CliError::usage(e.to_string()))?;
    let mut installed = Vec::new();
    for (nm, entry) in installed_list {
        if !no_skill_sync {
            if let Some(ref sd) = entry.skills_dir {
                let _ = sync_plugin_skills(&nm, Some(Path::new(sd)), false);
            }
        }
        installed.push(json!({ "name": nm, "version": entry.version }));
    }

    let data = json!({
        "installed": installed,
        "already_installed": already,
        "errors": [],
    });
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!(
            "Bootstrapped {} plugin(s) ({} already present)",
            data["installed"].as_array().map_or(0, Vec::len),
            already.len()
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_plugin_init(
    name: String,
    dest_dir: Option<PathBuf>,
    runtime: String,
    _command: Option<String>,
    with_skill: bool,
    with_rpc: bool,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let root = dest_dir.unwrap_or_else(|| PathBuf::from(&name));
    let created_dir = init_plugin_in(&root, &name, &runtime, with_skill, with_rpc)
        .map_err(|e| CliError::usage(e.to_string()))?;
    let manifest_raw = fs::read_to_string(created_dir.join("plugin.json")).unwrap_or_default();
    let manifest: Value = serde_json::from_str(&manifest_raw).unwrap_or(Value::Null);

    let data = json!({
        "name": name,
        "path": created_dir,
        "manifest": manifest,
    });
    if fmt.is_json() {
        print_json(&ok_envelope(data, None), compact);
    } else {
        println!("Initialized plugin scaffold at {}", created_dir.display());
    }
    Ok(())
}

pub fn cmd_plugin_remove(
    name: String,
    purge_state: bool,
    dry_run: bool,
    no_skill_sync: bool,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let pdir = plugins_dir();
    if dry_run {
        let exists = pdir.join(&name).exists();
        if !exists {
            return Err(CliError::not_found(format!("plugin not found: {name}")));
        }
        let data = json!({
            "name": name,
            "dry_run": true,
            "would_remove": true,
            "purge_state": purge_state,
        });
        if fmt.is_json() {
            print_json(&ok_envelope(data, None), compact);
        } else {
            println!("[dry-run] would remove plugin {name}");
        }
        return Ok(());
    }
    if !no_skill_sync {
        let idx = load_plugin_index_from(&pdir);
        if let Some(entry) = idx.plugins.get(&name) {
            if let Some(ref sd) = entry.skills_dir {
                let _ = unsync_plugin_skills(&name, Some(Path::new(sd)), false);
            }
        }
    }
    let removed = remove_plugin_in(&pdir, &name).map_err(|e| CliError::usage(e.to_string()))?;
    if !removed {
        return Err(CliError::not_found(format!("plugin not found: {name}")));
    }
    if purge_state {
        let _ = fs::remove_dir_all(config_state_dir().join(&name));
    }
    if fmt.is_json() {
        print_json(
            &ok_envelope(
                json!({ "name": name, "removed": true, "purge_state": purge_state }),
                None,
            ),
            compact,
        );
    } else {
        println!("Removed plugin {name}");
    }
    Ok(())
}

pub fn cmd_plugin_set_enabled(
    name: String,
    enabled: bool,
    dry_run: bool,
    no_skill_sync: bool,
    format: Option<String>,
    as_json: bool,
    compact: bool,
) -> Result<(), CliError> {
    let fmt = resolve_format(format.as_deref(), as_json, compact, &["text"])?;
    let pdir = plugins_dir();
    if dry_run {
        let data = json!({ "name": name, "enabled": enabled, "dry_run": true });
        if fmt.is_json() {
            print_json(&ok_envelope(data, None), compact);
        } else {
            println!("[dry-run] plugin {name} enabled={enabled}");
        }
        return Ok(());
    }
    let entry = toggle_plugin_enabled_in(&pdir, &name, enabled)
        .map_err(|e| CliError::not_found(e.to_string()))?;
    let _ = no_skill_sync;
    if fmt.is_json() {
        print_json(
            &ok_envelope(
                json!({ "name": name, "enabled": entry.enabled, "plugin": entry }),
                None,
            ),
            compact,
        );
    } else {
        println!(
            "Plugin {name} is now {}",
            if entry.enabled { "enabled" } else { "disabled" }
        );
    }
    Ok(())
}

// ===== Internal Lease & Hidden SQLite Contracts =====

#[derive(Subcommand)]
pub enum InternalLeaseCommands {
    Acquire {
        #[arg(long)]
        owner: String,
        #[arg(long)]
        lease_id: String,
        #[arg(long)]
        keepalive: String,
        #[arg(long, default_value_t = 0)]
        pid: u32,
        #[arg(long, default_value_t = 300.0)]
        ttl: f64,
    },
    Release {
        #[arg(long)]
        owner: String,
        #[arg(long)]
        lease_id: String,
    },
    List,
}

#[derive(Subcommand)]
pub enum InternalHiddenCommands {
    Add {
        #[arg(long)]
        session_key: String,
        #[arg(long)]
        owner: String,
        #[arg(long)]
        keepalive: Option<String>,
        #[arg(long)]
        raw_id: Option<String>,
        #[arg(long)]
        group_id: Option<String>,
    },
    Remove {
        #[arg(long)]
        session_key: Option<String>,
        #[arg(long)]
        owner: Option<String>,
        #[arg(long)]
        group_id: Option<String>,
    },
    List {
        #[arg(long)]
        owner: Option<String>,
    },
}

const LEASES_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS host_leases (
    owner          TEXT NOT NULL,
    lease_id       TEXT NOT NULL,
    keepalive_name TEXT NOT NULL,
    pid            INTEGER NOT NULL,
    acquired_at    REAL NOT NULL,
    expires_at     REAL NOT NULL,
    PRIMARY KEY (owner, lease_id)
);
CREATE INDEX IF NOT EXISTS idx_leases_keepalive ON host_leases(keepalive_name);
"#;

const HIDDEN_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS hidden_sessions (
    session_key    TEXT PRIMARY KEY,
    keepalive_name TEXT,
    raw_id         TEXT,
    owner          TEXT NOT NULL,
    group_id       TEXT,
    created_at     REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_hidden_owner ON hidden_sessions(owner);
CREATE INDEX IF NOT EXISTS idx_hidden_keepalive ON hidden_sessions(keepalive_name);
"#;

fn open_state_db_rw(path: &Path, schema: &str) -> Result<Connection, CliError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| CliError::usage(e.to_string()))?;
    }
    let conn = Connection::open(path).map_err(|e| CliError::usage(e.to_string()))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    let _ = conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;");
    conn.execute_batch(schema)
        .map_err(|e| CliError::usage(e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(conn)
}

pub fn dispatch_internal_lease(sub: InternalLeaseCommands) -> Result<(), CliError> {
    let db = host_leases_db_path();
    match sub {
        InternalLeaseCommands::Acquire {
            owner,
            lease_id,
            keepalive,
            pid,
            ttl,
        } => {
            let conn = open_state_db_rw(&db, LEASES_SCHEMA)?;
            let now = now_unix();
            let eff_pid = if pid == 0 { std::process::id() } else { pid };
            let expires_at = now + ttl.max(1.0);
            conn.execute(
                "INSERT INTO host_leases(owner, lease_id, keepalive_name, pid, acquired_at, expires_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(owner, lease_id) DO UPDATE SET
                   keepalive_name=excluded.keepalive_name,
                   pid=excluded.pid,
                   expires_at=excluded.expires_at",
                params![owner, lease_id, keepalive, eff_pid as i64, now, expires_at],
            )
            .map_err(|e| CliError::usage(e.to_string()))?;
            print_json(
                &ok_envelope(
                    json!({
                        "owner": owner,
                        "lease_id": lease_id,
                        "keepalive_name": keepalive,
                        "pid": eff_pid,
                        "acquired_at": now,
                        "expires_at": expires_at,
                    }),
                    None,
                ),
                false,
            );
        }
        InternalLeaseCommands::Release { owner, lease_id } => {
            if !db.is_file() {
                print_json(&ok_envelope(json!({ "released": false }), None), false);
                return Ok(());
            }
            let conn = open_state_db_rw(&db, LEASES_SCHEMA)?;
            let changed = conn
                .execute(
                    "DELETE FROM host_leases WHERE owner=?1 AND lease_id=?2",
                    params![owner, lease_id],
                )
                .map_err(|e| CliError::usage(e.to_string()))?;
            print_json(
                &ok_envelope(json!({ "released": changed > 0 }), None),
                false,
            );
        }
        InternalLeaseCommands::List => {
            let mut leases = Vec::new();
            if db.is_file() {
                if let Ok(conn) = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)
                {
                    if let Ok(mut stmt) = conn.prepare(
                        "SELECT owner, lease_id, keepalive_name, pid, acquired_at, expires_at FROM host_leases ORDER BY acquired_at DESC",
                    ) {
                        if let Ok(rows) = stmt.query_map([], |r| {
                            Ok(json!({
                                "owner": r.get::<_, String>(0)?,
                                "lease_id": r.get::<_, String>(1)?,
                                "keepalive_name": r.get::<_, String>(2)?,
                                "pid": r.get::<_, i64>(3)?,
                                "acquired_at": r.get::<_, f64>(4)?,
                                "expires_at": r.get::<_, f64>(5)?,
                            }))
                        }) {
                            leases.extend(rows.flatten());
                        }
                    }
                }
            }
            print_json(&ok_envelope(json!({ "leases": leases }), None), false);
        }
    }
    Ok(())
}

pub fn dispatch_internal_hidden(sub: InternalHiddenCommands) -> Result<(), CliError> {
    let db = hidden_sessions_db_path();
    match sub {
        InternalHiddenCommands::Add {
            session_key,
            owner,
            keepalive,
            raw_id,
            group_id,
        } => {
            let conn = open_state_db_rw(&db, HIDDEN_SCHEMA)?;
            let now = now_unix();
            let eff_raw = raw_id.or_else(|| {
                session_key
                    .split_once(':')
                    .map(|(_, id)| id.to_string())
                    .filter(|s| !s.is_empty())
            });
            conn.execute(
                "INSERT INTO hidden_sessions(session_key, keepalive_name, raw_id, owner, group_id, created_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(session_key) DO UPDATE SET
                   keepalive_name=COALESCE(excluded.keepalive_name, hidden_sessions.keepalive_name),
                   raw_id=COALESCE(excluded.raw_id, hidden_sessions.raw_id),
                   owner=excluded.owner,
                   group_id=COALESCE(excluded.group_id, hidden_sessions.group_id)",
                params![session_key, keepalive, eff_raw, owner, group_id, now],
            )
            .map_err(|e| CliError::usage(e.to_string()))?;
            print_json(
                &ok_envelope(json!({ "registered": session_key }), None),
                false,
            );
        }
        InternalHiddenCommands::Remove {
            session_key,
            owner,
            group_id,
        } => {
            if session_key.is_none() && owner.is_none() && group_id.is_none() {
                return Err(CliError::usage(
                    "pass at least one of --session-key, --owner, or --group-id",
                ));
            }
            if !db.is_file() {
                print_json(&ok_envelope(json!({ "removed": 0 }), None), false);
                return Ok(());
            }
            let conn = open_state_db_rw(&db, HIDDEN_SCHEMA)?;
            let mut clauses = Vec::new();
            let mut vals: Vec<String> = Vec::new();
            if let Some(sk) = session_key {
                clauses.push(format!("session_key=?{}", vals.len() + 1));
                vals.push(sk);
            }
            if let Some(ow) = owner {
                clauses.push(format!("owner=?{}", vals.len() + 1));
                vals.push(ow);
            }
            if let Some(gid) = group_id {
                clauses.push(format!("group_id=?{}", vals.len() + 1));
                vals.push(gid);
            }
            let sql = format!(
                "DELETE FROM hidden_sessions WHERE {}",
                clauses.join(" AND ")
            );
            let params_vec: Vec<&dyn rusqlite::ToSql> =
                vals.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
            let removed = conn
                .execute(&sql, params_vec.as_slice())
                .map_err(|e| CliError::usage(e.to_string()))?;
            print_json(&ok_envelope(json!({ "removed": removed }), None), false);
        }
        InternalHiddenCommands::List { owner } => {
            let mut sessions = Vec::new();
            if db.is_file() {
                if let Ok(conn) = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)
                {
                    let sql = if owner.is_some() {
                        "SELECT session_key, keepalive_name, raw_id, owner, group_id, created_at FROM hidden_sessions WHERE owner=?1 ORDER BY created_at DESC"
                    } else {
                        "SELECT session_key, keepalive_name, raw_id, owner, group_id, created_at FROM hidden_sessions ORDER BY created_at DESC"
                    };
                    if let Ok(mut stmt) = conn.prepare(sql) {
                        let map_row = |r: &rusqlite::Row| {
                            Ok(json!({
                                "session_key": r.get::<_, String>(0)?,
                                "keepalive_name": r.get::<_, Option<String>>(1)?,
                                "raw_id": r.get::<_, Option<String>>(2)?,
                                "owner": r.get::<_, String>(3)?,
                                "group_id": r.get::<_, Option<String>>(4)?,
                                "created_at": r.get::<_, f64>(5)?,
                            }))
                        };
                        if let Some(ref ow) = owner {
                            if let Ok(rows) = stmt.query_map(params![ow], map_row) {
                                sessions.extend(rows.flatten());
                            }
                        } else if let Ok(rows) = stmt.query_map([], map_row) {
                            sessions.extend(rows.flatten());
                        }
                    }
                }
            }
            print_json(&ok_envelope(json!({ "sessions": sessions }), None), false);
        }
    }
    Ok(())
}
