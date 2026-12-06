//! Pure-Rust background scan & attention daemon for Corral.
//!
//! Replaces Python `scan_worker.py` + `attention.py` refresh loops with a
//! low-RSS, zero-Python daemon backed directly by `corral-core` + `seshkit-core` + `seshctl-core`.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use corral_core::attention::{migrate_session, now_unix_f64, sync_from_snapshot};
use corral_core::control::load_active_runs_from;
use corral_core::paths::{attention_db_path, cache_dir, control_root, sidebar_snapshot_path};
use corral_core::scanner::{
    resolve_hosted_aliases_with, scan_sidebar_snapshot_with_hosted, ScanConfig,
};
use serde::{Deserialize, Serialize};

pub mod push;
pub mod reclaim;
pub mod titlegen;

#[derive(Clone, Debug)]
pub struct DaemonConfig {
    pub snapshot_path: PathBuf,
    pub attention_db_path: PathBuf,
    pub control_root: PathBuf,
    pub lock_path: PathBuf,
    pub reclaim_pass_path: PathBuf,
    pub interval: Duration,
    pub reclaim_interval: Option<Duration>,
    pub titlegen_interval: Option<Duration>,
    pub limit_per_runtime: usize,
    pub write_attention: bool,
    pub enable_titlegen: bool,
    pub runtimes_filter: Option<Vec<String>>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            snapshot_path: sidebar_snapshot_path(),
            attention_db_path: attention_db_path(),
            control_root: control_root(),
            lock_path: cache_dir().join("corral-daemon-rs.lock"),
            reclaim_pass_path: cache_dir().join("reclaim-pass.json"),
            interval: Duration::from_secs(5),
            reclaim_interval: Some(Duration::from_secs(60)),
            titlegen_interval: Some(Duration::from_secs(30)),
            limit_per_runtime: 200,
            write_attention: true,
            enable_titlegen: true,
            runtimes_filter: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DaemonTickStats {
    pub total_sessions: usize,
    pub active_runs: usize,
    pub attention_updated: usize,
    pub snapshot_written: bool,
    pub elapsed_ms: f64,
}

/// Exclusive single-instance advisory lock for `corral-daemon`.
pub struct DaemonLockGuard {
    _file: File,
}

impl DaemonLockGuard {
    pub fn try_acquire(path: &Path) -> Result<Option<Self>> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed creating lock dir {}", parent.display()))?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("failed opening daemon lock {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {
                let _ = file.set_len(0);
                let _ = writeln!(file, "{}", std::process::id());
                let _ = file.flush();
                Ok(Some(Self { _file: file }))
            }
            Err(_) => Ok(None),
        }
    }
}

/// Computes a fast structural fingerprint of a `SidebarSnapshot` so repeated ticks
/// skip redundant atomic rewrites (and avoid spurious `kqueue` wakeups) when nothing changed.
fn snapshot_content_hash(snap: &corral_core::snapshot::SidebarSnapshot) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |acc: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *acc ^= u64::from(b);
            *acc = acc.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    mix(&mut h, &snap.version.to_le_bytes());
    for key in &snap.order {
        mix(&mut h, key.as_bytes());
    }
    for (rt, rows) in &snap.sessions {
        mix(&mut h, rt.as_bytes());
        for s in rows {
            mix(&mut h, s.id.as_bytes());
            mix(&mut h, &s.effective_mtime().to_bits().to_le_bytes());
            mix(&mut h, &s.file_mtime.to_bits().to_le_bytes());
            mix(&mut h, &s.size_bytes.to_le_bytes());
            mix(&mut h, &[u8::from(s.live)]);
            mix(&mut h, s.status_tag.as_bytes());
            mix(&mut h, s.completion_id.as_bytes());
            if let Some(ref kind) = s.terminal_error_kind {
                mix(&mut h, kind.as_bytes());
            }
            if let Some(retryable) = s.terminal_error_retryable {
                mix(&mut h, &[u8::from(retryable)]);
            }
            if let Some(ref title) = s.native_title {
                mix(&mut h, title.as_bytes());
            }
            mix(&mut h, s.fallback_title.as_bytes());
            mix(&mut h, s.last_user_msg.as_bytes());
            mix(&mut h, s.last_agent_msg.as_bytes());
            if let Some(ref k) = s.keepalive_name {
                mix(&mut h, k.as_bytes());
            }
            if let Some(lc) = s.loop_count {
                mix(&mut h, &lc.to_le_bytes());
            }
            if let Some(va) = s.viewed_at {
                mix(&mut h, &va.to_bits().to_le_bytes());
            }
            if let Some(ref role) = s.last_msg_role {
                mix(&mut h, role.as_bytes());
            }
            if let Some(pid) = s.pid {
                mix(&mut h, &pid.to_le_bytes());
            }
        }
    }
    h
}

/// Executes a single scan -> attention sync -> atomic snapshot tick and returns both stats and snapshot.
pub fn run_once_with_snapshot(
    cfg: &DaemonConfig,
    last_hash: &mut Option<u64>,
) -> Result<(DaemonTickStats, corral_core::snapshot::SidebarSnapshot)> {
    let t0 = Instant::now();
    let scan_cfg = ScanConfig {
        limit_per_runtime: cfg.limit_per_runtime,
        attention_db: cfg.attention_db_path.clone(),
        runtimes_filter: cfg.runtimes_filter.clone(),
        ..Default::default()
    };
    let (snap, hosted) = scan_sidebar_snapshot_with_hosted(&scan_cfg);
    let active_runs = load_active_runs_from(&cfg.control_root);
    let now = now_unix_f64();

    let attention_updated = if cfg.write_attention {
        // Promote provisional attention/view rows onto canonical session keys when aliases resolve.
        let aliases = resolve_hosted_aliases_with(&snap, &hosted);
        for (old_key, new_key) in &aliases {
            if let (Some((old_rt, old_id)), Some((new_rt, new_id))) =
                (old_key.split_once(':'), new_key.split_once(':'))
            {
                if old_rt == new_rt {
                    let _ = migrate_session(&cfg.attention_db_path, old_rt, old_id, new_id);
                }
            }
        }
        sync_from_snapshot(&cfg.attention_db_path, &snap, &active_runs, now)?
    } else {
        0
    };

    let hash = snapshot_content_hash(&snap);
    let snapshot_written = if *last_hash != Some(hash) || !cfg.snapshot_path.is_file() {
        snap.write_atomic(&cfg.snapshot_path)?;
        *last_hash = Some(hash);
        true
    } else {
        false
    };

    let stats = DaemonTickStats {
        total_sessions: snap.total_sessions(),
        active_runs: active_runs.len(),
        attention_updated,
        snapshot_written,
        elapsed_ms: (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
    };
    Ok((stats, snap))
}

/// Executes a single scan -> attention sync -> atomic snapshot tick.
pub fn run_once(cfg: &DaemonConfig, last_hash: &mut Option<u64>) -> Result<DaemonTickStats> {
    let (stats, _) = run_once_with_snapshot(cfg, last_hash)?;
    Ok(stats)
}

/// Runs the background daemon loop (scan, attention, periodic reclaim, periodic titlegen,
/// and optional snapshot hook for APNs push notifications) until `stop` is set to `true`.
pub fn run_loop_with_hook<F>(
    cfg: &DaemonConfig,
    stop: Arc<AtomicBool>,
    mut on_snapshot: F,
) -> Result<()>
where
    F: FnMut(&corral_core::snapshot::SidebarSnapshot),
{
    let Some(_guard) = DaemonLockGuard::try_acquire(&cfg.lock_path)? else {
        anyhow::bail!(
            "another corral-daemon instance already holds {}",
            cfg.lock_path.display()
        );
    };
    corral_core::schedprio::demote_background();
    let mut last_hash = None;
    let mut last_reclaim: Option<Instant> = None;
    let mut last_titlegen: Option<Instant> = None;
    let mut idle_streak: u32 = 0;
    let sleep_step = Duration::from_millis(200);

    while !stop.load(Ordering::SeqCst) {
        let mut had_activity = false;
        match run_once_with_snapshot(cfg, &mut last_hash) {
            Ok((stats, snap)) => {
                had_activity = stats.snapshot_written || stats.attention_updated > 0;
                on_snapshot(&snap);

                // Periodic hosted-session reclaim (strictly protects active viewers & A2A runs)
                if let Some(r_int) = cfg.reclaim_interval {
                    let due = last_reclaim.is_none_or(|t| t.elapsed() >= r_int);
                    if due {
                        let rcfg = reclaim::ReclaimConfig {
                            control_root: cfg.control_root.clone(),
                            ..Default::default()
                        };
                        match reclaim::reclaim_hosted_sessions_with_pressure(
                            &rcfg,
                            Some(&cfg.reclaim_pass_path),
                        ) {
                            Ok(_report) => {}
                            Err(err) => {
                                eprintln!("[corral-daemon] reclaim error: {err:#}");
                            }
                        }
                        last_reclaim = Some(Instant::now());
                    }
                }

                // Periodic throttled background title generation
                if cfg.enable_titlegen {
                    if let Some(t_int) = cfg.titlegen_interval {
                        let due = last_titlegen.is_none_or(|t| t.elapsed() >= t_int);
                        if due {
                            if let Err(err) = titlegen::run_titlegen_pass(&snap, 2) {
                                eprintln!("[corral-daemon] titlegen error: {err:#}");
                            }
                            last_titlegen = Some(Instant::now());
                        }
                    }
                }
            }
            Err(err) => {
                eprintln!("[corral-daemon] tick error: {err:#}");
            }
        }
        if had_activity {
            idle_streak = 0;
        } else {
            idle_streak = idle_streak.saturating_add(1);
        }
        // Gently back off idle full-filesystem scans (5s -> 10s -> 15s cap) when nothing changed
        // across consecutive ticks, snapping back to `cfg.interval` immediately on any activity.
        let sleep_dur = match idle_streak {
            0..=2 => cfg.interval,
            3..=5 => cfg.interval.saturating_mul(2).min(Duration::from_secs(10)),
            _ => cfg.interval.saturating_mul(3).min(Duration::from_secs(15)),
        };
        let deadline = Instant::now() + sleep_dur;
        while !stop.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(sleep_step);
        }
    }
    Ok(())
}

/// Runs the background daemon loop until `stop` is set to `true`.
pub fn run_loop(cfg: &DaemonConfig, stop: Arc<AtomicBool>) -> Result<()> {
    run_loop_with_hook(cfg, stop, |_| {})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn daemon_run_once_writes_snapshot_and_skips_unchanged_rewrite() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-daemon-test-{nanos}"));
        let cfg = DaemonConfig {
            snapshot_path: dir.join("sidebar-snapshot.json"),
            attention_db_path: dir.join("session-attention.sqlite3"),
            control_root: dir.join("control"),
            lock_path: dir.join("daemon.lock"),
            reclaim_pass_path: dir.join("reclaim-pass.json"),
            interval: Duration::from_secs(1),
            reclaim_interval: Some(Duration::from_secs(60)),
            titlegen_interval: None,
            limit_per_runtime: 5,
            write_attention: true,
            enable_titlegen: false,
            runtimes_filter: Some(vec!["kimi".to_string()]),
        };

        let lock1 = DaemonLockGuard::try_acquire(&cfg.lock_path).unwrap();
        assert!(lock1.is_some());
        let lock2 = DaemonLockGuard::try_acquire(&cfg.lock_path).unwrap();
        assert!(lock2.is_none(), "second daemon instance must be rejected");
        drop(lock1);

        let mut last_hash = None;
        let tick1 = run_once(&cfg, &mut last_hash).unwrap();
        assert!(tick1.snapshot_written);
        assert!(cfg.snapshot_path.is_file());
        assert!(cfg.attention_db_path.is_file());
        assert!(
            !cfg.control_root.exists(),
            "control store must stay read-only"
        );

        let tick2 = run_once(&cfg, &mut last_hash).unwrap();
        assert!(
            !tick2.snapshot_written,
            "unchanged snapshot must skip rewrite"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn snapshot_hash_detects_live_viewed_at_and_title_changes() {
        let mut sessions = std::collections::BTreeMap::new();
        let base = corral_core::snapshot::SnapshotSession {
            source: "codex".into(),
            id: "s1".into(),
            short_id: "s1".into(),
            keepalive_name: None,
            path: "/tmp/s1.jsonl".into(),
            cwd: "/tmp".into(),
            cwd_display: "/tmp".into(),
            mtime: 100.0,
            display_time: "now".into(),
            time_source: "event".into(),
            event_time: Some(100.0),
            file_mtime: 100.0,
            size_bytes: 10,
            size_kb: 0.1,
            native_title: Some("Initial".into()),
            fallback_title: "Initial".into(),
            status_tag: String::new(),
            completion_id: String::new(),
            terminal_error_kind: None,
            terminal_error_retryable: None,
            superseded_by: None,
            live: false,
            pid: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            last_msg_role: Some("assistant".into()),
            loop_count: Some(1),
            viewed_at: None,
        };
        sessions.insert("codex".to_string(), vec![base.clone()]);
        let snap0 = corral_core::snapshot::SidebarSnapshot {
            version: 1,
            order: vec!["codex:s1".into()],
            sessions,
        };
        let h0 = snapshot_content_hash(&snap0);

        let mut snap_live = snap0.clone();
        snap_live.sessions.get_mut("codex").unwrap()[0].live = true;
        assert_ne!(h0, snapshot_content_hash(&snap_live));

        let mut snap_viewed = snap0.clone();
        snap_viewed.sessions.get_mut("codex").unwrap()[0].viewed_at = Some(123.0);
        assert_ne!(h0, snapshot_content_hash(&snap_viewed));

        let mut snap_title = snap0.clone();
        snap_title.sessions.get_mut("codex").unwrap()[0].native_title = Some("Updated".into());
        assert_ne!(h0, snapshot_content_hash(&snap_title));

        let mut snap_cid = snap0.clone();
        snap_cid.sessions.get_mut("codex").unwrap()[0].completion_id = "done:abc123".into();
        assert_ne!(h0, snapshot_content_hash(&snap_cid));

        let mut snap_file_mtime = snap0.clone();
        snap_file_mtime.sessions.get_mut("codex").unwrap()[0].file_mtime = 200.0;
        assert_ne!(h0, snapshot_content_hash(&snap_file_mtime));
    }
}
