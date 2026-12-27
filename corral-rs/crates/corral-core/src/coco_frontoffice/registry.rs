use super::*;

pub(super) struct ActiveTurn {
    cancel: Arc<AtomicBool>,
    started_at_ms: i64,
}

/// Tracks in-flight foreground turns and staged multimodal attachments so clients
/// can display `working` status and interrupt a slow LLM response cleanly.
#[derive(Default)]
pub struct CocoTurnRegistry {
    turns: Mutex<HashMap<String, ActiveTurn>>,
    staged_attachments: Mutex<HashMap<String, Vec<StagedCocoAttachment>>>,
}

impl CocoTurnRegistry {
    pub fn global() -> &'static Self {
        static REG: OnceLock<CocoTurnRegistry> = OnceLock::new();
        REG.get_or_init(CocoTurnRegistry::default)
    }

    pub fn begin(&self, thread_id: &str) -> Arc<AtomicBool> {
        let cancel = Arc::new(AtomicBool::new(false));
        if let Ok(mut guard) = self.turns.lock() {
            if let Some(prev) = guard.insert(
                thread_id.to_string(),
                ActiveTurn {
                    cancel: Arc::clone(&cancel),
                    started_at_ms: now_unix_ms(),
                },
            ) {
                prev.cancel.store(true, Ordering::SeqCst);
            }
        }
        cancel
    }

    pub fn finish(&self, thread_id: &str, token: &Arc<AtomicBool>) {
        if let Ok(mut guard) = self.turns.lock() {
            if guard
                .get(thread_id)
                .is_some_and(|cur| Arc::ptr_eq(&cur.cancel, token))
            {
                guard.remove(thread_id);
            }
        }
    }

    pub fn cancel(&self, thread_id: &str) -> bool {
        if let Ok(guard) = self.turns.lock() {
            if let Some(active) = guard.get(thread_id) {
                active.cancel.store(true, Ordering::SeqCst);
                return true;
            }
        }
        false
    }

    pub fn is_working(&self, thread_id: &str) -> bool {
        self.turns
            .lock()
            .ok()
            .is_some_and(|guard| guard.contains_key(thread_id))
    }

    /// Returns true if a turn is active either in this process OR in another live
    /// Corral process (`corral serve` vs `corral-tui`) holding a SQLite turn lease.
    pub fn is_working_in_dir(&self, coco_dir: &Path, thread_id: &str) -> bool {
        if self.is_working(thread_id) {
            return true;
        }
        CocoTimelineStore::open_in_dir(coco_dir)
            .ok()
            .is_some_and(|tl| tl.has_live_turn_lease(thread_id, now_unix_ms()))
    }

    pub fn active_started_at_ms(&self, thread_id: &str) -> Option<i64> {
        self.turns
            .lock()
            .ok()
            .and_then(|g| g.get(thread_id).map(|t| t.started_at_ms))
    }

    pub fn stage_attachment(&self, thread_id: &str, path: String, is_image: bool) {
        let now = now_unix_ms();
        if let Ok(mut guard) = self.staged_attachments.lock() {
            let entry = guard.entry(thread_id.to_string()).or_default();
            entry.retain(|a| now - a.staged_at_ms < STAGED_ATTACHMENT_TTL_MS);
            if entry.len() < 8 {
                entry.push(StagedCocoAttachment {
                    path,
                    is_image,
                    staged_at_ms: now,
                });
            }
        }
    }

    pub fn take_staged_attachments(&self, thread_id: &str) -> Vec<StagedCocoAttachment> {
        let now = now_unix_ms();
        let Ok(mut guard) = self.staged_attachments.lock() else {
            return Vec::new();
        };
        let Some(list) = guard.remove(thread_id) else {
            return Vec::new();
        };
        list.into_iter()
            .filter(|a| now - a.staged_at_ms < STAGED_ATTACHMENT_TTL_MS)
            .collect()
    }
}

/// Terminates a detached Coco worker and its entire process group so nested
/// runtime CLIs (`pi`/`claude`/`codex`/`opencode`) never survive as orphans.
#[cfg(unix)]
pub fn terminate_worker_process_group(pid: i64) {
    if pid > 0 {
        let p = pid as libc::pid_t;
        unsafe {
            // Detached workers are spawned with `process_group(0)` so PGID == PID.
            libc::kill(-p, libc::SIGTERM);
            libc::kill(p, libc::SIGTERM);
        }
    }
}

#[cfg(not(unix))]
pub fn terminate_worker_process_group(_pid: i64) {}

/// Shared cancellation path for all Coco surfaces (front-office tool, CLI, RPC, TUI):
/// sends `SIGTERM` to the worker's process group before marking the job canceled.
pub fn cancel_coco_job(
    coco_dir: &Path,
    job_id: &str,
    reason: &str,
    actor: &str,
) -> Result<Option<CocoJob>> {
    let mut tl = CocoTimelineStore::open_in_dir(coco_dir)?;
    if let Ok(Some(existing)) = tl.get_job(job_id) {
        if existing.is_active() {
            if let Some(pid) = existing.worker_pid {
                terminate_worker_process_group(pid);
            }
        }
    }
    let updated = tl.finish_job(job_id, "canceled", reason, actor)?;
    crate::attention::notify_daemon_wake();
    Ok(updated)
}

/// Spawns a detached `corral coco run-job <job_id>` worker process.
/// Resolves the `corral` CLI binary even when invoked from `corral-tui-rs`.
pub fn spawn_detached_coco_worker(job_id: &str) -> Result<()> {
    let exe = resolve_corral_cli_binary()?;
    let mut cmd = Command::new(exe);
    cmd.args(["coco", "run-job", job_id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let _child = cmd
        .spawn()
        .context("failed to spawn detached coco worker")?;
    Ok(())
}

pub(super) fn resolve_corral_cli_binary() -> Result<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        let name = exe
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if name == "corral"
            || name == "corral-rs"
            || name == "corral.exe"
            || name == "corral-rs.exe"
        {
            return Ok(exe);
        }
        if let Some(parent) = exe.parent() {
            for candidate in ["corral-rs", "corral", "corral-rs.exe", "corral.exe"] {
                let p = parent.join(candidate);
                if p.is_file() {
                    return Ok(p);
                }
            }
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            for candidate in ["corral", "corral-rs", "corral.exe"] {
                let p = dir.join(candidate);
                if p.is_file() {
                    return Ok(p);
                }
            }
        }
    }
    Ok(PathBuf::from("corral"))
}
