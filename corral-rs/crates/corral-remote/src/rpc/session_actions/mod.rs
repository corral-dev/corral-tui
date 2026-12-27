#![allow(unused_imports)]
//! Session lifecycle mutations (`session.new`, `session.resume`, `session.restart`,
//! `session.copy`, `session.handoff`, `session.stop`, `session.delete`, `session.export`,
//! `session.interrupt`), input delivery (`input.*`), and bounded media reads (`media.*`).

mod pi_uploads;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use serde_json::{json, Value};

use crate::config::{load_state_from, remote_dir};
use crate::media::{handle_media_file, handle_media_image};
use crate::protocol::{err_response, ok_response};
use crate::rpc::session_list::{mark_deleted_tombstones, release_deleted_tombstones};
use crate::rpc::{
    cwd_display_for, find_hosted_pane_for_key, load_cached_or_fresh_snapshot, now_unix_f64,
    resolve_canonical_session_key, runtime_display_name,
};
use crate::rpc_helpers::{
    interrupt_keys_for_runtime, is_active_runtime, load_cached_titles, load_session_rich_messages,
    resolve_session_title, stage_uploaded_file,
};
use crate::terminal::{ensure_manual_window_size, tmux_bin};
use crate::worker::RpcContext;

/// Waits briefly (up to 1s) after hosting a command to catch immediate non-zero
/// startup failures (missing binary, rejected flag, bad config) and surface the
/// exit code + last printed error line.
mod handlers;
mod spawn;
#[cfg(test)]
mod tests;

pub use handlers::{handle_session_action_rpc, handles_session_action_method};
#[allow(unused_imports)]
use spawn::*;
pub(crate) use spawn::{
    assert_cwd_allowed, auto_resume_hosted_session, clone_cursor_session_dir,
    disambiguated_tmux_ident, input_submit_key, is_pane_initial_prompt_busy, is_pane_input_busy,
    mark_pane_initial_prompt_busy, per_key_resume_lock, spawn_hosted_tmux_fast,
    spawn_session_with_options, spawn_tmux_for_empty_acp_handover,
};
