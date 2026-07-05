use agon_core::worktree::{self, WorktreeGuard};
use anyhow::{Context, Result};
use std::path::PathBuf;

/// Phase 1 demo: give N "agents" their own isolated worktree of the current
/// repo, prove they exist side by side, then let RAII clean them all up.
#[tokio::main]
async fn main() -> Result<()> {
    const N: usize = 3;

    // The repo to race in — here, the agon repo itself (run from its root).
    let repo = std::env::current_dir().context("cannot read the current directory")?;

    // Pin the commit every agent starts from, so the race is fair.
    let base = worktree::head_sha(&repo).await?;
    println!("base commit: {base}\n");

    // Worktrees live under ~/.agon/runs (outside the repo, so they're gitignored).
    let home = std::env::var("HOME").context("HOME is not set")?;
    let runs = PathBuf::from(home).join(".agon/runs");

    // Sweep anything a previous crashed run left behind, then start clean.
    for i in 0..N {
        worktree::cleanup(
            &repo,
            &runs.join(format!("agent-{i}")),
            &format!("agon/demo/agent-{i}"),
        );
    }
    worktree::prune(&repo).await?;
    std::fs::create_dir_all(&runs).context("could not create the runs directory")?;

    {
        let mut agents = Vec::new();
        for i in 0..N {
            let path = runs.join(format!("agent-{i}"));
            let branch = format!("agon/demo/agent-{i}");
            let guard = WorktreeGuard::create(&repo, &path, &branch, &base).await?;
            println!("agent {i}: {}", guard.path().display());
            agents.push(guard);
        }

        println!("\n--- git worktree list (agents are alive) ---");
        println!("{}", worktree::list(&repo).await?);

        // `agents` goes out of scope here, so each WorktreeGuard's Drop runs and
        // removes its worktree + branch. We never call cleanup by hand.
    }

    println!("\n--- git worktree list (after the agents were dropped) ---");
    println!("{}", worktree::list(&repo).await?);

    Ok(())
}
