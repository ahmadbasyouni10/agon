//! Isolated git worktrees, one per racing agent.
//!
//! A worktree is like a second working directory attached to the same repo, it
//! has its own files, branch, and index but shares the one `.git` object store,
//! which is like history for the repo showing commits, etc.
//! so creating one is cheap (no history is copied). That isolation is what lets
//! N agents edit the same repo at once without colliding.
//!
//! I am using `git` binary (with `tokio::process`) to run commands
//! instead of `git2` crate, bc `git2::Worktree` is `!Send + !Sync` and would fight a
//! design whose whole point is running things in parallel. Send is when
//! you can move a value between threads, Sync is when you can share a value between threads.
//! And we can't do neither of these things with git2 crate

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// PathBuf is a type that represents a path to a file or dir so this can work across operating systems
/// WorkTreeGuard is a RAII (Resource Acquisition Is Initialization) pattern
/// create() acquires a git worktree and branch and stores it in the struct
/// drop removes that worktree and branch when the struct goes out of scope
/// doesnt have base field bc not needed when cleanup is called
pub struct WorktreeGuard {
    repo: PathBuf,
    worktree_path: PathBuf,
    branch: String,
}

impl WorktreeGuard {
    /// Add a worktree of `repo` at `worktree_path`, checked out to a new `branch` that
    /// starts at `base` (a commit such as a SHA or `"HEAD"`).
    /// Starting every agent from the same `base` is what makes the race fair.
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
        // Register for emergency cleanup: if a signal (Ctrl-C) kills the
        // process before this guard's Drop runs, the handler still removes it.
        crate::cleanup::register_worktree(repo, worktree_path, branch);

        // Return owned copies so the guard doesn't depend on the caller's
        // PathBufs/Strings still being alive. Borrows in the struct would tie
        // the guard's lifetime to whoever created it.
        Ok(Self {
            repo: repo.to_path_buf(),
            worktree_path: worktree_path.to_path_buf(),
            branch: branch.to_string(),
        })
    }

    /// this returns a reference to the worktree_path
    /// bc we want to return a reference to the worktree_path
    /// so the caller can use it to access the worktree_path
    /// since the fields in the struct are private
    pub fn path(&self) -> &Path {
        &self.worktree_path
    }
}

impl Drop for WorktreeGuard {
    fn drop(&mut self) {
        // `Drop` is synchronous and can't `.await` or return an error, so we use
        // the blocking std::process here and only log on failure. The Tokio
        // `Command` can't be awaited from inside `drop`.
        cleanup(&self.repo, &self.worktree_path, &self.branch);
        // cleanup() talks to git: removes the directory + branch (git's real
        // worktree). unregister_worktree() only clears agon's in memory
        // Ctrl-C list (cleanup.rs) so reap_all() won't retry an already gone
        // worktree. prune() at race startup is separate, it fixes git's own
        // stale bookkeeping, not agon's list.
        crate::cleanup::unregister_worktree(&self.worktree_path);
    }
}

/// Best effort removal of a worktree and its branch.
/// Used by `Drop` and to sweep leftovers from a previous crashed run. Errors are
/// deliberately ignored: if the worktree is already gone there's nothing to do.
pub fn cleanup(repo: &Path, worktree_path: &Path, branch: &str) {
    // Output is silenced because "nothing to remove" is a normal outcome (e.g.
    // sweeping before the very first run), and we don't want that noise.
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

/// Capture the repo's current commit, so every agent starts from identical state.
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

/// Reap stale worktree bookkeeping (entries whose directories were deleted out
/// from under git). Cheap to run at startup to recover from a crashed run.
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
    /// Added + removed lines across all files, answer how invasive was this
    /// number the judge uses as a tie breaker.
    pub changed_lines: u64,
    /// The full patch (`git diff` text). This is the actual product of a race:
    /// the winner's patch is what the user applies to their real checkout.
    pub patch: String,
}

/// Measure everything the agent did in `workdir` since `base`.
/// We `git add -A` first: brand-new files an agent created are invisible to
/// `git diff` until they're tracked, and "the fix was a new file" is common.
/// Staging inside a throwaway worktree is harmless, the branch dies with it.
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

    // --numstat prints "added<TAB>removed<TAB>path" per file
    // machine-readable, unlike the human-oriented --stat.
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

/// The repo's worktrees, one per line (`git worktree list`). Used for the demo
/// and tests.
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
        } // guard dropped here -> its Drop removes the worktree + branch

        assert!(!wt.exists(), "worktree directory should be gone after drop");
        Ok(())
    }
}
