//! TDD-oracle mode: for greenfield tasks with no tests, one agent writes the
//! acceptance tests FIRST, then everyone races to pass them. This keeps agon's
//! deterministic test judge even when there's nothing to test yet ("build me X"
//! becomes "make these tests pass").

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::process::Command;

use crate::agent::{self, AgentSpec, AttemptOutcome};
use crate::judge;
use crate::worktree::{self, WorktreeGuard};

/// Per-process counter so two concurrent TDD authors never claim the same
/// worktree path/branch. pid alone collides when two run in one process
/// (parallel `cargo test` proves it) — the same lesson as race's RUN_SEQ.
static AUTHOR_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The product of authoring tests: a base commit (HEAD + tests) the race runs
/// from, plus the tests' own patch (needed so the final apply includes them).
#[derive(Debug)]
pub struct TestScaffold {
    /// Commit sha of HEAD-plus-tests; race worktrees branch from this.
    pub tests_base: String,
    /// The generated tests as a patch against the original HEAD.
    pub tests_patch: String,
    /// How many lines of tests were written (for the progress message).
    pub tests_lines: u64,
}

/// Have `author` write failing acceptance tests for `task`, commit them, and
/// return the scaffold. The agent is told to write ONLY tests (no
/// implementation), so the race has real work to do.
pub async fn author_tests(
    repo: &Path,
    author: &AgentSpec,
    task: &str,
    test_cmd: &str,
    timeout: Duration,
) -> Result<TestScaffold> {
    let head = worktree::head_sha(repo).await?;
    let seq = AUTHOR_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let run_id = format!("{}-{seq}-tddauthor", std::process::id());
    let wt_path = runs_path(&run_id)?;
    let branch = format!("agon/tdd-author-{}-{seq}", std::process::id());
    worktree::cleanup(repo, &wt_path, &branch);
    let guard = WorktreeGuard::create(repo, &wt_path, &branch, &head).await?;

    let prompt = agent::styled_task(&format!(
        "Write ACCEPTANCE TESTS ONLY for this task — do NOT implement it. The tests \
         must FAIL now (the feature doesn't exist yet) and pass once it's built. Use \
         the project's existing test framework and layout so `{test_cmd}` runs them.\n\n\
         TASK:\n{task}"
    ));
    let attempt = agent::run(author, &prompt, guard.path(), timeout).await;
    if !matches!(attempt.outcome, AttemptOutcome::Completed) {
        anyhow::bail!(
            "the test author did not complete ({:?}): {}",
            attempt.outcome,
            attempt.output_tail
        );
    }

    // Capture the tests (diff_stats also stages them), then commit inside the
    // worktree so the resulting commit can serve as the race's base.
    let diff = worktree::diff_stats(guard.path(), &head).await?;
    anyhow::ensure!(!diff.patch.is_empty(), "the test author wrote no files");
    let commit = Command::new("git")
        .current_dir(guard.path())
        .args([
            "-c",
            "user.email=agon@local",
            "-c",
            "user.name=agon",
            "commit",
            "-q",
            "-m",
            "agon: acceptance tests",
        ])
        .output()
        .await
        .context("failed to spawn `git commit` for acceptance tests")?;
    anyhow::ensure!(
        commit.status.success(),
        "committing acceptance tests failed: {}",
        String::from_utf8_lossy(&commit.stderr).trim()
    );
    // The worktree's HEAD is now the tests commit; it lives in the shared object
    // store, so race worktrees can branch from it even after this guard drops.
    let tests_base = worktree::head_sha(guard.path()).await?;

    // The tests MUST fail against unmodified HEAD — the feature doesn't exist
    // yet. A suite that's already green here verified nothing (the author wrote
    // trivial or misdirected tests), which would make the race a walkover and
    // "apply" write unearned code. Reject it now rather than mint a false GREEN.
    let baseline = judge::run_tests(test_cmd, guard.path(), timeout).await?;
    anyhow::ensure!(
        !baseline.exit_ok,
        "the authored tests already PASS on the untouched code — they don't test the \
         new feature (nothing for the race to build). Rephrase the task or let the \
         author target the missing behavior.\n\n{}",
        baseline.tail
    );

    Ok(TestScaffold {
        tests_base,
        tests_patch: diff.patch,
        tests_lines: diff.changed_lines,
    })
}

fn runs_path(id: &str) -> Result<PathBuf> {
    let home = std::env::var("HOME").context("HOME is not set")?;
    let runs = PathBuf::from(home).join(".agon/runs");
    std::fs::create_dir_all(&runs).ok();
    Ok(runs.join(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn git(dir: &Path, args: &[&str]) -> Result<()> {
        let s = Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .await?;
        anyhow::ensure!(s.success(), "git {args:?} failed");
        Ok(())
    }

    #[tokio::test]
    async fn author_writes_tests_and_makes_a_usable_base() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("proj");
        std::fs::create_dir(&repo)?;
        std::fs::write(repo.join("readme.txt"), "hi\n")?;
        git(&repo, &["init", "-q", "-b", "main"]).await?;
        git(&repo, &["add", "-A"]).await?;
        git(
            &repo,
            &[
                "-c",
                "user.email=t@a.dev",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "-m",
                "i",
            ],
        )
        .await?;

        // A scripted "author" that writes an acceptance test which FAILS on the
        // untouched code (the feature file doesn't exist yet) — exactly what a
        // real TDD author must produce.
        let author = AgentSpec::Custom {
            name: "author".into(),
            command: "printf 'test -f feature.txt\\n' > acceptance_test.sh; true".into(),
        };
        let scaffold = author_tests(
            &repo,
            &author,
            "build X",
            "sh acceptance_test.sh",
            Duration::from_secs(20),
        )
        .await?;

        assert!(scaffold.tests_patch.contains("acceptance_test.sh"));
        assert!(scaffold.tests_lines >= 1);
        // The tests_base commit exists and differs from the original HEAD.
        let head = worktree::head_sha(&repo).await?;
        assert_ne!(scaffold.tests_base, head, "tests_base is a new commit");
        // A worktree can branch from tests_base and sees the test file.
        let wt = tmp.path().join("check");
        let branch = "agon/tdd-check";
        let guard = WorktreeGuard::create(&repo, &wt, branch, &scaffold.tests_base).await?;
        assert!(guard.path().join("acceptance_test.sh").exists());
        Ok(())
    }

    #[tokio::test]
    async fn rejects_tests_that_already_pass_on_the_base() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("proj");
        std::fs::create_dir(&repo)?;
        std::fs::write(repo.join("readme.txt"), "hi\n")?;
        git(&repo, &["init", "-q", "-b", "main"]).await?;
        git(&repo, &["add", "-A"]).await?;
        git(
            &repo,
            &[
                "-c",
                "user.email=t@a.dev",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "-m",
                "i",
            ],
        )
        .await?;

        // An author that writes a trivially-passing test — verifies nothing.
        let author = AgentSpec::Custom {
            name: "author".into(),
            command: "printf 'true\\n' > acceptance_test.sh; true".into(),
        };
        let err = author_tests(
            &repo,
            &author,
            "build X",
            "sh acceptance_test.sh",
            Duration::from_secs(20),
        )
        .await
        .expect_err("tests that pass on the base must be rejected");
        assert!(err.to_string().contains("already PASS"));
        Ok(())
    }
}
