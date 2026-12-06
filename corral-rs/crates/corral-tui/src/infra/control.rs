//! Thin adapter delegating Corral's read-only delegated-run observation to `corral-core`.
//!
//! When built without `embedded-seshctl`, degrades cleanly to empty state with zero warnings.

use std::collections::HashMap;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;

#[cfg(feature = "embedded-seshctl")]
pub use corral_core::control::DelegatedRunInfo;

#[cfg(not(feature = "embedded-seshctl"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelegatedRunInfo {
    pub run_id: String,
    pub session_ref: String,
    pub execution: String,
    pub delivery: String,
    pub has_questions: bool,
    pub actor: String,
    pub supervisor_alive: bool,
}

#[cfg(not(feature = "embedded-seshctl"))]
impl DelegatedRunInfo {
    pub fn is_actively_executing(&self) -> bool {
        self.supervisor_alive && self.execution != "queued"
    }

    pub fn badge_label(&self) -> &'static str {
        if self.has_questions || self.execution == "waiting_input" {
            "A2A waiting"
        } else if self.execution == "queued" {
            "A2A queued"
        } else {
            "A2A running"
        }
    }
}

pub fn control_root() -> PathBuf {
    #[cfg(feature = "embedded-seshctl")]
    {
        corral_core::paths::control_root()
    }
    #[cfg(not(feature = "embedded-seshctl"))]
    {
        if let Ok(dir) = std::env::var("CORRAL_CONTROL_ROOT") {
            if !dir.trim().is_empty() {
                return PathBuf::from(dir);
            }
        }
        let cfg = std::env::var("XDG_CONFIG_HOME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
                format!("{home}/.config")
            });
        PathBuf::from(cfg).join("corral").join("control")
    }
}

pub fn runs_db_fingerprint() -> u64 {
    #[cfg(feature = "embedded-seshctl")]
    {
        corral_core::control::runs_db_fingerprint()
    }
    #[cfg(not(feature = "embedded-seshctl"))]
    {
        0
    }
}

pub fn load_active_runs() -> HashMap<String, DelegatedRunInfo> {
    #[cfg(feature = "embedded-seshctl")]
    {
        corral_core::control::load_active_runs()
    }
    #[cfg(not(feature = "embedded-seshctl"))]
    {
        HashMap::new()
    }
}

#[cfg(all(test, feature = "embedded-seshctl"))]
pub fn load_active_runs_from(root: &Path) -> HashMap<String, DelegatedRunInfo> {
    corral_core::control::load_active_runs_from(root)
}

#[cfg(all(test, not(feature = "embedded-seshctl")))]
#[allow(dead_code)]
pub fn load_active_runs_from(_root: &Path) -> HashMap<String, DelegatedRunInfo> {
    HashMap::new()
}

#[cfg(all(test, feature = "embedded-seshctl"))]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn missing_store_returns_empty_without_creating_files() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("corral-tui-rs-ctrl-missing-{nanos}"));
        let runs = load_active_runs_from(&root);
        assert!(runs.is_empty());
        assert!(!root.exists());
    }
}
