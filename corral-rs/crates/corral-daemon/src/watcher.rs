//! Low-latency native filesystem watcher for active agent runtime session roots.
//!
//! On macOS, uses a single recursive `FSEventStream` with `kFSEventStreamCreateFlagNoDefer`
//! and `kFSEventStreamCreateFlagFileEvents` (80ms coalescing latency, zero extra file
//! descriptors) dispatched on a private serial GCD queue so any agent turn write wakes
//! `corral-daemon` within tens of milliseconds instead of waiting for the 5-15s poll interval.

use std::path::{Path, PathBuf};

/// Returns all existing native runtime directories (plus Corral's control store) that should
/// wake the background scan/attention daemon when written.
pub fn runtime_watch_dirs(home: &Path, control_root: &Path) -> Vec<PathBuf> {
    let candidates = [
        // Claude Code
        home.join(".claude/projects"),
        home.join(".claude/sessions"),
        // Codex
        home.join(".codex/sessions"),
        // OpenCode
        home.join(".local/share/opencode"),
        // Cursor
        home.join(".cursor/chats"),
        // Pi
        home.join(".pi/agent/sessions"),
        home.join(".pi/agent/corral-claims"),
        // Antigravity (CLI / IDE / legacy roots — watching the root covers `brain/`,
        // `conversations/`, `presence/`, AND root-level `conversation_summaries.db-wal`
        // whose flip from `RUNNING` to `IDLE` unlocks `STATUS_DONE` completion detection!)
        home.join(".gemini/antigravity"),
        home.join(".gemini/antigravity-cli"),
        home.join(".gemini/antigravity-ide"),
        home.join(".gemini/antigravity-backup"),
        home.join(".gemini/antigravity-acp"),
        home.join(".config/antigravity"),
        // Corral control runs (A2A / delegated runs)
        control_root.to_path_buf(),
    ];
    let mut dirs: Vec<PathBuf> = candidates.into_iter().filter(|p| p.is_dir()).collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

/// Filters FSEvents paths so only meaningful runtime session/history/DB/lock/claim writes
/// wake the daemon (ignoring `.DS_Store`, temporary media/scratch files, and caches).
#[cfg(any(target_os = "macos", test))]
pub(crate) fn is_relevant_runtime_event_path(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    if lower.ends_with("/.ds_store")
        || lower.ends_with("/history.jsonl")
        || lower.contains("/chunks/")
        || lower.contains("/.git/")
        || lower.contains("/scratch/")
        || lower.contains("/images/")
        || lower.contains("/media/")
        || lower.contains("/update-staging/")
        || lower.contains("/browser/")
        || lower.contains("/skills/")
        || lower.contains("/builtin/")
        || lower.contains("/mcp/")
        || lower.contains("/daemon/")
    {
        return false;
    }
    // High-signal session history, SQLite DB/WAL, metadata, claim, and presence lock files.
    // Explicitly exclude `-shm` files: read-only SQLite WAL readers touch `-shm`, which would
    // otherwise cause self-triggering scan storms.
    lower.ends_with(".jsonl")
        || lower.ends_with(".json")
        || lower.ends_with(".db")
        || lower.ends_with(".db-wal")
        || lower.ends_with(".sqlite")
        || lower.ends_with(".sqlite-wal")
        || lower.ends_with(".sqlite3")
        || lower.ends_with(".sqlite3-wal")
        || lower.ends_with(".lock")
}

#[cfg(target_os = "macos")]
mod macos_fsevents {
    use std::ffi::{c_char, c_void, CStr, CString};
    use std::path::PathBuf;
    use std::ptr;

    use super::is_relevant_runtime_event_path;

    type CFAllocatorRef = *const c_void;
    type CFArrayRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFIndex = isize;
    type CFTimeInterval = f64;
    type FSEventStreamRef = *mut c_void;
    type FSEventStreamEventId = u64;
    type FSEventStreamCreateFlags = u32;
    type FSEventStreamEventFlags = u32;
    type DispatchQueueRef = *mut c_void;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_FS_EVENT_STREAM_EVENT_ID_SINCE_NOW: FSEventStreamEventId = 0xFFFF_FFFF_FFFF_FFFF;
    const K_FS_EVENT_STREAM_CREATE_FLAG_NO_DEFER: FSEventStreamCreateFlags = 0x0000_0002;
    const K_FS_EVENT_STREAM_CREATE_FLAG_IGNORE_SELF: FSEventStreamCreateFlags = 0x0000_0008;
    const K_FS_EVENT_STREAM_CREATE_FLAG_FILE_EVENTS: FSEventStreamCreateFlags = 0x0000_0010;
    // File-level mutation flags (Created | Removed | Renamed | Modified).
    const K_FS_EVENT_MUTATION_MASK: FSEventStreamEventFlags =
        0x0000_0100 | 0x0000_0200 | 0x0000_0800 | 0x0000_1000;

    #[repr(C)]
    struct FSEventStreamContext {
        version: CFIndex,
        info: *mut c_void,
        retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
        release: Option<extern "C" fn(*const c_void)>,
        copy_description: Option<extern "C" fn(*const c_void) -> CFStringRef>,
    }

    type FSEventStreamCallback = extern "C" fn(
        stream_ref: FSEventStreamRef,
        client_callback_info: *mut c_void,
        num_events: usize,
        event_paths: *mut c_void,
        event_flags: *const FSEventStreamEventFlags,
        event_ids: *const FSEventStreamEventId,
    );

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFTypeArrayCallBacks: c_void;
        fn CFStringCreateWithBytes(
            alloc: CFAllocatorRef,
            bytes: *const u8,
            num_bytes: CFIndex,
            encoding: u32,
            is_external_representation: u8,
        ) -> CFStringRef;
        fn CFArrayCreate(
            allocator: CFAllocatorRef,
            values: *const *const c_void,
            num_values: CFIndex,
            call_backs: *const c_void,
        ) -> CFArrayRef;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "CoreServices", kind = "framework")]
    extern "C" {
        fn FSEventStreamCreate(
            allocator: CFAllocatorRef,
            callback: FSEventStreamCallback,
            context: *mut FSEventStreamContext,
            paths_to_watch: CFArrayRef,
            since_when: FSEventStreamEventId,
            latency: CFTimeInterval,
            flags: FSEventStreamCreateFlags,
        ) -> FSEventStreamRef;
        fn FSEventStreamSetDispatchQueue(stream_ref: FSEventStreamRef, q: DispatchQueueRef);
        fn FSEventStreamStart(stream_ref: FSEventStreamRef) -> u8;
        fn FSEventStreamStop(stream_ref: FSEventStreamRef);
        fn FSEventStreamInvalidate(stream_ref: FSEventStreamRef);
        fn FSEventStreamRelease(stream_ref: FSEventStreamRef);
    }

    extern "C" {
        fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> DispatchQueueRef;
        fn dispatch_release(object: *mut c_void);
    }

    extern "C" fn fsevents_callback(
        _stream_ref: FSEventStreamRef,
        _client_callback_info: *mut c_void,
        num_events: usize,
        event_paths: *mut c_void,
        event_flags: *const FSEventStreamEventFlags,
        _event_ids: *const FSEventStreamEventId,
    ) {
        if num_events == 0 || event_paths.is_null() {
            return;
        }
        // SAFETY: `FSEventStreamCreate` without `kFSEventStreamCreateFlagUseCFTypes` passes
        // `event_paths` as a C array of `num_events` NUL-terminated `*const c_char` pointers,
        // and `event_flags` as a `num_events`-element `u32` array.
        let paths =
            unsafe { std::slice::from_raw_parts(event_paths as *const *const c_char, num_events) };
        let flags = if event_flags.is_null() {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(event_flags, num_events) }
        };
        let mut relevant = false;
        for (idx, &raw_ptr) in paths.iter().enumerate() {
            if raw_ptr.is_null() {
                continue;
            }
            let f = flags.get(idx).copied().unwrap_or(0);
            // Ignore pure open/xattr/finder-info events when file-level flags are present.
            if f != 0 && (f & K_FS_EVENT_MUTATION_MASK) == 0 {
                continue;
            }
            // SAFETY: guaranteed NUL-terminated UTF-8 filesystem path from CoreServices.
            if let Ok(path) = unsafe { CStr::from_ptr(raw_ptr) }.to_str() {
                if is_relevant_runtime_event_path(path) {
                    relevant = true;
                    break;
                }
            }
        }
        if relevant {
            corral_core::attention::notify_daemon_wake();
        }
    }

    pub struct RuntimeFsWatcher {
        stream: FSEventStreamRef,
        queue: DispatchQueueRef,
    }

    // SAFETY: `FSEventStreamRef` and `DispatchQueueRef` are only touched during construction
    // and teardown (`Drop`), never mutated concurrently.
    unsafe impl Send for RuntimeFsWatcher {}

    impl RuntimeFsWatcher {
        pub fn start(dirs: &[PathBuf]) -> Option<Self> {
            if dirs.is_empty() {
                return None;
            }
            let mut cf_strings: Vec<CFStringRef> = Vec::with_capacity(dirs.len());
            for dir in dirs {
                let resolved = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
                let s = resolved.to_string_lossy();
                let bytes = s.as_bytes();
                // SAFETY: valid UTF-8 slice and default allocator.
                let cf = unsafe {
                    CFStringCreateWithBytes(
                        ptr::null(),
                        bytes.as_ptr(),
                        bytes.len() as CFIndex,
                        K_CF_STRING_ENCODING_UTF8,
                        0,
                    )
                };
                if !cf.is_null() {
                    cf_strings.push(cf);
                }
            }
            if cf_strings.is_empty() {
                return None;
            }
            // SAFETY: `cf_strings` holds valid `CFStringRef` items for the duration of `CFArrayCreate`.
            let cf_array = unsafe {
                CFArrayCreate(
                    ptr::null(),
                    cf_strings.as_ptr(),
                    cf_strings.len() as CFIndex,
                    &kCFTypeArrayCallBacks,
                )
            };
            for cf in cf_strings {
                // SAFETY: `CFArrayCreate` retained each element via `kCFTypeArrayCallBacks`.
                unsafe { CFRelease(cf) };
            }
            if cf_array.is_null() {
                return None;
            }

            let mut ctx = FSEventStreamContext {
                version: 0,
                info: ptr::null_mut(),
                retain: None,
                release: None,
                copy_description: None,
            };
            let flags = K_FS_EVENT_STREAM_CREATE_FLAG_NO_DEFER
                | K_FS_EVENT_STREAM_CREATE_FLAG_IGNORE_SELF
                | K_FS_EVENT_STREAM_CREATE_FLAG_FILE_EVENTS;
            // 80ms coalescing with NoDefer: first write wakes immediately (~5-20ms), burst
            // writes within 80ms coalesce cleanly.
            // SAFETY: valid `cf_array` and static callback pointer.
            let stream = unsafe {
                FSEventStreamCreate(
                    ptr::null(),
                    fsevents_callback,
                    &mut ctx,
                    cf_array,
                    K_FS_EVENT_STREAM_EVENT_ID_SINCE_NOW,
                    0.08,
                    flags,
                )
            };
            // SAFETY: `FSEventStreamCreate` copies the paths array.
            unsafe { CFRelease(cf_array) };
            if stream.is_null() {
                return None;
            }

            let label = CString::new("com.caozc.corral.daemon.fsevents").ok()?;
            // SAFETY: null `attr` creates a standard serial GCD queue.
            let queue = unsafe { dispatch_queue_create(label.as_ptr(), ptr::null()) };
            if queue.is_null() {
                unsafe { FSEventStreamRelease(stream) };
                return None;
            }
            // SAFETY: attaches stream to `queue` and starts event delivery.
            unsafe {
                FSEventStreamSetDispatchQueue(stream, queue);
                if FSEventStreamStart(stream) == 0 {
                    FSEventStreamInvalidate(stream);
                    FSEventStreamRelease(stream);
                    dispatch_release(queue);
                    return None;
                }
            }
            Some(Self { stream, queue })
        }
    }

    impl Drop for RuntimeFsWatcher {
        fn drop(&mut self) {
            // SAFETY: Apple-documented shutdown sequence for a dispatch-queue-scheduled stream.
            unsafe {
                FSEventStreamStop(self.stream);
                FSEventStreamInvalidate(self.stream);
                FSEventStreamRelease(self.stream);
                dispatch_release(self.queue);
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos_fsevents::RuntimeFsWatcher;

#[cfg(not(target_os = "macos"))]
pub struct RuntimeFsWatcher;

#[cfg(not(target_os = "macos"))]
impl RuntimeFsWatcher {
    pub fn start(_dirs: &[PathBuf]) -> Option<Self> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    #[test]
    fn relevant_path_filter_accepts_runtime_histories_and_ignores_noise() {
        assert!(is_relevant_runtime_event_path(
            "/Users/x/.gemini/antigravity-cli/brain/abc/.system_generated/logs/transcript_full.jsonl"
        ));
        assert!(is_relevant_runtime_event_path(
            "/Users/x/.gemini/antigravity-cli/conversations/abc.db-wal"
        ));
        assert!(is_relevant_runtime_event_path(
            "/Users/x/.gemini/antigravity-cli/conversation_summaries.db-wal"
        ));
        assert!(is_relevant_runtime_event_path(
            "/Users/x/.gemini/antigravity-cli/presence/abc.lock"
        ));
        assert!(is_relevant_runtime_event_path(
            "/Users/x/.pi/agent/sessions/proj/2026.jsonl"
        ));
        assert!(is_relevant_runtime_event_path(
            "/Users/x/.local/share/opencode/opencode.db-wal"
        ));
        assert!(is_relevant_runtime_event_path(
            "/Users/x/.cursor/chats/h/id/store.db-wal"
        ));
        assert!(is_relevant_runtime_event_path(
            "/Users/x/.codex/sessions/2026/12/13/rollout-1.jsonl"
        ));
        assert!(is_relevant_runtime_event_path(
            "/Users/x/.claude/projects/p/s.jsonl"
        ));
        assert!(!is_relevant_runtime_event_path("/Users/x/.pi/.DS_Store"));
        assert!(!is_relevant_runtime_event_path(
            "/Users/x/.gemini/antigravity-cli/brain/abc/scratch/tmp.json"
        ));
        assert!(!is_relevant_runtime_event_path(
            "/Users/x/.gemini/antigravity-cli/brain/abc/images/pic.png"
        ));
        assert!(!is_relevant_runtime_event_path(
            "/Users/x/.gemini/antigravity-cli/brain/abc/.system_generated/logs/chunks/001.jsonl"
        ));
        assert!(!is_relevant_runtime_event_path(
            "/Users/x/.claude/history.jsonl"
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_fsevents_watcher_wakes_daemon_promptly_on_jsonl_write() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("corral-fsevents-test-{nanos}"));
        let sub = dir.join("nested");
        std::fs::create_dir_all(&sub).unwrap();

        let _watcher = RuntimeFsWatcher::start(std::slice::from_ref(&dir))
            .expect("fsevents stream must start");
        // Give FSEvents a tiny moment to settle its initial registration before writing.
        std::thread::sleep(Duration::from_millis(80));
        let before = corral_core::attention::daemon_wake_generation();
        let t0 = Instant::now();
        // Write from a separate OS process to verify cross-process FSEvents delivery with
        // `kFSEventStreamCreateFlagIgnoreSelf` enabled (matching real agent runtimes).
        let target = sub.join("session.jsonl");
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", "printf '{\"type\":\"done\"}\\n' > \"$1\"", "sh"])
            .arg(&target)
            .status()
            .expect("spawn external writer");
        assert!(status.success());

        let woke = corral_core::attention::wait_for_daemon_wake(before, Duration::from_secs(2));
        let elapsed = t0.elapsed();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            woke,
            "FSEvents watcher must wake daemon on nested .jsonl write"
        );
        assert!(
            elapsed < Duration::from_millis(1000),
            "FSEvents wake must be fast (elapsed={elapsed:?})"
        );
    }
}
