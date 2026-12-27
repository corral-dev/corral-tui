use super::*;

/// Host-authoritative Coco feature toggle and optional model override, persisted at
/// `~/.config/corral/coco.json`. Default is OFF (`enabled: false`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CocoSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

pub fn coco_settings_path() -> PathBuf {
    config_dir().join("coco.json")
}

pub fn load_coco_settings() -> CocoSettings {
    load_coco_settings_from(&coco_settings_path())
}

pub fn load_coco_settings_from(path: &Path) -> CocoSettings {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<CocoSettings>(&raw).ok())
        .unwrap_or_default()
}

pub fn save_coco_settings(settings: &CocoSettings) -> Result<()> {
    save_coco_settings_to(&coco_settings_path(), settings)
}

pub fn save_coco_settings_to(path: &Path, settings: &CocoSettings) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let body = serde_json::to_string_pretty(settings)?;
    fs::write(&tmp, format!("{body}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Returns true when Coco is explicitly enabled via `CORRAL_COCO_ENABLED` or `~/.config/corral/coco.json`.
/// Defaults to `false` (OFF).
pub fn coco_enabled() -> bool {
    if let Some(flag) = corral_env("COCO_ENABLED") {
        let lower = flag.trim().to_ascii_lowercase();
        if matches!(lower.as_str(), "1" | "true" | "on" | "yes") {
            return true;
        }
        if matches!(lower.as_str(), "0" | "false" | "off" | "no") {
            return false;
        }
    }
    load_coco_settings().enabled
}

/// Persists the host-authoritative Coco toggle, records an internal lifecycle event,
/// expires stale overdue matters before waking the daemon on re-enable (`false -> true`),
/// and wakes the daemon.
pub fn set_coco_enabled(enabled: bool) -> Result<CocoSettings> {
    let mut settings = load_coco_settings();
    let changed = settings.enabled != enabled;
    settings.enabled = enabled;
    save_coco_settings(&settings)?;
    if changed {
        if let Ok(mut tl) = CocoTimelineStore::open_default() {
            let now_ms = now_unix_ms();
            if enabled {
                let _ = tl.expire_stale_matters_at(DEFAULT_THREAD_ID, now_ms, "coco-settings");
            }
            let text = if enabled {
                "Coco 开关已重新开启。"
            } else {
                "Coco 开关已关闭（关闭期间暂停主动提醒与后台定时触发）。"
            };
            let _ = tl.append_event_at(
                NewCocoEvent {
                    thread_id: DEFAULT_THREAD_ID,
                    command_id: None,
                    kind: "lifecycle",
                    visibility: "internal",
                    role: "system",
                    text,
                    payload_json: None,
                    source_loop_id: None,
                    source_job_id: None,
                    source_turn_id: None,
                    actor: "coco-settings",
                },
                now_ms,
            );
        }
    }
    crate::attention::notify_daemon_wake();
    Ok(settings)
}

/// Returns true when `key` identifies the canonical virtual Coco session (`coco:main`).
#[inline]
pub fn is_coco_main_key(key: &str) -> bool {
    key.trim().eq_ignore_ascii_case(COCO_MAIN_SESSION_KEY)
}

/// Returns true when Coco's fast front-office LLM loop is available (local Subswap Pi DeepSeek
/// pool or configured LLM gateway).
/// Set `CORRAL_COCO_FRONTOFFICE=0` to force fallback to legacy runtime-hosted loops.
pub fn frontoffice_available() -> bool {
    if let Some(flag) = corral_env("COCO_FRONTOFFICE") {
        let lower = flag.trim().to_ascii_lowercase();
        if matches!(lower.as_str(), "0" | "false" | "off" | "no") {
            return false;
        }
    }
    coco_llm_available()
}

/// Returns true when Coco is BOTH enabled in Settings AND front-office mode is available.
#[inline]
pub fn coco_frontoffice_active() -> bool {
    coco_enabled() && frontoffice_available()
}
