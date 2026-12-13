//! OS thread/process scheduling priority helpers (port of legacy `corral.schedprio`).
//!
//! - `boost_interactive`: elevates the TUI main thread (`QOS_CLASS_USER_INTERACTIVE` on macOS,
//!   clears lingering background `taskpolicy`, best-effort `nice(-5)`).
//! - `boost_ui_worker`: elevates background UI feeders (`QOS_CLASS_USER_INITIATED`).
//! - `demote_background`: lowers background scanner/daemon threads (`QOS_CLASS_UTILITY`,
//!   best-effort `nice(5)`) so heavy host scans never starve interactive panes.
//!
//! All OS calls are strictly best-effort and never fail startup.

/// Boosts the current interactive UI thread and clears any inherited background policy.
pub fn boost_interactive() {
    #[cfg(target_os = "macos")]
    {
        darwin_restore_foreground_policy();
        darwin_set_thread_qos(QOS_CLASS_USER_INTERACTIVE);
    }
    best_effort_nice(-5);
}

/// Boosts a UI worker thread feeding frames or control-channel reads.
pub fn boost_ui_worker() {
    #[cfg(target_os = "macos")]
    {
        darwin_set_thread_qos(QOS_CLASS_USER_INITIATED);
    }
}

/// Demotes the current background daemon/scanner thread so foreground UI stays responsive.
/// On macOS this adjusts only the calling thread's QoS class (`QOS_CLASS_UTILITY`) and avoids
/// process-wide `nice(5)`, which would otherwise throttle interactive RPC/WebSocket/relay
/// threads sharing the `corral serve` process.
pub fn demote_background() {
    #[cfg(target_os = "macos")]
    {
        darwin_set_thread_qos(QOS_CLASS_UTILITY);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        best_effort_nice(5);
    }
}

#[cfg(target_os = "macos")]
const QOS_CLASS_USER_INTERACTIVE: libc::qos_class_t = libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE;
#[cfg(target_os = "macos")]
const QOS_CLASS_USER_INITIATED: libc::qos_class_t = libc::qos_class_t::QOS_CLASS_USER_INITIATED;
#[cfg(target_os = "macos")]
const QOS_CLASS_UTILITY: libc::qos_class_t = libc::qos_class_t::QOS_CLASS_UTILITY;

#[cfg(target_os = "macos")]
fn darwin_set_thread_qos(qos_class: libc::qos_class_t) {
    // SAFETY: `pthread_set_qos_class_self_np` operates only on the calling thread.
    unsafe {
        let _ = libc::pthread_set_qos_class_self_np(qos_class, 0);
    }
}

#[cfg(target_os = "macos")]
fn darwin_restore_foreground_policy() {
    let pid = std::process::id().to_string();
    let _ = std::process::Command::new("taskpolicy")
        .args(["-B", "-p", &pid])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

fn best_effort_nice(delta: i32) {
    #[cfg(unix)]
    {
        // SAFETY: `nice` adjusts the process niceness; failures (EPERM) are ignored.
        unsafe {
            let _ = libc::nice(delta);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = delta;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qos_helpers_never_panic() {
        boost_ui_worker();
        demote_background();
    }
}
