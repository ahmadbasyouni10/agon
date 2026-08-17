//! Isolated git worktrees, one per racing agent.
//!
//! Each worktree has its own files and branch but shares the repo's object store,
//! so creating one is cheap. That's how N agents can edit the same repo at once.
//!
//! We shell out to `git` via `tokio::process` instead of `git2`, because
//! `git2::Worktree` is `!Send + !Sync` and wouldn't work with parallel races.
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// Owns a git worktree and its branch; Drop removes both.
pub struct WorktreeGuard {
    repo: PathBuf,
    worktree_path: PathBuf,
    branch: String,
}

impl WorktreeGuard {
    /// Add a worktree of `repo` at `worktree_path` on a new `branch` starting at `base`.
    /// Same `base` for every agent is what makes the race fair.
    pub async fn create(
        repo: &Path,
        worktree_path: &Path,
        branch: &str,
        base: &str,
    ) -> Result<Self> {
        let output = Command::new("git")
            .current_dir(repo)
            .args(["worktree", "add", "-b", branch])
            .arg(worktree_path)
            .arg(base)
            .output()
            .await
            .context("failed to spawn `git worktree add`")?;

        if !output.status.success() {
            bail!(
                "git worktree add failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        // So Ctrl-C can still remove this if Drop never runs.
        crate::cleanup::register_worktree(repo, worktree_path, branch);

        // Own the paths so the guard isn't tied to the caller's lifetimes.
        Ok(Self {
            repo: repo.to_path_buf(),
            worktree_path: worktree_path.to_path_buf(),
            branch: branch.to_string(),
        })
    }

    /// Worktree directory.
    pub fn path(&self) -> &Path {
        &self.worktree_path
    }
}

impl Drop for WorktreeGuard {
    fn drop(&mut self) {
        // Drop can't .await, so cleanup uses blocking std::process.
        cleanup(&self.repo, &self.worktree_path, &self.branch);
        // git cleanup first; then drop this from the Ctrl-C registry so reap_all
        // doesn't retry a worktree that's already gone.
        crate::cleanup::unregister_worktree(&self.worktree_path);
    }
}

/// Best-effort removal of a worktree and its branch.
/// Used by `Drop` and to sweep leftovers from a crashed run. Errors are ignored:
/// if the worktree is already gone there's nothing to do.
pub fn cleanup(repo: &Path, worktree_path: &Path, branch: &str) {
    // "nothing to remove" is a normal outcome (e.g. first-run sweep).
    let _ = std::process::Command::new("git")
        .current_dir(repo)
        .args(["worktree", "remove", "--force"])
        .arg(worktree_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    let _ = std::process::Command::new("git")
        .current_dir(repo)
        .args(["branch", "-D", branch])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Current HEAD, so every agent starts from the same commit.
pub async fn head_sha(repo: &Path) -> Result<String> {
    let output = Command::new("git")
        .current_dir(repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .await
        .context("failed to spawn `git rev-parse`")?;

    if !output.status.success() {
        bail!(
            "git rev-parse HEAD failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let sha = String::from_utf8(output.stdout).context("git printed invalid UTF-8")?;
    Ok(sha.trim().to_string())
}

/// Drop stale worktree bookkeeping (dirs deleted out from under git).
/// Cheap to run at startup after a crash.
pub async fn prune(repo: &Path) -> Result<()> {
    let status = Command::new("git")
        .current_dir(repo)
        .args(["worktree", "prune"])
        .status()
        .await
        .context("failed to spawn `git worktree prune`")?;

    if !status.success() {
        bail!("git worktree prune failed");
    }
    Ok(())
}

/// What an agent changed in its worktree, relative to the shared base commit.
pub struct DiffStats {
    /// Added + removed lines. Judge uses this as a tie breaker.
    pub changed_lines: u64,
    /// Full `git diff` text. The winner's patch is what the user applies.
    pub patch: String,
}

/// Measure everything the agent did in `workdir` since `base`.
/// `git add -A` first: new files are invisible to `git diff` until tracked,
/// and "the fix was a new file" is common. Staging in a throwaway worktree is fine.
pub async fn diff_stats(workdir: &Path, base: &str) -> Result<DiffStats> {
    let add = Command::new("git")
        .current_dir(workdir)
        .args(["add", "-A"])
        .output()
        .await
        .context("failed to spawn `git add -A`")?;
    if !add.status.success() {
        bail!(
            "git add -A failed: {}",
            String::from_utf8_lossy(&add.stderr).trim()
        );
    }

    // --numstat is "added<TAB>removed<TAB>path" per file, easier to parse than --stat.
    let numstat = Command::new("git")
        .current_dir(workdir)
        .args(["diff", "--cached", "--numstat", base])
        .output()
        .await
        .context("failed to spawn `git diff --numstat`")?;
    if !numstat.status.success() {
        bail!(
            "git diff --numstat failed: {}",
            String::from_utf8_lossy(&numstat.stderr).trim()
        );
    }
    let mut changed_lines = 0u64;
    for line in String::from_utf8_lossy(&numstat.stdout).lines() {
        let mut cols = line.split_whitespace();
        // Binary files show "-" for both counts; unwrap_or(0) skips them.
        let added: u64 = cols.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let removed: u64 = cols.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        changed_lines += added + removed;
    }

    let patch = Command::new("git")
        .current_dir(workdir)
        .args(["diff", "--cached", base])
        .output()
        .await
        .context("failed to spawn `git diff`")?;

    Ok(DiffStats {
        changed_lines,
        patch: String::from_utf8_lossy(&patch.stdout).into_owned(),
    })
}

/// The repo's worktrees, one per line (`git worktree list`).
pub async fn list(repo: &Path) -> Result<String> {
    let output = Command::new("git")
        .current_dir(repo)
        .args(["worktree", "list"])
        .output()
        .await
        .context("failed to spawn `git worktree list`")?;

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// Run a git command in `dir`, failing the test if git returns non-zero.
    async fn git(dir: &Path, args: &[&str]) -> Result<()> {
        let status = Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .await?;
        if !status.success() {
            bail!("git {args:?} failed");
        }
        Ok(())
    }

    /// A throwaway repo with a single (empty) commit, so worktrees have a base.
    async fn init_repo(dir: &Path) -> Result<()> {
        git(dir, &["init", "-q", "-b", "main"]).await?;
        git(
            dir,
            &[
                "-c",
                "user.email=test@agon.dev",
                "-c",
                "user.name=test",
                "commit",
                "--allow-empty",
                "-q",
                "-m",
                "init",
            ],
        )
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn worktree_is_created_then_cleaned_up_on_drop() -> Result<()> {
        let tmp = tempdir()?;
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo)?;
        init_repo(&repo).await?;

        let base = head_sha(&repo).await?;
        let wt = tmp.path().join("agent-0");
        let branch = "agon/test/agent-0";

        {
            let guard = WorktreeGuard::create(&repo, &wt, branch, &base).await?;
            assert!(guard.path().exists(), "worktree directory should exist");
            assert!(
                list(&repo).await?.contains("agent-0"),
                "new worktree should appear in `git worktree list`"
            );
        } // Drop removes the worktree + branch

        assert!(!wt.exists(), "worktree directory should be gone after drop");
        Ok(())
    }
}
