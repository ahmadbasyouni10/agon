//! agon — race AI coding agents on one task; the repo's tests pick the winner.
//!
//! This binary is deliberately thin: parse args, call `agon-core`, print what
//! comes back over the events channel. All real logic lives in the library so
//! a TUI (Phase 6) can replace this file without touching the engine.

use std::path::PathBuf;
use std::time::Duration;

use agon_core::agent::AgentSpec;
use agon_core::race::{self, RaceConfig, RaceEvent, RaceOutcome};
use agon_core::worktree::{self, WorktreeGuard};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tokio::sync::mpsc;

#[derive(Parser)]
#[command(
    name = "agon",
    about = "Race AI coding agents on one task; the repo's real tests pick the winner.",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Race agents on a real repo and print ranked verdicts.
    Race {
        /// The task, in plain English (quote it).
        task: String,
        /// Repo to race in (defaults to the current directory).
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Comma-separated agents: claude | codex | ollama:<model> |
        /// custom:<name>=<shell command>. Default races your strongest agent
        /// against the free local one, so every run doubles as leaderboard data.
        #[arg(
            long,
            default_value = "claude,ollama:qwen3.5:9b",
            value_delimiter = ','
        )]
        agents: Vec<String>,
        /// Shell command the judge runs in each worktree.
        #[arg(long, default_value = "cargo test")]
        test_cmd: String,
        /// Per-agent time budget in seconds.
        #[arg(long, default_value_t = 300)]
        timeout_secs: u64,
        /// Where to save the winning patch.
        #[arg(long)]
        save_patch: Option<PathBuf>,
        /// Apply the winning patch to the repo automatically — but only if its
        /// tests are GREEN. A red winner is never auto-applied.
        #[arg(long)]
        apply: bool,
        /// Evolutionary rounds: after a red round, the next generation gets
        /// the best diff so far + the failing test output and must beat it.
        /// Stops early on green or after 2 rounds without progress. 1 = a
        /// plain single race.
        #[arg(long, default_value_t = 1)]
        rounds: u32,
    },
    /// Zero-setup proof the whole machine works: builds a throwaway repo with
    /// a failing check and races three scripted agents on it.
    DemoRace,
    /// The Phase-1 worktree demo: create 3 isolated worktrees, list them,
    /// watch RAII clean them up.
    DemoWorktrees,
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Cmd::Race {
            task,
            repo,
            agents,
            test_cmd,
            timeout_secs,
            save_patch,
            apply,
            rounds,
        } => {
            let agents = agents
                .iter()
                .map(|s| AgentSpec::parse(s))
                .collect::<Result<Vec<_>>>()?;
            let repo = repo.canonicalize().context("repo path does not exist")?;
            let cfg = RaceConfig {
                task,
                agents,
                test_cmd,
                lint_cmd: None,
                baseline: true,
                agent_timeout: Duration::from_secs(timeout_secs),
                test_timeout: Duration::from_secs(timeout_secs),
            };
            // Single round and multi-round return different outcome types, but
            // both stream the same events and end in one RaceOutcome to report:
            // the best round's. (For rounds=1, that IS the only round.)
            let best_outcome = if rounds <= 1 {
                race_with_live_output(&repo, cfg).await?
            } else {
                evolve_with_live_output(&repo, cfg, rounds).await?
            };
            let patch_file = report(&best_outcome, save_patch.as_deref())?;
            if apply {
                apply_winner(&best_outcome, patch_file.as_deref(), &repo)?;
            }
        }
        Cmd::DemoRace => demo_race().await?,
        Cmd::DemoWorktrees => demo_worktrees().await?,
    }
    Ok(())
}

/// Run a race while printing progress lines as they arrive.
///
/// The engine sends `RaceEvent`s into a channel; we consume them here. Note
/// the shape: the race runs as its own spawned task while THIS task sits on
/// the receiver — two halves of the engine↔UI seam.
async fn race_with_live_output(repo: &std::path::Path, cfg: RaceConfig) -> Result<RaceOutcome> {
    println!(
        "racing {} agent(s) · task: {:?}\n",
        cfg.agents.len(),
        cfg.task
    );
    let (tx, mut rx) = mpsc::channel::<RaceEvent>(64);
    let repo = repo.to_path_buf();
    let race_task = tokio::spawn(async move { race::run_race(&repo, cfg, tx).await });

    // This loop ends when the race finishes, because run_race drops every
    // sender clone at that point and `recv()` then returns None. No flags,
    // no "done" message — channel closure IS the completion signal.
    while let Some(event) = rx.recv().await {
        print_event(event);
    }

    race_task.await.context("race task panicked")?
}

/// Multi-round variant: same live event printing, then hand back the BEST
/// round's outcome (which may not be the last — evolution can regress, and
/// we never forget a better ancestor).
async fn evolve_with_live_output(
    repo: &std::path::Path,
    race: RaceConfig,
    max_rounds: u32,
) -> Result<RaceOutcome> {
    use agon_core::evolve::{self, EvolveConfig};

    println!(
        "evolving over up to {max_rounds} round(s) · {} agent(s) · task: {:?}\n",
        race.agents.len(),
        race.task
    );
    let cfg = EvolveConfig {
        race,
        max_rounds,
        stop_on_plateau: true,
    };
    let (tx, mut rx) = mpsc::channel::<RaceEvent>(256);
    let repo = repo.to_path_buf();
    let evolve_task = tokio::spawn(async move { evolve::run_generations(&repo, cfg, tx).await });

    while let Some(event) = rx.recv().await {
        print_event(event);
    }

    let mut outcome = evolve_task.await.context("evolve task panicked")??;
    println!(
        "\nloop stopped: {:?} · {} round(s) · best came from round {}",
        outcome.reason,
        outcome.rounds.len(),
        outcome.best_round + 1
    );
    // Move the best round's outcome out (swap_remove is O(1) and we're done
    // with the rest — a small ownership trick worth reading).
    Ok(outcome.rounds.swap_remove(outcome.best_round))
}

/// One progress line per engine event — the plain-text face of the seam the
/// TUI also consumes.
fn print_event(event: RaceEvent) {
    match event {
        RaceEvent::BaselineChecked { summary } => println!("⚑ {summary}"),
        RaceEvent::Started { agent } => println!("▶ {agent}: started"),
        RaceEvent::AgentFinished { agent, summary } => println!("■ {agent}: {summary}"),
        RaceEvent::Judged { agent, summary } => println!("⚖ {agent}: {summary}"),
        RaceEvent::RoundStarted { round, of } => println!("\n── ROUND {round}/{of} ──"),
        RaceEvent::RoundEnded { round, best } => println!("── round {round} best: {best} ──"),
    }
}

/// Print the podium and save the winning patch. Returns the path the patch
/// was written to (None if the winner had no diff), so `--apply` operates on
/// the exact file we just wrote — never a stale one.
fn report(outcome: &RaceOutcome, save_patch: Option<&std::path::Path>) -> Result<Option<PathBuf>> {
    println!(
        "\n=== VERDICT (base {}) ===",
        &outcome.base[..12.min(outcome.base.len())]
    );
    for (i, v) in outcome.verdicts.iter().enumerate() {
        let medal = match i {
            0 => "🥇",
            1 => "🥈",
            2 => "🥉",
            _ => "  ",
        };
        println!("{medal} {} — {}", v.agent, v.explanation);
    }

    let Some(winner) = outcome.winner() else {
        return Ok(None);
    };
    if winner.patch.is_empty() {
        println!("\nwinner produced no diff — nothing to apply");
        return Ok(None);
    }

    let path = save_patch
        .map(|p| p.to_path_buf())
        .unwrap_or_else(default_patch_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    std::fs::write(&path, &winner.patch)
        .with_context(|| format!("could not save patch to {}", path.display()))?;
    println!(
        "\nwinning patch ({} lines changed) saved to {}\napply it with:  git apply {}",
        winner.score.diff_lines,
        path.display(),
        path.display()
    );
    Ok(Some(path))
}

/// `--apply`: put the winning patch straight into the user's repo — with the
/// one non-negotiable guard that a RED winner is never applied. "Winner" only
/// means "best of this field"; it can still be a failure.
fn apply_winner(
    outcome: &RaceOutcome,
    patch_file: Option<&std::path::Path>,
    repo: &std::path::Path,
) -> Result<()> {
    let (Some(winner), Some(patch_file)) = (outcome.winner(), patch_file) else {
        return Ok(());
    };
    if !winner.score.green {
        println!("--apply skipped: the winner's tests are RED — review the patch manually");
        return Ok(());
    }
    let status = std::process::Command::new("git")
        .current_dir(repo)
        .arg("apply")
        .arg(patch_file)
        .status()
        .context("could not run git apply")?;
    anyhow::ensure!(
        status.success(),
        "git apply failed — has the repo changed since the race started?"
    );
    println!("applied {} to {}", patch_file.display(), repo.display());
    Ok(())
}

fn default_patch_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".agon/last-winner.patch")
}

/// Self-contained demo: fixture repo + three scripted agents. Zero setup, no
/// AI calls, finishes in seconds — run this first when you come back to the
/// project and want to SEE the machine work end to end.
async fn demo_race() -> Result<()> {
    use tokio::process::Command;

    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("demo-project");
    std::fs::create_dir(&repo)?;

    // The "project": a wrong greeting + a shell test that demands the right one.
    std::fs::write(repo.join("greeting.txt"), "goodbye\n")?;
    std::fs::write(
        repo.join("check.sh"),
        "grep -q '^hello agon$' greeting.txt && echo PASS || { echo FAIL; exit 1; }\n",
    )?;
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec!["add", "-A"],
        vec![
            "-c",
            "user.email=demo@agon.dev",
            "-c",
            "user.name=demo",
            "commit",
            "-q",
            "-m",
            "demo fixture",
        ],
    ] {
        let status = Command::new("git")
            .current_dir(&repo)
            .args(&args)
            .status()
            .await?;
        anyhow::ensure!(status.success(), "git {args:?} failed");
    }

    println!("demo project: greeting.txt says 'goodbye', check.sh wants 'hello agon'\n");
    let cfg = RaceConfig {
        task: "make check.sh pass".into(),
        lint_cmd: None,
        baseline: true,
        agents: vec![
            AgentSpec::Custom {
                name: "surgical-sam".into(),
                command: "sleep 1; printf 'hello agon\\n' > greeting.txt; true".into(),
            },
            AgentSpec::Custom {
                name: "wrong-wanda".into(),
                command: "printf 'hola agon\\n' > greeting.txt; true".into(),
            },
            AgentSpec::Custom {
                name: "crashing-carl".into(),
                command: "echo 'segfault (pretend)'; exit 1".into(),
            },
        ],
        test_cmd: "sh check.sh".into(),
        agent_timeout: Duration::from_secs(30),
        test_timeout: Duration::from_secs(30),
    };
    let outcome = race_with_live_output(&repo, cfg).await?;
    report(&outcome, None)?;
    println!("\n(that patch came from a real git worktree that has already cleaned itself up)");
    Ok(())
}

/// The original Phase-1 demo, kept because it isolates ONE concept: worktree
/// lifecycle + RAII cleanup, nothing else.
async fn demo_worktrees() -> Result<()> {
    const N: usize = 3;
    let repo = std::env::current_dir().context("cannot read the current directory")?;
    let base = worktree::head_sha(&repo).await?;
    println!("base commit: {base}\n");

    let home = std::env::var("HOME").context("HOME is not set")?;
    let runs = PathBuf::from(home).join(".agon/runs");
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
    } // guards drop here → each Drop removes its worktree + branch

    println!("\n--- git worktree list (after the agents were dropped) ---");
    println!("{}", worktree::list(&repo).await?);
    Ok(())
}
