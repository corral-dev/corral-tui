//! Pure-Rust core domain library for Corral.
//!
//! Decoupled from any UI framework or Python runtime:
//! - `paths`: XDG cache/config/control roots and Python-byte-identical pane lock paths.
//! - `control`: Read-only `seshctl_core::store::RunStore` observation, `ServerBinding`
//!   pane input locking, and runtime launch/resume planning.
//! - `snapshot`: Schema-compatible `sidebar-snapshot.json` model and atomic I/O.
//! - `scanner`: In-process multi-runtime session scanner powered by `seshkit-core`
//!   and live `tmux` keepalive session matching.

pub mod a2a;
pub mod attention;
pub mod attention_signals;
pub mod chat_projection;
pub mod coco_memory;
pub mod coco_timeline;
#[cfg(unix)]
pub mod codex_proxy;
#[cfg(not(unix))]
pub mod codex_proxy {
    use anyhow::{bail, Result};
    use std::path::Path;
    pub fn wrap_codex_proxy_argv(_corral_bin: &Path, argv: &[String]) -> Vec<String> {
        argv.to_vec()
    }
    pub fn run_codex_proxy(_args: &[String]) -> Result<i32> {
        bail!("codex_proxy is not supported on Windows")
    }
}
pub mod control;
pub mod corral_id;
pub mod delete;
pub mod direct_launch;
pub mod external_deps;
pub mod handoff;
pub mod host_viewers;
pub mod identity;
pub mod layout;
pub mod paths;
pub mod plugins;
pub mod prompts;
pub mod questions;
#[cfg(feature = "recall")]
pub mod recall;
pub mod scanner;
pub mod schedprio;
pub mod search;
pub mod search_index;
pub mod shell_env;
pub mod skill_bundle;
pub mod skill_sync;
pub mod smartlist;
pub mod snapshot;

pub mod composer_completions;
pub mod model_switch;
