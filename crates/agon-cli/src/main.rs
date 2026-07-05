//! agon — race AI coding agents on one task; the repo's tests pick the winner.
//!
//! This binary is deliberately thin: parse args, call `agon-core`, print what
//! comes back over the events channel. All real logic lives in the library so
//! a TUI (Phase 6) can replace this file without touching the engine.

mod config;
mod history;
mod tui;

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
    ///
    /// Every knob is optional: unset flags fall through to the repo's
    /// .agon.toml, then ~/.config/agon/agon.toml, then built-in defaults
    /// (agents = claude + local qwen, test_cmd = cargo test).
    Race {
        /// The task, in plain English (quote it).
        task: String,
        /// Repo to race in (defaults to the current directory).
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Comma-separated agents: claude | codex | ollama:<model> |
        /// custom:<name>=<shell command>.
        #[arg(long)]
        agents: Option<String>,
        /// Shell command the judge runs in each worktree.
        #[arg(long)]
        test_cmd: Option<String>,
        /// Optional lint command (e.g. "cargo clippy"); warning count becomes
        /// a judging tier (cleaner code ranks higher).
        #[arg(long)]
        lint_cmd: Option<String>,
        /// Per-agent time budget in seconds.
        #[arg(long)]
        timeout_secs: Option<u64>,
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
        #[arg(long)]
        rounds: Option<u32>,
        /// Print the final result as JSON on stdout (progress goes to stderr).
        /// This is how scripts and the /agon Claude Code skill consume agon.
        #[arg(long)]
        json: bool,
        /// Full-screen cockpit: watch the race live, then scroll contenders,
        /// read their diffs, and apply whichever one YOU pick.
        #[arg(long, conflicts_with = "json")]
        tui: bool,
    },
    /// Detect this repo's test/lint commands and write a starter .agon.toml.
    Init {
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Overwrite an existing .agon.toml.
        #[arg(long)]
        force: bool,
    },
    /// Skill ratings across every race you've run — who actually wins on
    /// YOUR code. (Elo v1; OpenSkill port is Ahmad's Phase-5 exercise.)
    Leaderboard,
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
            lint_cmd,
            timeout_secs,
            save_patch,
            apply,
            rounds,
            json,
            tui,
        } => {
            let repo = repo.canonicalize().context("repo path does not exist")?;
            // Layered settings: flags > .agon.toml > global config > defaults.
            let r = config::resolve(&repo, agents, test_cmd, lint_cmd, timeout_secs, rounds);
            let agents = r
                .agents
                .split(',')
                .map(|s| AgentSpec::parse(s.trim()))
                .collect::<Result<Vec<_>>>()?;
            let cfg = RaceConfig {
                task: task.clone(),
                agents,
                test_cmd: r.test_cmd,
                lint_cmd: r.lint_cmd,
                baseline: true,
                agent_timeout: Duration::from_secs(r.timeout_secs),
                test_timeout: Duration::from_secs(r.timeout_secs),
            };

            // The cockpit path: full-screen live view + interactive review.
            // History/ratings still get recorded from whatever it returns.
            if tui {
                if let Some(res) = tui::run(&repo, cfg, r.rounds).await? {
                    if let Err(err) = history::append(&repo, &task, res.rounds_run, &res.outcome) {
                        eprintln!("(history not recorded: {err:#})");
                    }
                    if let Err(err) = record_ratings(&res.outcome) {
                        eprintln!("(ratings not updated: {err:#})");
                    }
                    if let Some(agent) = res.applied_agent {
                        println!("applied {agent}'s patch to {}", repo.display());
                    }
                }
                return Ok(());
            }

            // Single round and multi-round return different outcome types, but
            // both stream the same events and end in one RaceOutcome to report:
            // the best round's. (For rounds=1, that IS the only round.)
            let (best_outcome, rounds_run, stop_reason) = if r.rounds <= 1 {
                (race_with_live_output(&repo, cfg, json).await?, 1, None)
            } else {
                let (o, n, why) = evolve_with_live_output(&repo, cfg, r.rounds, json).await?;
                (o, n, Some(why))
            };

            // Bookkeeping never fails a race: history + ratings are best-effort.
            if let Err(err) = history::append(&repo, &task, rounds_run, &best_outcome) {
                eprintln!("(history not recorded: {err:#})");
            }
            if let Err(err) = record_ratings(&best_outcome) {
                eprintln!("(ratings not updated: {err:#})");
            }

            if json {
                #[derive(serde::Serialize)]
                struct JsonReport<'a> {
                    task: &'a str,
                    rounds_run: usize,
                    stop_reason: &'a Option<agon_core::evolve::StopReason>,
                    outcome: &'a RaceOutcome,
                }
                println!(
                    "{}",
                    serde_json::to_string_pretty(&JsonReport {
                        task: &task,
                        rounds_run,
                        stop_reason: &stop_reason,
                        outcome: &best_outcome,
                    })?
                );
            } else {
                let patch_file = report(&best_outcome, save_patch.as_deref())?;
                if apply || r.auto_apply_green {
                    apply_winner(&best_outcome, patch_file.as_deref(), &repo)?;
                }
            }
        }
        Cmd::Init { repo, force } => {
            let repo = repo.canonicalize().context("repo path does not exist")?;
            let path = config::init_repo(&repo, force)?;
            let (test_cmd, _, what) = config::detect(&repo);
            println!(
                "detected: {what}\nwrote {} (test_cmd = {test_cmd:?})",
                path.display()
            );
        }
        Cmd::Leaderboard => {
            let store = agon_core::ratings::Store::load(&ratings_path()?)?;
            if store.agents.is_empty() {
                println!("no rated races yet — run `agon race` a few times first");
            } else {
                println!(
                    "{:<4}{:<28}{:>8}  {:>6}  {:>5}",
                    "#", "agent", "rating", "races", "wins"
                );
                for (i, (name, r)) in store.leaderboard().iter().enumerate() {
                    println!(
                        "{:<4}{:<28}{:>8.0}  {:>6}  {:>5}",
                        i + 1,
                        name,
                        r.rating,
                        r.races,
                        r.wins
                    );
                }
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
async fn race_with_live_output(
    repo: &std::path::Path,
    cfg: RaceConfig,
    quiet: bool,
) -> Result<RaceOutcome> {
    if !quiet {
        println!(
            "racing {} agent(s) · task: {:?}\n",
            cfg.agents.len(),
            cfg.task
        );
    }
    let (tx, mut rx) = mpsc::channel::<RaceEvent>(64);
    let repo = repo.to_path_buf();
    let race_task = tokio::spawn(async move { race::run_race(&repo, cfg, tx).await });

    // This loop ends when the race finishes, because run_race drops every
    // sender clone at that point and `recv()` then returns None. No flags,
    // no "done" message — channel closure IS the completion signal.
    while let Some(event) = rx.recv().await {
        print_event(event, quiet);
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
    quiet: bool,
) -> Result<(RaceOutcome, usize, agon_core::evolve::StopReason)> {
    use agon_core::evolve::{self, EvolveConfig};

    if !quiet {
        println!(
            "evolving over up to {max_rounds} round(s) · {} agent(s) · task: {:?}\n",
            race.agents.len(),
            race.task
        );
    }
    let cfg = EvolveConfig {
        race,
        max_rounds,
        stop_on_plateau: true,
    };
    let (tx, mut rx) = mpsc::channel::<RaceEvent>(256);
    let repo = repo.to_path_buf();
    let evolve_task = tokio::spawn(async move { evolve::run_generations(&repo, cfg, tx).await });

    while let Some(event) = rx.recv().await {
        print_event(event, quiet);
    }

    let mut outcome = evolve_task.await.context("evolve task panicked")??;
    if !quiet {
        println!(
            "\nloop stopped: {:?} · {} round(s) · best came from round {}",
            outcome.reason,
            outcome.rounds.len(),
            outcome.best_round + 1
        );
    }
    let rounds_run = outcome.rounds.len();
    let reason = outcome.reason.clone();
    // Move the best round's outcome out (swap_remove is O(1) and we're done
    // with the rest — a small ownership trick worth reading).
    Ok((
        outcome.rounds.swap_remove(outcome.best_round),
        rounds_run,
        reason,
    ))
}

/// Feed this race's podium into the persistent Elo store (~/.agon/ratings.json).
fn record_ratings(outcome: &RaceOutcome) -> Result<()> {
    // A one-agent race isn't a competition — nothing to rate.
    if outcome.verdicts.len() < 2 {
        return Ok(());
    }
    let path = ratings_path()?;
    let mut store = agon_core::ratings::Store::load(&path)?;
    let ranked: Vec<&str> = outcome.verdicts.iter().map(|v| v.agent.as_str()).collect();
    store.update_from_ranking(&ranked);
    store.save(&path)
}

fn ratings_path() -> Result<PathBuf> {
    let home = std::env::var("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".agon/ratings.json"))
}

/// One progress line per engine event — the plain-text face of the seam the
/// TUI also consumes. In quiet (--json) mode progress goes to stderr, keeping
/// stdout pure JSON for whatever script is consuming it.
fn print_event(event: RaceEvent, quiet: bool) {
    let line = match event {
        RaceEvent::BaselineChecked { summary } => format!("⚑ {summary}"),
        RaceEvent::Started { agent } => format!("▶ {agent}: started"),
        RaceEvent::AgentFinished { agent, summary } => format!("■ {agent}: {summary}"),
        RaceEvent::Judged { agent, summary } => format!("⚖ {agent}: {summary}"),
        RaceEvent::RoundStarted { round, of } => format!("\n── ROUND {round}/{of} ──"),
        RaceEvent::RoundEnded { round, best } => format!("── round {round} best: {best} ──"),
    };
    if quiet {
        eprintln!("{line}");
    } else {
        println!("{line}");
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
    let outcome = race_with_live_output(&repo, cfg, false).await?;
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
