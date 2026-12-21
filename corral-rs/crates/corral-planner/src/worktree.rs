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

pub fn create_worktree(
    repo_path: &Path,
    worktrees_root: &Path,
    plan_id: &str,
    node_id: &str,
) -> Result<WorktreeHandle> {
    std::fs::create_dir_all(worktrees_root)?;
    let safe_node: String = node_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let branch = format!("corral-plan/{}/{}", plan_id, safe_node);
    let wt_path = worktrees_root.join(format!("{}-{}", plan_id, safe_node));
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

pub fn merge_and_cleanup(handle: &WorktreeHandle) -> Result<()> {
    // Auto-commit any uncommitted edits left by the isolated node session before merging/cleanup.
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

    // Only merge if the worktree branch has commits ahead of HEAD
    let ahead = git_cmd(&handle.repo_path)
        .args(["rev-list", "--count", &format!("HEAD..{}", handle.branch)])
        .output()
        .context("failed to check commits ahead on worktree branch")?;
    let count: u32 = String::from_utf8_lossy(&ahead.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    if count > 0 {
        let merge = git_cmd(&handle.repo_path)
            .args(["merge", "--no-ff", "--no-edit", &handle.branch])
            .output()
            .context("failed to merge worktree branch")?;
        if !merge.status.success() {
            let _ = git_cmd(&handle.repo_path)
                .args(["merge", "--abort"])
                .output();
            bail!(
                "git merge conflict for branch '{}': {}",
                handle.branch,
                String::from_utf8_lossy(&merge.stderr)
            );
        }
    }
    remove_worktree(&handle.repo_path, &handle.worktree_path, &handle.branch)?;
    Ok(())
}

pub fn remove_worktree(repo_path: &Path, worktree_path: &Path, branch: &str) -> Result<()> {
    let _ = git_cmd(repo_path)
        .args(["worktree", "remove", "--force"])
        .arg(worktree_path)
        .output();
    let _ = git_cmd(repo_path).args(["branch", "-D", branch]).output();
    Ok(())
}
