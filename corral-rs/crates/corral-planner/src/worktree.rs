use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct WorktreeHandle {
    pub repo_path: PathBuf,
    pub worktree_path: PathBuf,
    pub branch: String,
}

/// Builds a `git` command targeting `dir` with inherited `GIT_*` environment
/// variables cleared so callers inside linked worktrees or git hooks never
/// mutate the parent repository.
pub(crate) fn git_cmd(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_PREFIX",
    ] {
        cmd.env_remove(var);
    }
    cmd.arg("-C").arg(dir);
    cmd
}

pub fn is_git_repo(path: &Path) -> bool {
    git_cmd(path)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    Merged,
    Conflict {
        conflicted_files: Vec<String>,
        stderr: String,
    },
}

pub fn create_worktree(
    repo_path: &Path,
    worktrees_root: &Path,
    plan_id: &str,
    node_id: &str,
) -> Result<WorktreeHandle> {
    create_worktree_for_key(repo_path, worktrees_root, plan_id, node_id)
}

pub fn create_worktree_for_key(
    repo_path: &Path,
    worktrees_root: &Path,
    plan_id: &str,
    key_slug: &str,
) -> Result<WorktreeHandle> {
    std::fs::create_dir_all(worktrees_root)?;
    let safe_key: String = key_slug
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let branch = format!("corral-plan/{}/{}", plan_id, safe_key);
    let wt_path = worktrees_root.join(format!("{}-{}", plan_id, safe_key));
    if wt_path.exists() {
        let _ = remove_worktree(repo_path, &wt_path, &branch);
    }
    let output = git_cmd(repo_path)
        .args(["worktree", "add", "-B", &branch])
        .arg(&wt_path)
        .arg("HEAD")
        .output()
        .context("failed to invoke git worktree add")?;
    if !output.status.success() {
        bail!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(WorktreeHandle {
        repo_path: repo_path.to_path_buf(),
        worktree_path: wt_path,
        branch,
    })
}

/// Auto-commits any uncommitted edits left in the worktree and returns whether
/// the branch has commits ahead of `repo_path`'s `HEAD`.
pub fn commit_worktree_changes(handle: &WorktreeHandle) -> Result<bool> {
    let status = git_cmd(&handle.worktree_path)
        .args(["status", "--porcelain"])
        .output()
        .context("failed to inspect worktree git status")?;
    if !status.status.success() {
        bail!(
            "git status failed in worktree '{}': {}",
            handle.worktree_path.display(),
            String::from_utf8_lossy(&status.stderr)
        );
    }
    if !String::from_utf8_lossy(&status.stdout).trim().is_empty() {
        let add = git_cmd(&handle.worktree_path)
            .args(["add", "-A"])
            .output()
            .context("failed to stage worktree changes")?;
        if !add.status.success() {
            bail!(
                "git add failed in worktree '{}': {}",
                handle.worktree_path.display(),
                String::from_utf8_lossy(&add.stderr)
            );
        }
        let cached = git_cmd(&handle.worktree_path)
            .args(["diff", "--cached", "--quiet"])
            .status()
            .context("failed to check staged worktree diff")?;
        if !cached.success() {
            let msg = format!("corral-plan: {}", handle.branch);
            let commit = git_cmd(&handle.worktree_path)
                .args([
                    "-c",
                    "user.name=CorralPlanner",
                    "-c",
                    "user.email=planner@local",
                    "commit",
                    "-m",
                    &msg,
                ])
                .output()
                .context("failed to commit worktree changes")?;
            if !commit.status.success() {
                bail!(
                    "git commit failed in worktree '{}': {}",
                    handle.worktree_path.display(),
                    String::from_utf8_lossy(&commit.stderr)
                );
            }
        }
    }

    let ahead = git_cmd(&handle.repo_path)
        .args(["rev-list", "--count", &format!("HEAD..{}", handle.branch)])
        .output()
        .context("failed to check commits ahead on worktree branch")?;
    let count: u32 = String::from_utf8_lossy(&ahead.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    Ok(count > 0)
}

/// Commits any pending worktree edits and attempts a clean `--no-ff` merge into
/// `repo_path`'s current `HEAD`. On conflict, aborts ONLY the merge in `repo_path`
/// and preserves the worktree and branch intact so the initiating agent can fuse them.
pub fn try_merge_into_main(handle: &WorktreeHandle) -> Result<MergeOutcome> {
    if !commit_worktree_changes(handle)? {
        return Ok(MergeOutcome::Merged);
    }

    let merge = git_cmd(&handle.repo_path)
        .args(["merge", "--no-ff", "--no-edit", &handle.branch])
        .output()
        .context("failed to merge worktree branch")?;
    if merge.status.success() {
        return Ok(MergeOutcome::Merged);
    }

    let conflict_out = git_cmd(&handle.repo_path)
        .args(["diff", "--name-only", "--diff-filter=U"])
        .output()
        .ok();
    let conflicted_files = conflict_out
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let stderr = String::from_utf8_lossy(&merge.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&merge.stdout).trim().to_string();
    let detail = if !stderr.is_empty() { stderr } else { stdout };

    // Abort only the incomplete merge in the main repository; never delete the worktree/branch.
    let _ = git_cmd(&handle.repo_path)
        .args(["merge", "--abort"])
        .output();

    Ok(MergeOutcome::Conflict {
        conflicted_files,
        stderr: detail,
    })
}

/// Syncs the main repository's current `HEAD` into a reused slot worktree so
/// subsequent nodes on that slot see commits merged from sibling parallel slots.
pub fn sync_from_main(handle: &WorktreeHandle) -> Result<MergeOutcome> {
    let _ = commit_worktree_changes(handle)?;
    let head_out = git_cmd(&handle.repo_path)
        .args(["rev-parse", "HEAD"])
        .output()
        .context("failed to resolve main repo HEAD")?;
    if !head_out.status.success() {
        bail!(
            "git rev-parse HEAD failed: {}",
            String::from_utf8_lossy(&head_out.stderr)
        );
    }
    let main_head = String::from_utf8_lossy(&head_out.stdout).trim().to_string();
    if main_head.is_empty() {
        return Ok(MergeOutcome::Merged);
    }
    let already_in = git_cmd(&handle.worktree_path)
        .args(["merge-base", "--is-ancestor", &main_head, "HEAD"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if already_in {
        return Ok(MergeOutcome::Merged);
    }

    let merge = git_cmd(&handle.worktree_path)
        .args([
            "-c",
            "user.name=CorralPlanner",
            "-c",
            "user.email=planner@local",
            "merge",
            "--no-ff",
            "--no-edit",
            &main_head,
        ])
        .output()
        .context("failed to sync main HEAD into slot worktree")?;
    if merge.status.success() {
        return Ok(MergeOutcome::Merged);
    }

    let conflict_out = git_cmd(&handle.worktree_path)
        .args(["diff", "--name-only", "--diff-filter=U"])
        .output()
        .ok();
    let conflicted_files = conflict_out
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let stderr = String::from_utf8_lossy(&merge.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&merge.stdout).trim().to_string();
    let detail = if !stderr.is_empty() { stderr } else { stdout };

    let _ = git_cmd(&handle.worktree_path)
        .args(["merge", "--abort"])
        .output();

    Ok(MergeOutcome::Conflict {
        conflicted_files,
        stderr: detail,
    })
}

pub fn is_branch_merged(repo_path: &Path, branch: &str) -> bool {
    git_cmd(repo_path)
        .args(["merge-base", "--is-ancestor", branch, "HEAD"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn merge_and_cleanup(handle: &WorktreeHandle) -> Result<()> {
    match try_merge_into_main(handle)? {
        MergeOutcome::Merged => {
            remove_worktree(&handle.repo_path, &handle.worktree_path, &handle.branch)?;
            Ok(())
        }
        MergeOutcome::Conflict {
            conflicted_files,
            stderr,
        } => {
            let files = if conflicted_files.is_empty() {
                "(unknown)".to_string()
            } else {
                conflicted_files.join(", ")
            };
            bail!(
                "git merge conflict for branch '{}' (worktree preserved at '{}', files: {}): {}",
                handle.branch,
                handle.worktree_path.display(),
                files,
                stderr
            );
        }
    }
}

pub fn remove_worktree(repo_path: &Path, worktree_path: &Path, branch: &str) -> Result<()> {
    let _ = git_cmd(repo_path)
        .args(["worktree", "remove", "--force"])
        .arg(worktree_path)
        .output();
    let _ = git_cmd(repo_path).args(["branch", "-D", branch]).output();
    Ok(())
}
