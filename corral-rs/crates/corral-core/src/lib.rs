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
pub mod acp_mux;
pub mod attention;
pub mod attention_signals;
pub mod chat_projection;
pub mod coco_frontoffice;
pub mod coco_memory;
pub mod coco_timeline;
#[cfg(unix)]
pub mod codex_proxy;
pub mod llm_gateway;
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
pub mod deep_link;
pub mod delete;
pub mod direct_launch;
pub mod external_deps;
pub mod handoff;
pub mod host_viewers;
pub mod identity;
pub mod layout;
#[cfg(unix)]
pub mod live_stream;
#[cfg(not(unix))]
pub mod live_stream {
    //! Inert live-stream broker fallback for platforms without Unix-domain sockets.

    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::Value;

    pub const FLUSH_INTERVAL: Duration = Duration::from_millis(65);
    pub const COMPLETE_GRACE: Duration = Duration::from_secs(5);
    pub const IDLE_DRAFT_TIMEOUT: Duration = Duration::from_secs(45);
    pub const MAX_DRAFT_BYTES: usize = 256 * 1024;

    pub type EmitCallback = Arc<dyn Fn(&str, Value) + Send + Sync>;
    pub type TurnActivityCallback = Arc<dyn Fn(&str) + Send + Sync>;
    pub type AfterSeqProvider = Arc<dyn Fn(&str) -> u64 + Send + Sync>;
    pub type OpenCodeServiceResolver =
        Arc<dyn Fn() -> Option<(String, Option<String>)> + Send + Sync>;

    pub struct LiveStreamBrokerConfig {
        pub emit_event: EmitCallback,
        pub on_turn_activity: Option<TurnActivityCallback>,
        pub after_seq_provider: Option<AfterSeqProvider>,
        pub opencode_resolver: Option<OpenCodeServiceResolver>,
        pub socket_path: Option<PathBuf>,
        pub enable_socket: bool,
        pub enable_opencode_sse: bool,
        pub flush_interval: Duration,
        pub complete_grace: Duration,
        pub idle_draft: Duration,
        pub max_draft_bytes: usize,
    }

    pub struct LiveStreamBroker;

    impl LiveStreamBroker {
        pub fn new(_cfg: LiveStreamBrokerConfig) -> Arc<Self> {
            Arc::new(Self)
        }

        pub fn socket_path(&self) -> Option<PathBuf> {
            None
        }

        pub fn start(self: &Arc<Self>) {}

        pub fn stop(&self) {}

        pub fn set_watched_opencode(&self, _session_ids: HashSet<String>) {}
    }
}
pub mod media_archive;
pub mod notifications;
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
pub mod custom_runtimes;
pub mod model_profiles;
pub mod model_switch;
