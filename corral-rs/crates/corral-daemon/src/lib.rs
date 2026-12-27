//! Pure-Rust background scan & attention daemon for Corral.
//!
//! Replaces Python `scan_worker.py` + `attention.py` refresh loops with a
//! low-RSS, zero-Python daemon backed directly by `corral-core` + `seshkit-core` + `seshctl-core`.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use corral_core::attention::{
    load_attention_map, migrate_session, now_unix_f64, sync_from_snapshot, AttentionRow,
};
use corral_core::control::{load_active_runs_from, DelegatedRunInfo};
use corral_core::layout::LayoutStore;
use corral_core::paths::{
    attention_db_path, cache_dir, control_root, home_dir, sidebar_snapshot_path,
};
use corral_core::scanner::{
    resolve_hosted_aliases_with, scan_sidebar_snapshot_with_hosted, ScanConfig,
};
use serde::{Deserialize, Serialize};

pub mod coco_proactive_tick;
pub mod coco_sleep_consolidation;
pub mod media_archiver;
pub mod push;
pub mod recall_indexer;
pub mod reclaim;
pub mod titlegen;
pub mod watcher;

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
    pub recall_index_interval: Option<Duration>,
    pub media_archive_interval: Option<Duration>,
    pub limit_per_runtime: usize,
    pub write_attention: bool,
    pub enable_titlegen: bool,
    pub enable_recall_index: bool,
    pub enable_media_archive: bool,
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
            reclaim_interval: Some(Duration::from_secs(reclaim::DEFAULT_RECLAIM_INTERVAL_SECS)),
            titlegen_interval: Some(Duration::from_secs(10)),
            recall_index_interval: Some(Duration::from_secs(
                recall_indexer::configured_recall_index_interval_secs(),
            )),
            media_archive_interval: Some(Duration::from_secs(
                media_archiver::DEFAULT_MEDIA_ARCHIVE_INTERVAL_SECS,
            )),
            limit_per_runtime: 200,
            write_attention: true,
            enable_titlegen: true,
            enable_recall_index: true,
            enable_media_archive: true,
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

/// Complete artifacts produced by a single daemon scan/attention tick so downstream
/// hooks (APNs push, live Server Push notification/list wake) reuse already-loaded
/// `attention_map` and `active_runs` without re-opening SQLite on the hot path.
pub struct DaemonTickArtifacts {
    pub stats: DaemonTickStats,
    pub snapshot: corral_core::snapshot::SidebarSnapshot,
    pub attention_map: HashMap<String, AttentionRow>,
    pub active_runs: HashMap<String, DelegatedRunInfo>,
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

/// Minimum interval between disk flushes of `sidebar-snapshot.json` when ONLY non-UI
/// metadata (`size_bytes`, sub-minute `file_mtime`/`effective_mtime`) changed while order,
/// status tags, titles, messages, `display_time`, live state, and read watermarks stayed
/// identical. Any user-visible change still flushes immediately with zero delay.
const METADATA_ONLY_SNAPSHOT_FLUSH_INTERVAL: Duration = Duration::from_secs(30);

/// Computes a structural fingerprint of all user-visible fields in `SidebarSnapshot`.
/// Changes to this hash always flush `sidebar-snapshot.json` immediately.
fn snapshot_ui_hash(snap: &corral_core::snapshot::SidebarSnapshot) -> u64 {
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
            mix(&mut h, s.display_time.as_bytes());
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

/// Computes a full structural fingerprint including `size_bytes` and exact `mtime`s.
fn snapshot_content_hash(snap: &corral_core::snapshot::SidebarSnapshot) -> u64 {
    let mut h = snapshot_ui_hash(snap);
    let mix = |acc: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *acc ^= u64::from(b);
            *acc = acc.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for rows in snap.sessions.values() {
        for s in rows {
            mix(&mut h, &s.effective_mtime().to_bits().to_le_bytes());
            mix(&mut h, &s.file_mtime.to_bits().to_le_bytes());
            mix(&mut h, &s.size_bytes.to_le_bytes());
        }
    }
    h
}

#[derive(Default)]
struct SnapshotWriteState {
    last_full_hash: Option<u64>,
    last_ui_hash: Option<u64>,
    last_disk_write: Option<Instant>,
}

/// Executes a single scan -> attention sync -> atomic snapshot tick and returns all
/// tick artifacts, skipping alias migrations already applied during this daemon run.
pub fn run_once_with_artifacts(
    cfg: &DaemonConfig,
    last_hash: &mut Option<u64>,
    migrated_aliases: &mut HashSet<(String, String)>,
) -> Result<DaemonTickArtifacts> {
    let mut write_state = SnapshotWriteState {
        last_full_hash: *last_hash,
        last_ui_hash: None,
        last_disk_write: None,
    };
    let artifacts = run_once_with_artifacts_state(cfg, &mut write_state, migrated_aliases)?;
    *last_hash = write_state.last_full_hash;
    Ok(artifacts)
}

fn run_once_with_artifacts_state(
    cfg: &DaemonConfig,
    write_state: &mut SnapshotWriteState,
    migrated_aliases: &mut HashSet<(String, String)>,
) -> Result<DaemonTickArtifacts> {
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
        // Promote provisional attention/view and sidebar layout rows onto canonical keys
        // once per newly observed alias pair instead of re-scanning SQLite on every tick.
        let aliases = resolve_hosted_aliases_with(&snap, &hosted);
        let new_aliases: Vec<(&String, &String)> = aliases
            .iter()
            .filter(|(old_k, new_k)| {
                !migrated_aliases.contains(&((*old_k).clone(), (*new_k).clone()))
            })
            .collect();
        if !new_aliases.is_empty() {
            let layout_store = LayoutStore::new(
                cfg.snapshot_path
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join("sidebar-layout.sqlite3"),
            );
            for (old_key, new_key) in new_aliases {
                if let (Some((old_rt, old_id)), Some((new_rt, new_id))) =
                    (old_key.split_once(':'), new_key.split_once(':'))
                {
                    if old_rt == new_rt {
                        let _ = migrate_session(&cfg.attention_db_path, old_rt, old_id, new_id);
                        let _ = layout_store.migrate_session_key(old_key, new_key);
                    }
                }
                migrated_aliases.insert((old_key.clone(), new_key.clone()));
            }
            if migrated_aliases.len() > 2048 {
                migrated_aliases.clear();
            }
        }
        sync_from_snapshot(&cfg.attention_db_path, &snap, &active_runs, now)?
    } else {
        0
    };

    let attention_map = if cfg.write_attention {
        load_attention_map(&cfg.attention_db_path)
    } else {
        HashMap::new()
    };

    let ui_hash = snapshot_ui_hash(&snap);
    let full_hash = snapshot_content_hash(&snap);
    let file_missing = !cfg.snapshot_path.is_file();
    let unchanged_full = write_state.last_full_hash == Some(full_hash);
    let ui_changed = !unchanged_full && write_state.last_ui_hash != Some(ui_hash);
    let meta_only_changed = !unchanged_full && !ui_changed;
    let meta_flush_due = meta_only_changed
        && write_state
            .last_disk_write
            .is_none_or(|t| t.elapsed() >= METADATA_ONLY_SNAPSHOT_FLUSH_INTERVAL);
    let snapshot_written = if file_missing || ui_changed || meta_flush_due {
        snap.write_atomic(&cfg.snapshot_path)?;
        write_state.last_ui_hash = Some(ui_hash);
        write_state.last_full_hash = Some(full_hash);
        write_state.last_disk_write = Some(Instant::now());
        true
    } else {
        if meta_only_changed {
            // Keep co-located `corral-remote` readers fresh in RAM without rewriting 1.4MB JSON
            // on disk for mid-turn `size_bytes`/`file_mtime` drift.
            snap.update_in_process_cache(&cfg.snapshot_path);
        }
        false
    };

    let stats = DaemonTickStats {
        total_sessions: snap.total_sessions(),
        active_runs: active_runs.len(),
        attention_updated,
        snapshot_written,
        elapsed_ms: (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
    };
    Ok(DaemonTickArtifacts {
        stats,
        snapshot: snap,
        attention_map,
        active_runs,
    })
}

/// Executes a single scan -> attention sync -> atomic snapshot tick and returns both stats and snapshot.
pub fn run_once_with_snapshot(
    cfg: &DaemonConfig,
    last_hash: &mut Option<u64>,
) -> Result<(DaemonTickStats, corral_core::snapshot::SidebarSnapshot)> {
    let mut migrated = HashSet::new();
    let artifacts = run_once_with_artifacts(cfg, last_hash, &mut migrated)?;
    Ok((artifacts.stats, artifacts.snapshot))
}

/// Executes a single scan -> attention sync -> atomic snapshot tick.
pub fn run_once(cfg: &DaemonConfig, last_hash: &mut Option<u64>) -> Result<DaemonTickStats> {
    let (stats, _) = run_once_with_snapshot(cfg, last_hash)?;
    Ok(stats)
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<&str>()
        .copied()
        .map(str::to_string)
        .or_else(|| payload.downcast::<String>().ok().map(|s| *s))
        .unwrap_or_else(|| "unknown panic".to_string())
}

fn snapshot_has_active_attention(
    snap: &corral_core::snapshot::SidebarSnapshot,
    att_map: &HashMap<String, AttentionRow>,
    active_runs: &HashMap<String, DelegatedRunInfo>,
) -> bool {
    let now = now_unix_f64();
    snap.sessions.values().flatten().any(|s| {
        if !(s.live || s.keepalive_name.is_some()) {
            return false;
        }
        let key = s.key();
        let short_key = format!("{}:{}", s.source, s.short_id);
        let run = active_runs
            .get(&key)
            .or_else(|| active_runs.get(&short_key));
        let row = corral_core::attention::lookup_attention_row(att_map, s);
        matches!(
            corral_core::attention::resolve_session_attention(s, row, run, now).attention,
            "working" | "waiting"
        )
    })
}

fn run_loop_holding_lock<F>(
    cfg: &DaemonConfig,
    stop: Arc<AtomicBool>,
    _guard: DaemonLockGuard,
    mut on_tick: F,
) -> Result<()>
where
    F: FnMut(&DaemonTickArtifacts),
{
    // Start a native OS filesystem watcher (macOS FSEvents NoDefer) on active runtime roots
    // so finishing an agent turn wakes the scan/attention/notification loop in ~100ms instead
    // of sleeping for the 5-15s fallback poll interval.
    let _fs_watcher = watcher::RuntimeFsWatcher::start(&watcher::runtime_watch_dirs(
        &home_dir(),
        &cfg.control_root,
    ));

    let mut write_state = SnapshotWriteState::default();
    let mut migrated_aliases: HashSet<(String, String)> = HashSet::new();
    let mut last_reclaim: Option<Instant> = None;
    let mut last_titlegen: Option<Instant> = None;
    let mut last_recall_index: Option<Instant> = None;
    let mut last_media_archive: Option<Instant> = None;
    let reclaim_running = Arc::new(AtomicBool::new(false));
    let titlegen_running = Arc::new(AtomicBool::new(false));
    let recall_index_running = Arc::new(AtomicBool::new(false));
    let media_archive_running = Arc::new(AtomicBool::new(false));
    let mut idle_streak: u32 = 0;
    let stop_check_slice = Duration::from_millis(250);
    // Coalesce burst filesystem writes arriving mid-tick without starving turn-end latency.
    let wake_coalesce = Duration::from_millis(350);

    while !stop.load(Ordering::SeqCst) {
        // Sample wake generation before the tick so any wake arriving during
        // scan/hook triggers an immediate coalesced follow-up tick instead of
        // waiting until the next fallback sleep interval expires.
        let wake_gen = corral_core::attention::daemon_wake_generation();
        let mut had_activity = false;
        let tick_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_once_with_artifacts_state(cfg, &mut write_state, &mut migrated_aliases)
        }));
        match tick_res {
            Ok(Ok(artifacts)) => {
                corral_core::attention::record_daemon_tick(now_unix_f64() as u64);
                had_activity = artifacts.stats.snapshot_written
                    || artifacts.stats.attention_updated > 0
                    || snapshot_has_active_attention(
                        &artifacts.snapshot,
                        &artifacts.attention_map,
                        &artifacts.active_runs,
                    );
                if let Err(err) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    on_tick(&artifacts);
                })) {
                    eprintln!(
                        "[corral-daemon] on_snapshot panicked: {}",
                        panic_message(err)
                    );
                }

                // Offload periodic hosted-session reclaim to a low-priority background thread
                // so `tmux`/`footprint`/`ps` never stall scan/attention/push latency.
                if let Some(r_int) = cfg.reclaim_interval {
                    let due = last_reclaim.is_none_or(|t| t.elapsed() >= r_int);
                    if due
                        && reclaim_running
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                            .is_ok()
                    {
                        last_reclaim = Some(Instant::now());
                        let flag = Arc::clone(&reclaim_running);
                        let rcfg = reclaim::ReclaimConfig {
                            control_root: cfg.control_root.clone(),
                            attention_db: cfg.attention_db_path.clone(),
                            snapshot_path: cfg.snapshot_path.clone(),
                            ..Default::default()
                        };
                        let snap_clone = artifacts.snapshot.clone();
                        let pass_path = cfg.reclaim_pass_path.clone();
                        let _ = std::thread::Builder::new()
                            .name("corral-reclaim".into())
                            .spawn(move || {
                                corral_core::schedprio::demote_background();
                                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    reclaim::reclaim_hosted_sessions_with_snapshot_and_pressure(
                                        &rcfg,
                                        Some(&snap_clone),
                                        Some(&pass_path),
                                    )
                                })) {
                                    Ok(Ok(_report)) => {}
                                    Ok(Err(err)) => {
                                        eprintln!("[corral-daemon] reclaim error: {err:#}");
                                    }
                                    Err(err) => {
                                        eprintln!(
                                            "[corral-daemon] reclaim panicked: {}",
                                            panic_message(err)
                                        );
                                    }
                                }
                                flag.store(false, Ordering::Release);
                            });
                    }
                }

                // Offload throttled LLM title generation to a low-priority background thread
                // so gateway HTTP requests (up to 20s timeout) never freeze session scans or pushes.
                if cfg.enable_titlegen {
                    if let Some(t_int) = cfg.titlegen_interval {
                        let effective_interval = if artifacts.stats.snapshot_written {
                            t_int.min(Duration::from_secs(3))
                        } else {
                            t_int
                        };
                        let due = last_titlegen.is_none_or(|t| t.elapsed() >= effective_interval);
                        if due
                            && titlegen_running
                                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                                .is_ok()
                        {
                            last_titlegen = Some(Instant::now());
                            let flag = Arc::clone(&titlegen_running);
                            let snap_clone = artifacts.snapshot.clone();
                            let _ = std::thread::Builder::new()
                                .name("corral-titlegen".into())
                                .spawn(move || {
                                    corral_core::schedprio::demote_background();
                                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                        || titlegen::run_titlegen_pass(&snap_clone, 2),
                                    )) {
                                        Ok(Ok(_stats)) => {}
                                        Ok(Err(err)) => {
                                            eprintln!("[corral-daemon] titlegen error: {err:#}");
                                        }
                                        Err(err) => {
                                            eprintln!(
                                                "[corral-daemon] titlegen panicked: {}",
                                                panic_message(err)
                                            );
                                        }
                                    }
                                    flag.store(false, Ordering::Release);
                                });
                        }
                    }
                }

                // Offload bounded, strictly-offline incremental recall indexing to a low-priority
                // background thread so new sessions become searchable via `corral recall` automatically.
                if cfg.enable_recall_index {
                    if let Some(r_int) = cfg.recall_index_interval {
                        let due = last_recall_index.is_none_or(|t| t.elapsed() >= r_int);
                        if due
                            && recall_index_running
                                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                                .is_ok()
                        {
                            last_recall_index = Some(Instant::now());
                            let flag = Arc::clone(&recall_index_running);
                            let _ = std::thread::Builder::new()
                                .name("corral-recall-indexer".into())
                                .spawn(move || {
                                    corral_core::schedprio::demote_background();
                                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                        || {
                                            recall_indexer::run_recall_index_pass(
                                                recall_indexer::DEFAULT_DAEMON_MAX_SESSIONS_PER_PASS,
                                                recall_indexer::DEFAULT_DAEMON_MAX_EMBED_CHUNKS_PER_PASS,
                                            )
                                        },
                                    )) {
                                        Ok(Ok(_report)) => {}
                                        Ok(Err(err)) => {
                                            eprintln!("[corral-daemon] recall_indexer error: {err:#}");
                                        }
                                        Err(err) => {
                                            eprintln!(
                                                "[corral-daemon] recall_indexer panicked: {}",
                                                panic_message(err)
                                            );
                                        }
                                    }
                                    flag.store(false, Ordering::Release);
                                });
                        }
                    }
                }

                // Proactively archive local images cited in recent/changed sessions so
                // ephemeral `/tmp` screenshots survive host reboots across devices.
                if cfg.enable_media_archive {
                    if let Some(m_int) = cfg.media_archive_interval {
                        let due = last_media_archive.is_none_or(|t| t.elapsed() >= m_int);
                        if due
                            && media_archive_running
                                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                                .is_ok()
                        {
                            last_media_archive = Some(Instant::now());
                            let candidates =
                                media_archiver::collect_candidates(&artifacts.snapshot);
                            if candidates.is_empty() {
                                media_archive_running.store(false, Ordering::Release);
                            } else {
                                let flag = Arc::clone(&media_archive_running);
                                let _ = std::thread::Builder::new()
                                    .name("corral-media-archiver".into())
                                    .spawn(move || {
                                        corral_core::schedprio::demote_background();
                                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                            || {
                                                media_archiver::run_archive_pass(
                                                    &candidates,
                                                    corral_core::media_archive::global_media_archive(),
                                                )
                                            },
                                        )) {
                                            Ok(_stats) => {}
                                            Err(err) => {
                                                eprintln!(
                                                    "[corral-daemon] media_archiver panicked: {}",
                                                    panic_message(err)
                                                );
                                            }
                                        }
                                        flag.store(false, Ordering::Release);
                                    });
                            }
                        }
                    }
                }
            }
            Ok(Err(err)) => {
                eprintln!("[corral-daemon] tick error: {err:#}");
            }
            Err(err) => {
                eprintln!("[corral-daemon] tick panicked: {}", panic_message(err));
                write_state = SnapshotWriteState::default();
            }
        }
        if had_activity {
            idle_streak = 0;
        } else {
            idle_streak = idle_streak.saturating_add(1);
        }
        // If another filesystem/RPC wake arrived while the tick ran, coalesce briefly so
        // rapid streaming writes batch cleanly without missing the final turn-end write.
        if corral_core::attention::daemon_wake_generation() != wake_gen {
            idle_streak = 0;
            let coalesce_deadline = Instant::now() + wake_coalesce;
            while !stop.load(Ordering::SeqCst) && Instant::now() < coalesce_deadline {
                let rem = coalesce_deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(rem.min(Duration::from_millis(30)));
            }
            continue;
        }

        // Gentle fallback poll cadence (5s -> 10s -> 15s cap); FSEvents/RPC wakes preempt
        // immediately via Condvar in <1ms.
        let sleep_dur = match idle_streak {
            0..=2 => cfg.interval,
            3..=5 => cfg.interval.saturating_mul(2).min(Duration::from_secs(10)),
            _ => cfg.interval.saturating_mul(3).min(Duration::from_secs(15)),
        };
        let deadline = Instant::now() + sleep_dur;
        while !stop.load(Ordering::SeqCst) {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            if corral_core::attention::wait_for_daemon_wake(
                wake_gen,
                remaining.min(stop_check_slice),
            ) {
                idle_streak = 0;
                break;
            }
        }
    }
    Ok(())
}

/// Runs the background daemon loop with full tick artifacts (snapshot + attention_map +
/// active_runs) delivered to `on_tick` until `stop` is set to `true`.
pub fn run_loop_with_artifacts_hook<F>(
    cfg: &DaemonConfig,
    stop: Arc<AtomicBool>,
    on_tick: F,
) -> Result<()>
where
    F: FnMut(&DaemonTickArtifacts),
{
    let mut logged_wait = false;
    let sleep_step = Duration::from_millis(200);
    let guard = loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        match DaemonLockGuard::try_acquire(&cfg.lock_path)? {
            Some(g) => break g,
            None => {
                if !logged_wait {
                    eprintln!(
                        "[corral-daemon] lock held on {}; waiting to acquire",
                        cfg.lock_path.display()
                    );
                    logged_wait = true;
                }
                let deadline = Instant::now() + Duration::from_secs(1);
                while !stop.load(Ordering::SeqCst) && Instant::now() < deadline {
                    std::thread::sleep(sleep_step);
                }
            }
        }
    };
    run_loop_holding_lock(cfg, stop, guard, on_tick)
}

/// Runs the background daemon loop (scan, attention, periodic reclaim, periodic titlegen,
/// and optional snapshot hook for APNs push notifications) until `stop` is set to `true`.
/// Retries lock acquisition cleanly so transient restart overlaps never kill the loop.
pub fn run_loop_with_hook<F>(
    cfg: &DaemonConfig,
    stop: Arc<AtomicBool>,
    mut on_snapshot: F,
) -> Result<()>
where
    F: FnMut(&corral_core::snapshot::SidebarSnapshot),
{
    run_loop_with_artifacts_hook(cfg, stop, move |artifacts| {
        on_snapshot(&artifacts.snapshot);
    })
}

/// Runs the background daemon loop until `stop` is set to `true`.
pub fn run_loop(cfg: &DaemonConfig, stop: Arc<AtomicBool>) -> Result<()> {
    let Some(guard) = DaemonLockGuard::try_acquire(&cfg.lock_path)? else {
        anyhow::bail!(
            "another corral-daemon instance already holds {}",
            cfg.lock_path.display()
        );
    };
    run_loop_holding_lock(cfg, stop, guard, |_| {})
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
            recall_index_interval: None,
            media_archive_interval: None,
            limit_per_runtime: 5,
            write_attention: true,
            enable_titlegen: false,
            enable_recall_index: false,
            enable_media_archive: false,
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
            pid_started_at: None,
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

    #[test]
    fn daemon_loop_survives_hook_panic_and_wakes_immediately() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-daemon-resilience-{nanos}"));
        let cfg = DaemonConfig {
            snapshot_path: dir.join("sidebar-snapshot.json"),
            attention_db_path: dir.join("session-attention.sqlite3"),
            control_root: dir.join("control"),
            lock_path: dir.join("daemon.lock"),
            reclaim_pass_path: dir.join("reclaim-pass.json"),
            interval: Duration::from_secs(30),
            reclaim_interval: None,
            titlegen_interval: None,
            recall_index_interval: None,
            media_archive_interval: None,
            limit_per_runtime: 5,
            write_attention: true,
            enable_titlegen: false,
            enable_recall_index: false,
            enable_media_archive: false,
            runtimes_filter: Some(vec!["kimi".to_string()]),
        };

        let stop = Arc::new(AtomicBool::new(false));
        let stop_hook = stop.clone();
        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ticks_hook = ticks.clone();

        let started = Instant::now();
        let handle = std::thread::spawn(move || {
            run_loop_with_hook(&cfg, stop_hook, move |_| {
                let n = ticks_hook.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    panic!("simulated on_snapshot panic on tick 1");
                }
            })
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while ticks.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(ticks.load(Ordering::SeqCst), 1);

        // Wake the 30s sleeping loop early and verify tick 2 runs cleanly despite tick 1 panic.
        corral_core::attention::notify_daemon_wake();
        let deadline2 = Instant::now() + Duration::from_secs(5);
        while ticks.load(Ordering::SeqCst) < 2 && Instant::now() < deadline2 {
            std::thread::sleep(Duration::from_millis(20));
        }
        let elapsed = started.elapsed();
        stop.store(true, Ordering::SeqCst);
        let res = handle.join().expect("daemon thread must not crash");
        assert!(res.is_ok());
        assert!(
            ticks.load(Ordering::SeqCst) >= 2,
            "daemon must survive tick 1 hook panic and run tick 2"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "notify_daemon_wake must wake daemon well before 30s interval (elapsed={elapsed:?})"
        );
        assert!(corral_core::attention::last_daemon_tick_unix() > 0);

        let _ = fs::remove_dir_all(dir);
    }
}
