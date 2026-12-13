//! Zero-dependency macOS native `kqueue` (`EVFILT_VNODE`) cache directory watcher.
//!
//! Uses a self-pipe wakeup fd on macOS so the background thread sleeps with zero
//! periodic timer wakeups when idle and exits immediately on `Drop`.

#[cfg(target_os = "macos")]
use std::ffi::CString;
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
#[cfg(target_os = "macos")]
use std::time::Instant;
use tokio::sync::mpsc::UnboundedSender;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchEvent {
    CacheChanged,
}

pub struct CacheWatcher {
    stop: Arc<AtomicBool>,
    #[cfg(target_os = "macos")]
    wake_wr: libc::c_int,
}

impl CacheWatcher {
    /// Starts a background `kqueue` watcher on `dir` (and `sidebar-layout.sqlite3` if present).
    /// Silently becomes a no-op if `dir` does not exist.
    pub fn start(dir: PathBuf, tx: UnboundedSender<WatchEvent>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();

        #[cfg(target_os = "macos")]
        {
            let mut pipe_fds = [-1i32; 2];
            let (wake_rd, wake_wr) = if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } == 0 {
                (pipe_fds[0], pipe_fds[1])
            } else {
                (-1, -1)
            };
            thread::spawn(move || {
                run_kqueue_loop(&dir, &tx, &stop_bg, wake_rd);
                if wake_rd >= 0 {
                    unsafe { libc::close(wake_rd) };
                }
            });
            Self { stop, wake_wr }
        }

        #[cfg(not(target_os = "macos"))]
        {
            thread::spawn(move || {
                run_fallback_loop(&dir, &tx, &stop_bg);
            });
            Self { stop }
        }
    }
}

impl Drop for CacheWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        #[cfg(target_os = "macos")]
        if self.wake_wr >= 0 {
            let b: u8 = 1;
            unsafe {
                let _ = libc::write(self.wake_wr, (&b as *const u8).cast(), 1);
                libc::close(self.wake_wr);
            }
            self.wake_wr = -1;
        }
    }
}

#[cfg(target_os = "macos")]
fn open_readonly_fd(path: &std::path::Path) -> Option<libc::c_int> {
    let cstr = CString::new(path.as_os_str().as_bytes()).ok()?;
    let fd = unsafe { libc::open(cstr.as_ptr(), libc::O_EVTONLY) };
    if fd >= 0 {
        Some(fd)
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn run_kqueue_loop(
    dir: &std::path::Path,
    tx: &UnboundedSender<WatchEvent>,
    stop: &AtomicBool,
    wake_rd: libc::c_int,
) {
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return;
    }

    let mut fds = Vec::new();
    let control_dir = crate::infra::control::control_root();
    let targets = [
        dir.to_path_buf(),
        dir.join("sidebar-layout.sqlite3"),
        dir.join("sidebar-layout.sqlite3-wal"),
        dir.join("session-attention.sqlite3"),
        dir.join("session-attention.sqlite3-wal"),
        control_dir.clone(),
        control_dir.join("runs.sqlite3"),
        control_dir.join("runs.sqlite3-wal"),
    ];
    for p in &targets {
        if let Some(fd) = open_readonly_fd(p) {
            fds.push(fd);
        }
    }
    if fds.is_empty() {
        unsafe { libc::close(kq) };
        return;
    }

    let fflags = libc::NOTE_WRITE | libc::NOTE_EXTEND | libc::NOTE_ATTRIB | libc::NOTE_RENAME;
    let mut changes: Vec<libc::kevent> = fds
        .iter()
        .map(|&fd| libc::kevent {
            ident: fd as usize,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_CLEAR,
            fflags,
            data: 0,
            udata: std::ptr::null_mut(),
        })
        .collect();
    if wake_rd >= 0 {
        changes.push(libc::kevent {
            ident: wake_rd as usize,
            filter: libc::EVFILT_READ,
            flags: libc::EV_ADD | libc::EV_ENABLE,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        });
    }

    let mut events = [libc::kevent {
        ident: 0,
        filter: 0,
        flags: 0,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    }; 8];

    let timeout_zero = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::kevent(
            kq,
            changes.as_ptr(),
            changes.len() as libc::c_int,
            std::ptr::null_mut(),
            0,
            &timeout_zero,
        );
    }

    let coalesce_window = Duration::from_millis(50);
    let max_coalesce = Duration::from_millis(150);
    let fallback_ts = libc::timespec {
        tv_sec: 2,
        tv_nsec: 0,
    };
    let idle_timeout_ptr = if wake_rd >= 0 {
        std::ptr::null()
    } else {
        &fallback_ts as *const libc::timespec
    };

    let mut pending = false;
    let mut first_event_at = Instant::now();
    let mut last_event_at = Instant::now();

    while !stop.load(Ordering::SeqCst) {
        let mut coalesce_ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let timeout_ptr = if pending {
            let until_quiet = coalesce_window.saturating_sub(last_event_at.elapsed());
            let until_cap = max_coalesce.saturating_sub(first_event_at.elapsed());
            let wait = until_quiet.min(until_cap);
            coalesce_ts.tv_sec = wait.as_secs() as libc::time_t;
            coalesce_ts.tv_nsec = wait.subsec_nanos() as libc::c_long;
            &coalesce_ts as *const libc::timespec
        } else {
            idle_timeout_ptr
        };

        let n = unsafe {
            libc::kevent(
                kq,
                std::ptr::null(),
                0,
                events.as_mut_ptr(),
                events.len() as libc::c_int,
                timeout_ptr,
            )
        };
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let now = Instant::now();
        if n > 0 {
            if !pending {
                pending = true;
                first_event_at = now;
            }
            last_event_at = now;
        }
        if pending
            && (n == 0
                || last_event_at.elapsed() >= coalesce_window
                || first_event_at.elapsed() >= max_coalesce)
        {
            pending = false;
            if tx.send(WatchEvent::CacheChanged).is_err() {
                break;
            }
        }
    }

    for fd in fds {
        unsafe { libc::close(fd) };
    }
    unsafe { libc::close(kq) };
}

#[cfg(not(target_os = "macos"))]
fn run_fallback_loop(dir: &std::path::Path, tx: &UnboundedSender<WatchEvent>, stop: &AtomicBool) {
    let mut last_mtime = std::fs::metadata(dir.join("sidebar-snapshot.json"))
        .and_then(|m| m.modified())
        .ok();
    while !stop.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(1000));
        let cur = std::fs::metadata(dir.join("sidebar-snapshot.json"))
            .and_then(|m| m.modified())
            .ok();
        if cur != last_mtime {
            last_mtime = cur;
            if tx.send(WatchEvent::CacheChanged).is_err() {
                break;
            }
        }
    }
}
