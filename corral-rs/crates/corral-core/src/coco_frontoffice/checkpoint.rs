use std::path::Path;
use std::process::{Command, Stdio};

/// Returns true when an upstream runtime/provider error indicates quota,
/// rate-limit, overload, or request-block exhaustion eligible for failover
/// and pre-interruption workspace checkpointing.
pub fn is_failover_eligible(err_text: &str) -> bool {
    let lower = err_text.to_ascii_lowercase();
    [
        "usage limit",
        "quota",
        "individual quota",
        "request blocked",
        "rate limit",
        "too many requests",
        "429",
        "overloaded",
        "capacity",
        "credit balance",
        "exhausted",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Appends a compact workspace git checkpoint summary to failover-eligible
/// (quota/usage-limit/request-blocked) failure messages so a resumed session
/// can continue immediately without losing track of partial edits.
pub fn format_failure_with_checkpoint(workdir: &Path, err_msg: &str) -> String {
    if !is_failover_eligible(err_msg) {
        return err_msg.to_string();
    }
    match collect_workspace_checkpoint_summary(workdir) {
        Some(checkpoint) => format!("{err_msg}\n\n{checkpoint}"),
        None => err_msg.to_string(),
    }
}

/// Collects a compact git workspace checkpoint summary (branch, HEAD, dirty
/// file list, diff stat) for `workdir`. Returns `None` if `workdir` is not a
/// readable git repository.
pub fn collect_workspace_checkpoint_summary(workdir: &Path) -> Option<String> {
    const MAX_STATUS_LINES: usize = 20;
    const MAX_DIFF_LINES: usize = 12;

    if !workdir.is_dir() {
        return None;
    }
    let git = |args: &[&str]| -> Option<String> {
        let out = Command::new("git")
            .args(args)
            .current_dir(workdir)
            .stdin(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
    };

    let branch = git(&["rev-parse", "--abbrev-ref", "HEAD"])?;
    let head = git(&["log", "-1", "--oneline"]).unwrap_or_default();
    let status_raw = git(&["status", "--short"]).unwrap_or_default();
    let diff_stat_raw = git(&["diff", "--stat"]).unwrap_or_default();

    let mut out = String::from("[Workspace Checkpoint Summary]");
    out.push_str(&format!("\nworkdir: {}", workdir.display()));
    out.push_str(&format!("\nbranch: {branch}"));
    if !head.is_empty() {
        out.push_str(&format!("\nhead: {head}"));
    }

    let status_lines: Vec<&str> = status_raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    if status_lines.is_empty() {
        out.push_str("\nworking_tree: clean");
    } else {
        out.push_str(&format!("\nchanged_files ({}):", status_lines.len()));
        for line in status_lines.iter().take(MAX_STATUS_LINES) {
            out.push_str(&format!("\n  {line}"));
        }
        if status_lines.len() > MAX_STATUS_LINES {
            out.push_str(&format!(
                "\n  ... (+{} more)",
                status_lines.len() - MAX_STATUS_LINES
            ));
        }
    }

    let diff_lines: Vec<&str> = diff_stat_raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    if !diff_lines.is_empty() {
        out.push_str("\ndiff_stat:");
        for line in diff_lines.iter().take(MAX_DIFF_LINES) {
            out.push_str(&format!("\n  {line}"));
        }
        if diff_lines.len() > MAX_DIFF_LINES {
            out.push_str(&format!(
                "\n  ... (+{} more)",
                diff_lines.len() - MAX_DIFF_LINES
            ));
        }
    }

    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "corral-checkpoint-test-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).expect("create temp dir");
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn failover_eligible_recognizes_upstream_quota_and_block_errors() {
        assert!(is_failover_eligible("Individual quota reached for model"));
        assert!(is_failover_eligible("Request blocked by upstream policy"));
        assert!(is_failover_eligible("Codex usage limit exceeded (429)"));
        assert!(!is_failover_eligible("syntax error in src/main.rs"));
    }

    #[test]
    fn quota_failure_appends_workspace_checkpoint_summary() {
        let dir = TempDir::new("git");
        let run_git = |args: &[&str]| {
            let st = Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .expect("git");
            assert!(st.success(), "git {:?} failed", args);
        };
        run_git(&["init", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);
        fs::write(dir.path().join("README.md"), "hello\n").unwrap();
        run_git(&["add", "README.md"]);
        run_git(&["commit", "-m", "init"]);

        fs::write(dir.path().join("README.md"), "hello\nupdated\n").unwrap();
        fs::write(dir.path().join("wip.txt"), "draft\n").unwrap();

        let formatted = format_failure_with_checkpoint(
            dir.path(),
            "Individual quota reached; all runtimes exhausted",
        );
        assert!(formatted.contains("[Workspace Checkpoint Summary]"));
        assert!(formatted.contains("branch: main"));
        assert!(formatted.contains("README.md"));
        assert!(formatted.contains("wip.txt"));
        assert!(formatted.contains("diff_stat:"));

        let plain = format_failure_with_checkpoint(dir.path(), "cargo test failed");
        assert_eq!(plain, "cargo test failed");
    }

    #[test]
    fn workspace_checkpoint_returns_none_for_non_git_dir() {
        let dir = TempDir::new("nongit");
        assert!(collect_workspace_checkpoint_summary(dir.path()).is_none());
    }
}
