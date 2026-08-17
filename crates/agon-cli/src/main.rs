//! Race AI coding agents on one task; the repo's tests pick the winner.
//!
//! Thin binary: parse args, call `agon-core`, print events. Real logic lives
//! in the library so a TUI can replace this file without touching the engine.

mod config;
mod history;
mod mcp;
mod tui;

/// ANSI color for plain (non-TUI) output. Respects `NO_COLOR` and only
/// paints when stdout is a terminal, so pipes and `--json` stay clean.
mod paint {
    use std::io::IsTerminal;
    use std::sync::OnceLock;

    fn on() -> bool {
        static O: OnceLock<bool> = OnceLock::new();
        *O.get_or_init(|| std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal())
    }
    fn wrap(s: &str, code: &str) -> String {
        if on() {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    pub fn green(s: &str) -> String {
        wrap(s, "32")
    }
    pub fn red(s: &str) -> String {
        wrap(s, "31")
    }
    pub fn gold(s: &str) -> String {
        wrap(s, "1;33")
    }
    pub fn bold(s: &str) -> String {
        wrap(s, "1")
    }
    pub fn dim(s: &str) -> String {
        wrap(s, "2")
    }
}

use std::path::PathBuf;
use std::time::Duration;

use agon_core::agent::{self, AgentSpec, Contender};
use agon_core::race::{self, RaceConfig, RaceEvent, RaceOutcome};
use agon_core::rubric::Rubric;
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
        /// Comma-separated agents: claude | claude:<model> | codex | codex:<model>
        /// | ollama:<model> | a [providers.<name>] in .agon.toml | custom:<name>=<cmd>.
        /// Persona: claude@surgical or claude:sonnet@bold.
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
        /// Separate time budget for the test command (defaults to --timeout-secs).
        /// Useful when a cold `cargo test` build far outlasts the agent's edit.
        #[arg(long)]
        test_timeout_secs: Option<u64>,
        /// Where to save the winning patch.
        #[arg(long)]
        save_patch: Option<PathBuf>,
        /// Apply the winning patch to the repo automatically, but only if its
        /// tests are GREEN. A red winner is never auto-applied.
        #[arg(long)]
        apply: bool,
        /// Safer apply: commit the GREEN winner to a NEW branch (this name)
        /// instead of your working tree, which is left untouched. Uses a
        /// throwaway worktree, with a 3-way merge fallback.
        #[arg(long, value_name = "NAME")]
        branch: Option<String>,
        /// After --branch, open a pull request with `gh` (best-effort).
        #[arg(long, requires = "branch")]
        pr: bool,
        /// Dollar ceiling for the whole run. Enables cost capture (claude runs
        /// with JSON output) and stops the round loop once cumulative spend
        /// reaches it. Only claude cost is metered; local models are free.
        #[arg(long, value_name = "USD")]
        budget: Option<f64>,
        /// Evolutionary rounds: after a red round, the next generation gets
        /// the best diff so far + the failing test output and must beat it.
        /// Stops early on green or after 2 rounds without progress. 1 = a
        /// plain single race.
        #[arg(long)]
        rounds: Option<u32>,
        /// Print the final result as JSON on stdout (progress goes to stderr).
        #[arg(long)]
        json: bool,
        /// After the race, have a synthesizer agent merge the best ideas from
        /// every attempt into one patch. Kept only if it beats the winner.
        #[arg(long)]
        synthesize: bool,
        /// Full-screen live view: watch the race, then scroll contenders,
        /// read their diffs, and apply whichever one you pick. Apply/save are
        /// interactive here, so they can't be combined with --apply/--save-patch.
        #[arg(long, conflicts_with_all = ["json", "apply", "save_patch"])]
        tui: bool,
        /// Break full quality ties with an LLM rubric (never overrides tests).
        /// `off` (default), `claude`, or `ollama:<model>`. Never a paid API.
        #[arg(long)]
        rubric: Option<String>,
    },
    /// Zero-config: find what's failing in this repo and race agents to fix it.
    ///
    /// No task string to write. agon runs your test command, captures the
    /// failure, and hands the agents "make these pass" plus the exact error.
    /// Add an optional hint for extra context.
    Fix {
        /// Optional extra context (e.g. "the timezone handling is off").
        hint: Option<String>,
        /// Repo to fix in (defaults to the current directory).
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Comma-separated agents (defaults to your configured/claude+qwen).
        #[arg(long)]
        agents: Option<String>,
        /// Test command (defaults to config or auto-detected).
        #[arg(long)]
        test_cmd: Option<String>,
        /// Evolutionary rounds (fix defaults to 2, one extra iteration if needed).
        #[arg(long)]
        rounds: Option<u32>,
        /// Apply the winning patch if GREEN.
        #[arg(long)]
        apply: bool,
        /// Safer apply: commit the GREEN winner to a NEW branch (this name)
        /// instead of your working tree. Uses a throwaway worktree + 3-way fallback.
        #[arg(long, value_name = "NAME")]
        branch: Option<String>,
        /// After --branch, open a pull request with `gh` (best-effort).
        #[arg(long, requires = "branch")]
        pr: bool,
        /// Dollar ceiling for the run (enables cost capture; stops the loop when
        /// reached). Only claude cost is metered; local models are free.
        #[arg(long, value_name = "USD")]
        budget: Option<f64>,
        /// Machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Greenfield: an agent writes acceptance tests first, then agents race to
    /// pass them. For "build me X" tasks that have no tests yet.
    Tdd {
        /// What to build, in plain English (quote it).
        task: String,
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Agents to race (defaults to your configured/claude+qwen).
        #[arg(long)]
        agents: Option<String>,
        /// Test command that will run the generated tests (config or detected).
        #[arg(long)]
        test_cmd: Option<String>,
        /// Agent that authors the tests (default: claude, else the first agent).
        #[arg(long)]
        author: Option<String>,
        /// Apply the tests + winning implementation if GREEN.
        #[arg(long)]
        apply: bool,
        /// Machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Red-team: agents compete to break your code by writing a failing test
    /// that exposes a bug or edge case.
    Verify {
        /// Optional focus (e.g. "the auth and input-validation paths").
        brief: Option<String>,
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Attacking agents (defaults to your configured/claude+qwen).
        #[arg(long)]
        agents: Option<String>,
        /// Test command that runs the (existing + attacker's) tests.
        #[arg(long)]
        test_cmd: Option<String>,
        /// Machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Detect this repo's test/lint commands and write a starter .agon.toml.
    Init {
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Overwrite an existing .agon.toml.
        #[arg(long)]
        force: bool,
    },
    /// Skill ratings for this repo: which model actually wins on your code.
    /// (Elo, scoped per repo.)
    Leaderboard {
        /// Which repo's board to show (defaults to the current directory).
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Show every repo's board, not just this one.
        #[arg(long)]
        all: bool,
        /// Wipe ratings for this repo (with --all, wipe every repo).
        #[arg(long)]
        reset: bool,
    },
    /// Benchmark your agents on a gauntlet of tasks and see which model wins
    /// on this repo. Reads one task per line from a file; updates the leaderboard.
    Bench {
        /// File of tasks, one per line (blank lines and #comments ignored).
        #[arg(long)]
        tasks: PathBuf,
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Agents to benchmark (defaults to your configured/claude+qwen).
        #[arg(long)]
        agents: Option<String>,
        /// Test command (config or auto-detected).
        #[arg(long)]
        test_cmd: Option<String>,
        /// Machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Sweep leftover worktrees and old saved patches (e.g. after a crash).
    Clean {
        /// Repo whose stale git worktree entries to prune (default: current).
        #[arg(long, default_value = ".")]
        repo: PathBuf,
    },
    /// Preflight check: is git/ollama/claude/codex available and this repo raceable?
    Doctor,
    /// Run as an MCP server over stdio: expose the agon commands (race, fix,
    /// tdd, verify, bench, leaderboard, doctor) as tools any MCP client can
    /// call. Point your client at `agon mcp`.
    Mcp,
    /// Print a shell completion script to stdout, e.g. `agon completions zsh`.
    Completions {
        /// bash | zsh | fish | powershell | elvish
        shell: clap_complete::Shell,
    },
    /// Print a man page (roff) to stdout: `agon man > agon.1`.
    Man,
    /// Builds a throwaway repo with a failing check and races three scripted
    /// agents on it. No setup, no AI calls.
    DemoRace,
    /// The worktree demo: create 3 isolated worktrees, list them,
    /// watch RAII clean them up.
    DemoWorktrees,
}

#[tokio::main]
async fn main() -> Result<()> {
    install_ctrlc_handler();
    match Cli::parse().command {
        Cmd::Race {
            task,
            repo,
            agents,
            test_cmd,
            lint_cmd,
            timeout_secs,
            test_timeout_secs,
            save_patch,
            apply,
            branch,
            pr,
            budget,
            rounds,
            json,
            synthesize,
            tui,
            rubric,
        } => {
            let repo = repo.canonicalize().context("repo path does not exist")?;
            enable_cost_capture_if_budgeted(budget);
            // flags > .agon.toml > global config > defaults
            let r = config::resolve(
                &repo,
                agents,
                test_cmd,
                lint_cmd,
                timeout_secs,
                rounds,
                rubric,
            )?;
            // Trailing comma / stray space shouldn't become "unknown agent ''".
            let agents = parse_contenders(&r.agents, &r.providers)?;
            anyhow::ensure!(!agents.is_empty(), "no agents specified");
            // Duplicate names collide in verdicts, ratings, and the TUI.
            ensure_unique_agent_names(&agents)?;
            // Skip missing tools so the default adapts to this machine.
            let agents = available_contenders(agents).await?;
            // agon races HEAD, so uncommitted changes are invisible.
            preflight_repo(&repo)?;
            let cfg = RaceConfig {
                task: task.clone(),
                agents,
                test_cmd: r.test_cmd,
                lint_cmd: r.lint_cmd,
                baseline: true,
                agent_timeout: Duration::from_secs(r.timeout_secs),
                test_timeout: Duration::from_secs(test_timeout_secs.unwrap_or(r.timeout_secs)),
                budget_usd: budget,
                rubric: r.rubric,
            };

            // Apply is interactive in the TUI; clap already rejects --apply
            // + --tui. Still warn if config apply="green-only" is set.
            if tui {
                if r.auto_apply_green {
                    eprintln!("(note: apply is interactive in --tui; config apply=\"green-only\" ignored)");
                }
                // Capture rateable names before the TUI consumes the config.
                let rateable = rateable_names(&cfg.agents);
                if let Some(res) = tui::run(&repo, cfg, r.rounds).await? {
                    if let Err(err) = history::append(&repo, &task, res.rounds_run, &res.outcome) {
                        eprintln!("(history not recorded: {err:#})");
                    }
                    if let Err(err) = record_ratings(&repo, &res.outcome, &rateable) {
                        eprintln!("(ratings not updated: {err:#})");
                    }
                    if let Some(agent) = res.applied_agent {
                        println!("applied {agent}'s patch to {}", repo.display());
                    }
                }
                return Ok(());
            }

            run_headless(
                &repo,
                cfg,
                HeadlessOpts {
                    task,
                    rounds: r.rounds,
                    json,
                    apply,
                    auto_apply_green: r.auto_apply_green,
                    apply_branch: branch,
                    open_pr: pr,
                    save_patch,
                    synthesize,
                    base: None,
                    prefix_patch: None,
                },
            )
            .await?;
        }
        Cmd::Fix {
            hint,
            repo,
            agents,
            test_cmd,
            rounds,
            apply,
            branch,
            pr,
            budget,
            json,
        } => {
            fix_command(
                hint, repo, agents, test_cmd, rounds, apply, branch, pr, budget, json,
            )
            .await?;
        }
        Cmd::Tdd {
            task,
            repo,
            agents,
            test_cmd,
            author,
            apply,
            json,
        } => {
            tdd_command(task, repo, agents, test_cmd, author, apply, json).await?;
        }
        Cmd::Verify {
            brief,
            repo,
            agents,
            test_cmd,
            json,
        } => {
            verify_command(brief, repo, agents, test_cmd, json).await?;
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
        Cmd::Leaderboard { repo, all, reset } => {
            let path = ratings_path()?;
            let mut store = agon_core::ratings::Store::load(&path)?;
            let repo_key = repo_key(&repo);
            if reset {
                // Persist first, then report. reset*() only mutates memory, so
                // announcing before save() would lie if the write failed.
                if all {
                    store.reset_all();
                    store.save(&path)?;
                    println!("cleared every repo's leaderboard");
                } else {
                    store.reset(&repo_key);
                    store.save(&path)?;
                    println!("cleared the leaderboard for {repo_key}");
                }
            } else if all {
                let repos = store.repo_keys();
                if repos.is_empty() {
                    println!("no rated races yet - run `agon race` a few times first");
                }
                for rk in repos {
                    println!("\n{rk}");
                    print_leaderboard(&store.leaderboard(rk));
                }
            } else {
                let board = store.leaderboard(&repo_key);
                if board.is_empty() {
                    println!(
                        "no rated races yet on {repo_key} - run `agon race` a few times \
                         (needs ≥2 rateable agents: claude/codex/ollama:* or a \
                         [providers.*] agent; inline custom: agents aren't rated)"
                    );
                } else {
                    print_leaderboard(&board);
                }
            }
        }
        Cmd::Bench {
            tasks,
            repo,
            agents,
            test_cmd,
            json,
        } => {
            bench_command(tasks, repo, agents, test_cmd, json).await?;
        }
        Cmd::Clean { repo } => clean_command(&repo).await?,
        Cmd::Doctor => doctor_command().await?,
        Cmd::Mcp => mcp::serve().await?,
        Cmd::Completions { shell } => {
            use clap::CommandFactory;
            clap_complete::generate(shell, &mut Cli::command(), "agon", &mut std::io::stdout());
        }
        Cmd::Man => {
            use clap::CommandFactory;
            clap_mangen::Man::new(Cli::command()).render(&mut std::io::stdout())?;
        }
        Cmd::DemoRace => demo_race().await?,
        Cmd::DemoWorktrees => demo_worktrees().await?,
    }
    Ok(())
}

/// Shared headless-runner options. `race` (non-TUI) and `fix` both go
/// through `run_headless` so report/apply/history/ratings live in one place.
struct HeadlessOpts {
    task: String,
    rounds: u32,
    json: bool,
    apply: bool,
    auto_apply_green: bool,
    /// Safer apply: commit the GREEN winner to this NEW branch (working tree
    /// untouched) instead of applying in place. Takes precedence over `apply`.
    apply_branch: Option<String>,
    /// After `apply_branch`, open a PR with `gh` (best-effort).
    open_pr: bool,
    save_patch: Option<PathBuf>,
    synthesize: bool,
    /// Race from this commit instead of HEAD (TDD mode: HEAD + generated tests).
    base: Option<String>,
    /// Generated tests, applied before the winner's patch so `agon tdd --apply`
    /// writes both the tests and the implementation.
    prefix_patch: Option<String>,
}

/// Prefer claude for synthesis, else the first contender. Drops any persona.
fn pick_synthesizer(agents: &[Contender]) -> Option<Contender> {
    let spec = agents
        .iter()
        .find(|c| matches!(c.spec, AgentSpec::Claude { .. }))
        .or_else(|| agents.first())?
        .spec
        .clone();
    Some(Contender::plain(spec))
}

/// Race/evolve headlessly, then optionally synthesize, record, save, apply,
/// and report. Single path for a non-TUI run.
async fn run_headless(repo: &std::path::Path, cfg: RaceConfig, opts: HeadlessOpts) -> Result<()> {
    // Race consumes cfg; capture rateable names first (by spec, not display).
    let rateable = rateable_names(&cfg.agents);

    // Synthesis needs cfg + a synthesizer after the race consumes cfg.
    let synth_ctx = if opts.synthesize {
        pick_synthesizer(&cfg.agents).map(|s| (cfg.clone(), s))
    } else {
        None
    };

    // Same event stream either way. A base override (TDD) forces one round:
    // evolve always races HEAD.
    let (mut best_outcome, rounds_run, stop_reason, total_cost) = if opts.rounds <= 1
        || opts.base.is_some()
    {
        let o = race_with_live_output(repo, cfg, opts.json, opts.base.as_deref()).await?;
        let cost = o.spent_usd();
        (o, 1, None, cost)
    } else {
        let (o, n, why, cost) = evolve_with_live_output(repo, cfg, opts.rounds, opts.json).await?;
        (o, n, Some(why), cost)
    };

    if let Some((scfg, synthesizer)) = synth_ctx {
        if !opts.json {
            eprintln!("\n🧪 synthesizing the best ideas into one patch…");
        }
        match agon_core::synthesis::run_synthesis(repo, &scfg, &best_outcome, &synthesizer).await {
            Ok(Some(merged)) => {
                if !opts.json {
                    eprintln!("   synthesis WON: {}", merged.explanation);
                }
                // Beat the winner, so it belongs at the front.
                best_outcome.verdicts.insert(0, merged);
            }
            Ok(None) => {
                if !opts.json {
                    eprintln!("   synthesis didn't beat the winner - keeping the race result");
                }
            }
            Err(err) => eprintln!("   synthesis failed: {err:#}"),
        }
    }

    // Bookkeeping is best-effort; it never fails a race.
    if let Err(err) = history::append(repo, &opts.task, rounds_run, &best_outcome) {
        eprintln!("(history not recorded: {err:#})");
    }
    if let Err(err) = record_ratings(repo, &best_outcome, &rateable) {
        eprintln!("(ratings not updated: {err:#})");
    }

    // Effective patch is the full change. TDD winner diffs are
    // implementation-only (tests live in the base), so we prepend the
    // generated tests and apply them as one unit.
    let effective_patch: Option<String> = best_outcome.winner().and_then(|w| {
        if w.patch.is_empty() {
            None
        } else if let Some(prefix) = &opts.prefix_patch {
            Some(format!("{prefix}\n{}", w.patch))
        } else {
            Some(w.patch.clone())
        }
    });

    // --json keeps stdout pure (progress on stderr).
    let patch_file = if opts.json {
        save_patch_text(effective_patch.as_deref(), opts.save_patch.as_deref())?
    } else {
        report(
            &best_outcome,
            opts.save_patch.as_deref(),
            effective_patch.as_deref(),
        )?
    };

    // Apply only a GREEN, verified, non-empty winner. Failed apply must not
    // abort: the patch is saved, and --json still has to print its report.
    let winner = best_outcome.winner();
    let applicable = winner
        .map(|w| w.score.green && !w.score.empty_suite && !w.patch.is_empty())
        .unwrap_or(false);
    // Says "apply", not "--apply": this path is also reached via config green-only.
    let warn_skip = |verb: &str| {
        if let Some(w) = winner {
            if !w.score.green {
                eprintln!("{verb} skipped: the winner's tests are RED - review manually");
            } else if w.score.empty_suite {
                eprintln!("{verb} skipped: GREEN but 0 tests ran (empty suite) - nothing verified");
            }
        }
    };
    let cheat_warn = |w: &agon_core::race::Verdict| {
        // Green that touched tests may have gamed the judge, not fixed the code.
        if w.score.modified_tests {
            eprintln!(
                "⚠ {}'s winning patch MODIFIED TEST FILES - a green here may be the agent \
                 editing the tests, not fixing the code. Review it.",
                w.agent
            );
        }
    };

    let applied = if let Some(branch) = &opts.apply_branch {
        match (applicable, &effective_patch, winner) {
            (true, Some(patch), Some(w)) => {
                cheat_warn(w);
                match apply_to_branch(repo, branch, patch, &w.agent, &opts.task, opts.open_pr) {
                    Ok(()) => {
                        let msg = format!("committed {}'s patch to new branch {branch}", w.agent);
                        if opts.json {
                            eprintln!("{msg}");
                        } else {
                            println!("{msg}");
                        }
                        Some(w.agent.clone())
                    }
                    Err(e) => {
                        eprintln!("branch apply skipped: {e:#} - the winning patch is saved");
                        None
                    }
                }
            }
            _ => {
                warn_skip("branch apply");
                None
            }
        }
    } else if opts.apply || opts.auto_apply_green {
        match (applicable, &effective_patch, winner) {
            (true, Some(patch), Some(w)) => match git_apply_stdin(repo, patch) {
                Ok(()) => {
                    cheat_warn(w);
                    let msg = format!("applied {}'s patch to {}", w.agent, repo.display());
                    if opts.json {
                        eprintln!("{msg}");
                    } else {
                        println!("{msg}");
                    }
                    Some(w.agent.clone())
                }
                Err(e) => {
                    eprintln!(
                        "apply skipped: {e:#} - the winning patch is saved; apply it manually"
                    );
                    None
                }
            },
            _ => {
                warn_skip("apply");
                None
            }
        }
    } else {
        None
    };

    // total_cost is 0 when capture was off, so this stays quiet for local/free.
    if total_cost > 0.0 {
        if opts.json {
            eprintln!("spent ${total_cost:.4}");
        } else {
            println!("\n💵 spent ${total_cost:.4} this run");
        }
    }

    if opts.json {
        #[derive(serde::Serialize)]
        struct JsonReport<'a> {
            task: &'a str,
            rounds_run: usize,
            stop_reason: &'a Option<agon_core::evolve::StopReason>,
            spent_usd: f64,
            patch_file: Option<String>,
            applied: Option<String>,
            outcome: &'a RaceOutcome,
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&JsonReport {
                task: &opts.task,
                rounds_run,
                stop_reason: &stop_reason,
                spent_usd: total_cost,
                patch_file: patch_file.map(|p| p.display().to_string()),
                applied,
                outcome: &best_outcome,
            })?
        );
    }

    let winner_green = best_outcome
        .winner()
        .map(|w| w.score.green)
        .unwrap_or(false);
    if !opts.json && opts.rounds <= 1 && !winner_green {
        eprintln!(
            "\nno agent passed the tests - rerun with --rounds 3 to let them iterate \
             (each round sees the best attempt so far + the failing output)"
        );
    }
    Ok(())
}

/// Sweep leftover run worktrees and old saved patches. Recovers disk and
/// git bookkeeping after a crash the signal handler couldn't catch
/// (SIGKILL, power loss).
async fn clean_command(repo: &std::path::Path) -> Result<()> {
    let home = std::env::var("HOME").context("HOME is not set")?;
    let agon_dir = PathBuf::from(&home).join(".agon");

    // Leftover checkouts under ~/.agon/runs. Deleting the dirs is safe:
    // each owning repo's next `git worktree prune` reconciles metadata.
    let mut removed_dirs = 0u64;
    let runs = agon_dir.join("runs");
    if let Ok(entries) = std::fs::read_dir(&runs) {
        for entry in entries.flatten() {
            if std::fs::remove_dir_all(entry.path()).is_ok() {
                removed_dirs += 1;
            }
        }
    }

    // Saved winner patches (recoverable: just rerun a race).
    let mut removed_patches = 0u64;
    if let Ok(entries) = std::fs::read_dir(agon_dir.join("patches")) {
        for entry in entries.flatten() {
            if std::fs::remove_file(entry.path()).is_ok() {
                removed_patches += 1;
            }
        }
    }

    // Only prune if this is a repo, so a non-repo dir doesn't leak git "fatal:".
    let is_repo = std::process::Command::new("git")
        .current_dir(repo)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if is_repo {
        worktree::prune(repo).await.ok();
    }

    println!(
        "cleaned {removed_dirs} leftover worktree dir(s) and {removed_patches} saved patch(es); \
         pruned git worktree metadata"
    );
    Ok(())
}

/// Preflight so failures surface as one checklist instead of mid-race errors.
async fn doctor_command() -> Result<()> {
    use std::process::Command as SyncCommand;

    fn check(label: &str, ok: bool, hint: &str) {
        let mark = if ok { "✓" } else { "✗" };
        if ok {
            println!("  {mark} {label}");
        } else {
            println!("  {mark} {label} - {hint}");
        }
    }
    fn has_bin(bin: &str) -> bool {
        SyncCommand::new(bin)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    println!("agon doctor:");
    check("git installed", has_bin("git"), "install git");
    check(
        "claude CLI installed",
        has_bin("claude"),
        "optional; needed for the `claude` agent (npm i -g @anthropic-ai/claude-code)",
    );
    check(
        "codex CLI installed",
        has_bin("codex"),
        "optional; needed for the `codex` agent",
    );
    // Probe the local API, not the binary: Ollama must actually be running.
    let ollama_up = reqwest_get_ok("http://localhost:11434/api/tags").await;
    check(
        "ollama running",
        ollama_up,
        "optional; run `ollama serve` for local agents (ollama:<model>)",
    );
    let here = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let is_repo = SyncCommand::new("git")
        .current_dir(&here)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    check(
        "current directory is a git repo",
        is_repo,
        "cd into a git repo (agon races against git history)",
    );

    // First word of the command is the executable. Good enough for a hint.
    let providers = config::providers(&here);
    if !providers.is_empty() {
        println!("configured providers:");
        for (name, def) in &providers {
            let bin = def
                .command
                .split_whitespace()
                .next()
                .unwrap_or(&def.command);
            check(
                &format!("{name} ({bin})"),
                has_bin(bin),
                &format!("install `{bin}` or fix [providers.{name}].command"),
            );
        }
    }
    Ok(())
}

/// HTTP GET succeeded? Used to detect a running Ollama without extra deps.
async fn reqwest_get_ok(url: &str) -> bool {
    agon_core::ollama_is_up(url).await
}

/// Detect the failing test command, turn it into a task, race agents to fix it.
#[allow(clippy::too_many_arguments)]
async fn fix_command(
    hint: Option<String>,
    repo: PathBuf,
    agents: Option<String>,
    test_cmd: Option<String>,
    rounds: Option<u32>,
    apply: bool,
    branch: Option<String>,
    pr: bool,
    budget: Option<f64>,
    json: bool,
) -> Result<()> {
    let repo = repo.canonicalize().context("repo path does not exist")?;
    enable_cost_capture_if_budgeted(budget);
    preflight_repo(&repo)?;
    // Default 2 rounds: one extra iteration if the first attempt misses.
    let r = config::resolve(
        &repo,
        agents,
        test_cmd,
        None,
        None,
        rounds.or(Some(2)),
        None,
    )?;
    let agents = parse_contenders(&r.agents, &r.providers)?;
    ensure_unique_agent_names(&agents)?;
    let agents = available_contenders(agents).await?;

    if !json {
        eprintln!("checking what's failing…");
    }
    let report = probe_head_tests(&repo, &r.test_cmd, Duration::from_secs(r.timeout_secs)).await?;
    if report.exit_ok {
        let msg = "nothing is failing on HEAD - agon fix has nothing to do";
        if json {
            println!("{{\"nothing_to_fix\": true}}");
        } else {
            println!("✓ {msg}");
        }
        return Ok(());
    }

    let task = match &hint {
        Some(h) => format!(
            "{h}\n\nMake the failing tests pass. The test command `{}` currently fails with:\n\n{}",
            r.test_cmd, report.tail
        ),
        None => format!(
            "Make the failing tests pass. The test command `{}` currently fails with:\n\n{}",
            r.test_cmd, report.tail
        ),
    };

    let cfg = RaceConfig {
        task: task.clone(),
        agents,
        test_cmd: r.test_cmd,
        lint_cmd: r.lint_cmd,
        baseline: true,
        agent_timeout: Duration::from_secs(r.timeout_secs),
        test_timeout: Duration::from_secs(r.timeout_secs),
        budget_usd: budget,
        rubric: r.rubric,
    };
    run_headless(
        &repo,
        cfg,
        HeadlessOpts {
            task,
            rounds: r.rounds,
            json,
            apply,
            auto_apply_green: r.auto_apply_green,
            apply_branch: branch,
            open_pr: pr,
            save_patch: None,
            synthesize: false,
            base: None,
            prefix_patch: None,
        },
    )
    .await
}

/// Author writes acceptance tests, then agents race from HEAD+tests to pass
/// them. Apply writes tests + winner.
#[allow(clippy::too_many_arguments)]
async fn tdd_command(
    task: String,
    repo: PathBuf,
    agents: Option<String>,
    test_cmd: Option<String>,
    author: Option<String>,
    apply: bool,
    json: bool,
) -> Result<()> {
    let repo = repo.canonicalize().context("repo path does not exist")?;
    preflight_repo(&repo)?;
    let r = config::resolve(&repo, agents, test_cmd, None, None, Some(1), None)?;
    let racers = parse_contenders(&r.agents, &r.providers)?;
    ensure_unique_agent_names(&racers)?;
    let racers = available_contenders(racers).await?;

    // Default author: claude if present, else the first racer.
    let author_spec = match author {
        Some(a) => AgentSpec::parse(&a)?,
        None => pick_synthesizer(&racers)
            .map(|c| c.spec)
            .context("no agents configured to author tests")?,
    };

    if !json {
        eprintln!("✍️  {} is writing acceptance tests…", author_spec.name());
    }
    let scaffold = agon_core::tdd::author_tests(
        &repo,
        &author_spec,
        &task,
        &r.test_cmd,
        Duration::from_secs(r.timeout_secs),
    )
    .await?;
    if !json {
        eprintln!(
            "   wrote {} lines of tests - now racing to pass them\n",
            scaffold.tests_lines
        );
    }

    let cfg = RaceConfig {
        task: format!("Implement this so the acceptance tests pass:\n\n{task}"),
        agents: racers,
        test_cmd: r.test_cmd,
        lint_cmd: r.lint_cmd,
        baseline: true,
        agent_timeout: Duration::from_secs(r.timeout_secs),
        test_timeout: Duration::from_secs(r.timeout_secs),
        budget_usd: None,
        rubric: r.rubric,
    };
    run_headless(
        &repo,
        cfg,
        HeadlessOpts {
            task,
            rounds: 1,
            json,
            apply,
            auto_apply_green: false,
            apply_branch: None,
            open_pr: false,
            save_patch: None,
            synthesize: false,
            base: Some(scaffold.tests_base),
            prefix_patch: Some(scaffold.tests_patch),
        },
    )
    .await
}

/// Race a gauntlet of tasks and report which agent wins on this repo.
/// Each result also feeds the per-repo leaderboard.
async fn bench_command(
    tasks_file: PathBuf,
    repo: PathBuf,
    agents: Option<String>,
    test_cmd: Option<String>,
    json: bool,
) -> Result<()> {
    let repo = repo.canonicalize().context("repo path does not exist")?;
    preflight_repo(&repo)?;
    let r = config::resolve(&repo, agents, test_cmd, None, None, Some(1), None)?;
    let contenders = parse_contenders(&r.agents, &r.providers)?;
    ensure_unique_agent_names(&contenders)?;
    let contenders = available_contenders(contenders).await?;
    let rateable = rateable_names(&contenders);

    let text = std::fs::read_to_string(&tasks_file)
        .with_context(|| format!("could not read tasks file {}", tasks_file.display()))?;
    let tasks: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect();
    anyhow::ensure!(!tasks.is_empty(), "no tasks in {}", tasks_file.display());

    let mut outcomes = Vec::new();
    for (i, task) in tasks.iter().enumerate() {
        if !json {
            eprintln!("[{}/{}] {task}", i + 1, tasks.len());
        }
        let cfg = RaceConfig {
            task: task.clone(),
            agents: contenders.clone(),
            test_cmd: r.test_cmd.clone(),
            lint_cmd: r.lint_cmd.clone(),
            baseline: false,
            agent_timeout: Duration::from_secs(r.timeout_secs),
            test_timeout: Duration::from_secs(r.timeout_secs),
            budget_usd: None,
            rubric: r.rubric.clone(),
        };
        let outcome = race_silent(&repo, cfg).await?;
        if let Err(err) = record_ratings(&repo, &outcome, &rateable) {
            eprintln!("(ratings not updated: {err:#})");
        }
        outcomes.push(outcome);
    }

    let report = agon_core::bench::tally(&outcomes);
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    println!(
        "\n=== BENCH: {} task(s) on {} ===",
        report.tasks_run,
        repo.display()
    );
    println!("{:<28}{:>8}{:>8}", "agent", "wins", "green");
    for t in &report.tallies {
        println!(
            "{:<28}{:>6}/{}{:>6}/{}",
            t.agent, t.wins, report.tasks_run, t.greens, report.tasks_run
        );
    }
    Ok(())
}

/// Run one race with NO progress output, returning just the outcome (for the
/// bench gauntlet, which prints its own per-task line and a final report).
async fn race_silent(repo: &std::path::Path, cfg: RaceConfig) -> Result<RaceOutcome> {
    let (tx, mut rx) = mpsc::channel::<RaceEvent>(64);
    let repo = repo.to_path_buf();
    let handle = tokio::spawn(async move { race::run_race(&repo, cfg, tx).await });
    while rx.recv().await.is_some() {} // drain events silently
    handle.await.context("bench race panicked")?
}

/// Red-team: agents race to write a test that breaks the current code.
async fn verify_command(
    brief: Option<String>,
    repo: PathBuf,
    agents: Option<String>,
    test_cmd: Option<String>,
    json: bool,
) -> Result<()> {
    let repo = repo.canonicalize().context("repo path does not exist")?;
    preflight_repo(&repo)?;
    let r = config::resolve(&repo, agents, test_cmd, None, None, Some(1), None)?;
    let attackers = parse_contenders(&r.agents, &r.providers)?;
    ensure_unique_agent_names(&attackers)?;
    let attackers = available_contenders(attackers).await?;
    let task = match &brief {
        Some(b) => format!("{}\n\nFOCUS: {b}", agon_core::verify::ATTACK_BRIEF),
        None => agon_core::verify::ATTACK_BRIEF.to_string(),
    };
    let cfg = RaceConfig {
        task,
        agents: attackers,
        test_cmd: r.test_cmd,
        lint_cmd: None,
        baseline: true,
        agent_timeout: Duration::from_secs(r.timeout_secs),
        test_timeout: Duration::from_secs(r.timeout_secs),
        budget_usd: None,
        rubric: Rubric::Off,
    };

    if !json {
        println!("red-teaming with {} agent(s)…\n", cfg.agents.len());
    }
    let (tx, mut rx) = mpsc::channel::<RaceEvent>(64);
    let repo2 = repo.clone();
    let handle = tokio::spawn(async move { agon_core::verify::run_verify(&repo2, cfg, tx).await });
    while let Some(ev) = rx.recv().await {
        print_event(ev, json);
    }
    let report = handle.await.context("verify task panicked")??;

    if json {
        #[derive(serde::Serialize)]
        struct J<'a> {
            baseline_green: bool,
            survivors: usize,
            no_shows: usize,
            breakers: &'a [agon_core::race::Verdict],
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&J {
                baseline_green: report.baseline_green,
                survivors: report.survivors,
                no_shows: report.no_shows,
                breakers: &report.breakers,
            })?
        );
        return Ok(());
    }

    println!("\n=== RED-TEAM RESULT ===");
    if report.breakers.is_empty() {
        if report.survivors == 0 {
            // Nobody actually tested the code. Don't call that robustness.
            println!(
                "⚠ no verdict - all {} attacker(s) crashed or timed out before testing anything",
                report.no_shows
            );
        } else {
            let crashed = if report.no_shows > 0 {
                format!(" ({} crashed before testing)", report.no_shows)
            } else {
                String::new()
            };
            println!(
                "✓ your code held up - none of the {} agent(s) that ran found a failing case{crashed}",
                report.survivors
            );
        }
    } else {
        println!(
            "🔴 {} agent(s) broke it ({} held up). Cleanest exploit - {}:",
            report.breakers.len(),
            report.survivors,
            report.breakers[0].agent
        );
        let best = &report.breakers[0];
        println!("\n{}", best.patch.trim_end());
        if !best.test_tail.trim().is_empty() {
            println!("\nfailure:\n{}", best.test_tail.trim_end());
        }
    }
    Ok(())
}

/// Run the test command once against HEAD (in a throwaway worktree) to capture
/// the current failure. Shared shape with the race's own baseline.
async fn probe_head_tests(
    repo: &std::path::Path,
    test_cmd: &str,
    timeout: Duration,
) -> Result<agon_core::judge::TestReport> {
    let base = worktree::head_sha(repo).await?;
    let home = std::env::var("HOME").context("HOME is not set")?;
    let runs = PathBuf::from(&home).join(".agon/runs");
    std::fs::create_dir_all(&runs).ok();
    let path = runs.join(format!("{}-fixprobe", std::process::id()));
    let branch = format!("agon/fixprobe-{}", std::process::id());
    worktree::cleanup(repo, &path, &branch);
    let guard = WorktreeGuard::create(repo, &path, &branch, &base).await?;
    agon_core::judge::run_tests(test_cmd, guard.path(), timeout).await
    // guard drops here → probe worktree removed.
}

/// On Ctrl-C, reap in-flight agent process groups and worktrees before exit.
/// Agents run in their own process groups, so the terminal's SIGINT never
/// reaches them. Without this, a `claude` agent keeps billing and worktrees
/// pile up after agon is gone.
fn install_ctrlc_handler() {
    tokio::spawn(async {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("\n^C - stopping agents and cleaning up worktrees…");
            agon_core::cleanup::reap_all();
            // 130 = the conventional "terminated by Ctrl-C" exit code.
            std::process::exit(130);
        }
    });
}

/// Run a race while printing progress lines as they arrive.
///
/// The race is a spawned task; this task sits on the receiver. Channel
/// closure is the completion signal.
async fn race_with_live_output(
    repo: &std::path::Path,
    cfg: RaceConfig,
    quiet: bool,
    base: Option<&str>,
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
    let base = base.map(str::to_string);
    let race_task = tokio::spawn(async move {
        match base {
            Some(b) => race::run_race_from_base(&repo, &b, cfg, tx).await,
            None => race::run_race(&repo, cfg, tx).await,
        }
    });

    // run_race drops every sender when it finishes; recv() then returns None.
    while let Some(event) = rx.recv().await {
        print_event(event, quiet);
    }

    race_task.await.context("race task panicked")?
}

/// Multi-round variant: same live printing, then hand back the best round
/// (which may not be the last; evolution can regress).
async fn evolve_with_live_output(
    repo: &std::path::Path,
    race: RaceConfig,
    max_rounds: u32,
    quiet: bool,
) -> Result<(RaceOutcome, usize, agon_core::evolve::StopReason, f64)> {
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
    // Sum spend across all rounds before we drop them below.
    let total_cost: f64 = outcome.rounds.iter().map(|r| r.spent_usd()).sum();
    // swap_remove is O(1) and we're done with the rest.
    Ok((
        outcome.rounds.swap_remove(outcome.best_round),
        rounds_run,
        reason,
        total_cost,
    ))
}

/// Feed this race's podium into the persistent per-repo Elo store.
///
/// Only real provider agents (claude / codex / ollama:*) are rated.
/// Ad-hoc `custom:` agents would pollute the board. Names are deduped
/// so a repeated agent never plays itself.
fn record_ratings(
    repo: &std::path::Path,
    outcome: &RaceOutcome,
    rateable: &std::collections::HashSet<String>,
) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    let ranked: Vec<&str> = outcome
        .verdicts
        .iter()
        .map(|v| v.agent.as_str())
        .filter(|name| rateable.contains(*name))
        .filter(|name| seen.insert(*name))
        .collect();
    // Fewer than two rateable agents isn't a competition.
    if ranked.len() < 2 {
        return Ok(());
    }
    let path = ratings_path()?;
    let mut store = agon_core::ratings::Store::load(&path)?;
    store.update_from_ranking(&repo_key(repo), &ranked);
    store.save(&path)
}

/// Turn on cost capture (claude JSON output, `total_cost_usd`) when a
/// dollar budget is set. Off by default so the usual claude invocation
/// is never changed unasked. Process env, read by `agent::run`.
fn enable_cost_capture_if_budgeted(budget: Option<f64>) {
    if budget.is_some() {
        std::env::set_var("AGON_CAPTURE_COST", "1");
    }
}

/// Is `bin` on PATH, or an existing file if it's a path? Checked without
/// running it: a `--version` probe misfires on tools that don't support
/// that flag.
fn bin_available(bin: &str) -> bool {
    if bin.contains('/') {
        return std::path::Path::new(bin).exists();
    }
    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|dir| dir.join(bin).is_file()))
        .unwrap_or(false)
}

/// Why this agent can't run here, or None if it can. `ollama` is the list of
/// pulled models (None = Ollama not running); it's probed once per race.
fn agent_unavailable_reason(spec: &AgentSpec, ollama: &Option<Vec<String>>) -> Option<String> {
    let first_word = |cmd: &str| cmd.split_whitespace().next().unwrap_or(cmd).to_string();
    match spec {
        AgentSpec::Claude { .. } => {
            (!bin_available("claude")).then(|| "the `claude` CLI is not installed".to_string())
        }
        AgentSpec::Codex { .. } => {
            (!bin_available("codex")).then(|| "the `codex` CLI is not installed".to_string())
        }
        AgentSpec::Provider { command, .. } => {
            let bin = first_word(command);
            (!bin_available(&bin)).then(|| format!("`{bin}` is not installed"))
        }
        // Explicit user script: don't second-guess it.
        AgentSpec::Custom { .. } => None,
        AgentSpec::Local { model } => match ollama {
            None => Some("Ollama is not running (start it with `ollama serve`)".to_string()),
            Some(models) => {
                let have = models
                    .iter()
                    .any(|m| m == model || m.split(':').next() == model.split(':').next());
                (!have).then(|| format!("model not pulled (run `ollama pull {model}`)"))
            }
        },
    }
}

/// Drop agents whose tool isn't installed here, with a note, so a default
/// like `claude,ollama:qwen3.5:9b` adapts to this machine instead of racing
/// a guaranteed fail. Errors only if nothing is left to race.
async fn available_contenders(contenders: Vec<Contender>) -> Result<Vec<Contender>> {
    // Probe pulled models once, and only if a local agent is in play.
    let ollama = if contenders
        .iter()
        .any(|c| matches!(c.spec, AgentSpec::Local { .. }))
    {
        agon_core::ollama_models().await
    } else {
        None
    };

    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    for c in contenders {
        match agent_unavailable_reason(&c.spec, &ollama) {
            None => kept.push(c),
            Some(why) => dropped.push(format!("{} - {why}", c.name())),
        }
    }
    if !dropped.is_empty() {
        eprintln!("note: skipping unavailable agent(s):");
        for d in &dropped {
            eprintln!("  · {d}");
        }
    }
    anyhow::ensure!(
        !kept.is_empty(),
        "none of the requested agents are available here - install claude/codex, run \
         `ollama serve` and pull a model, or define a [providers.*] agent in .agon.toml"
    );
    Ok(kept)
}

/// Display names that should feed the leaderboard, decided by each
/// contender's spec (not its display name) so a `custom:` agent can't
/// masquerade as a rated provider.
fn rateable_names(agents: &[Contender]) -> std::collections::HashSet<String> {
    agents
        .iter()
        .filter(|c| c.is_rateable())
        .map(|c| c.name())
        .collect()
}

/// Parse the comma-separated agent list. Persona syntax is `agent@persona`.
/// Custom agents (`custom:name=cmd`) never take a persona: their command
/// may contain an `@`.
fn parse_contenders(
    list: &str,
    providers: &std::collections::BTreeMap<String, config::ProviderDef>,
) -> Result<Vec<Contender>> {
    list.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| parse_one_contender(s, providers))
        .collect()
}

fn parse_one_contender(
    s: &str,
    providers: &std::collections::BTreeMap<String, config::ProviderDef>,
) -> Result<Contender> {
    if s.starts_with("custom:") {
        return Ok(Contender::plain(AgentSpec::parse(s)?));
    }
    match s.split_once('@') {
        Some((agent_str, persona_name)) => {
            let spec = resolve_spec(agent_str, providers)?;
            let persona = agent::builtin_persona(persona_name).with_context(|| {
                format!(
                    "unknown persona {persona_name:?} - built-in personas: {}",
                    agent::BUILTIN_PERSONAS.join(", ")
                )
            })?;
            Ok(Contender {
                spec,
                persona: Some(persona),
            })
        }
        None => Ok(Contender::plain(resolve_spec(s, providers)?)),
    }
}

/// Resolve a bare agent name: `[providers.<name>]` wins first (add gemini
/// or override a built-in), then claude/codex/ollama:<model>.
fn resolve_spec(
    name: &str,
    providers: &std::collections::BTreeMap<String, config::ProviderDef>,
) -> Result<AgentSpec> {
    if let Some(def) = providers.get(name) {
        return Ok(AgentSpec::Provider {
            name: name.to_string(),
            command: def.command.clone(),
            rateable: def.rateable,
        });
    }
    AgentSpec::parse(name).map_err(|_| {
        anyhow::anyhow!(
            "unknown agent {name:?} - built-ins are claude, claude:<model>, codex, \
             ollama:<model>; \
             define any other CLI agent in [providers.{name}] in .agon.toml \
             (command = \"...\"), or use custom:<name>=<command>"
        )
    })
}

/// Reject two contenders sharing a display name: they'd collide in
/// verdicts, ratings, and the TUI. Same model is fine via distinct
/// personas (`claude@surgical,claude@bold`).
fn ensure_unique_agent_names(agents: &[Contender]) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for c in agents {
        let name = c.name();
        anyhow::ensure!(
            seen.insert(name.clone()),
            "two agents share the name {name:?} - give each a distinct name or persona \
             (e.g. claude@surgical, claude@bold)"
        );
    }
    Ok(())
}

/// Fail early with a friendly message if the repo can't be raced, and warn on a
/// dirty working tree (agon races HEAD, so uncommitted changes are unseen).
fn preflight_repo(repo: &std::path::Path) -> Result<()> {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
    };
    let is_repo = git(&["rev-parse", "--is-inside-work-tree"])
        .map(|o| o.status.success())
        .unwrap_or(false);
    anyhow::ensure!(
        is_repo,
        "{} is not a git repository - agon races against git history. \
         Run `git init` and make a commit first.",
        repo.display()
    );
    let has_head = git(&["rev-parse", "HEAD"])
        .map(|o| o.status.success())
        .unwrap_or(false);
    anyhow::ensure!(
        has_head,
        "this repo has no commits yet - make an initial commit before racing \
         (agents branch from HEAD)."
    );
    // Dirty tree: warn, don't block.
    if let Ok(out) = git(&["status", "--porcelain"]) {
        if !out.stdout.is_empty() {
            eprintln!(
                "note: your working tree has uncommitted changes. agon races against \
                 the last commit (HEAD), so those changes are NOT seen by the agents."
            );
        }
    }
    Ok(())
}

/// A stable identity for a repo (its canonical path), used as the ratings key.
fn repo_key(repo: &std::path::Path) -> String {
    repo.canonicalize()
        .unwrap_or_else(|_| repo.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn print_leaderboard(board: &[(&str, &agon_core::ratings::AgentRating)]) {
    println!(
        "{:<4}{:<28}{:>8}  {:>6}  {:>5}",
        "#", "agent", "rating", "races", "wins"
    );
    for (i, (name, r)) in board.iter().enumerate() {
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

fn ratings_path() -> Result<PathBuf> {
    let home = std::env::var("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".agon/ratings.json"))
}

/// One progress line per engine event. In quiet (`--json`) mode, progress
/// goes to stderr so stdout stays pure JSON.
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

/// Write a patch to disk. Returns the absolute path, or None if empty.
/// For TDD this is tests + implementation, so a hand-applied save
/// reproduces the full change.
fn save_patch_text(
    patch: Option<&str>,
    save_patch: Option<&std::path::Path>,
) -> Result<Option<PathBuf>> {
    let Some(patch) = patch.filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    // Unique default path so a concurrent race can't clobber the printed path.
    let path = save_patch
        .map(|p| p.to_path_buf())
        .unwrap_or_else(unique_patch_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    std::fs::write(&path, patch)
        .with_context(|| format!("could not save patch to {}", path.display()))?;
    // Absolute so a relative --save-patch isn't re-resolved later against CWD.
    Ok(Some(path.canonicalize().unwrap_or(path)))
}

fn print_podium(outcome: &RaceOutcome) {
    println!(
        "\n{} (base {})",
        paint::bold("=== VERDICT ==="),
        &outcome.base[..12.min(outcome.base.len())]
    );
    for (i, v) in outcome.verdicts.iter().enumerate() {
        let medal = match i {
            0 => "🥇",
            1 => "🥈",
            2 => "🥉",
            _ => "  ",
        };
        let agent = match i {
            0 => paint::gold(&v.agent),
            _ => paint::bold(&v.agent),
        };
        let expl = if v.score.green && !v.score.empty_suite {
            paint::green(&v.explanation)
        } else if v.score.attempted {
            paint::red(&v.explanation)
        } else {
            paint::dim(&v.explanation)
        };
        println!("{medal} {agent} - {expl}");
    }
}

/// Print the podium, save the effective patch, and tell the user how to apply it.
fn report(
    outcome: &RaceOutcome,
    save_patch: Option<&std::path::Path>,
    effective: Option<&str>,
) -> Result<Option<PathBuf>> {
    print_podium(outcome);

    let path = save_patch_text(effective, save_patch)?;
    match &path {
        None => println!("\nwinner produced no diff - nothing to apply"),
        Some(p) => println!(
            "\npatch saved to {}\napply it with:  git apply {}",
            p.display(),
            p.display()
        ),
    }
    Ok(path)
}

/// Feed a patch to `git apply` over stdin, into `dir`. `three_way` adds
/// `--3way`, which uses the blob hashes in the diff to merge when context
/// has drifted (the diff must carry `index` lines; ours do).
fn run_git_apply(dir: &std::path::Path, patch: &str, three_way: bool) -> Result<()> {
    use std::io::Write;
    use std::process::Stdio;

    let mut args = vec!["apply"];
    if three_way {
        args.push("--3way");
    }
    args.push("-");
    let mut child = std::process::Command::new("git")
        .current_dir(dir)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not run git apply")?;
    child
        .stdin
        .take()
        .context("git apply stdin unavailable")?
        .write_all(patch.as_bytes())
        .context("could not write patch to git apply")?;
    let out = child
        .wait_with_output()
        .context("git apply did not finish")?;
    anyhow::ensure!(
        out.status.success(),
        "git apply failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

/// Strict `git apply` over stdin into the working tree. Shared by --apply
/// and the TUI. No 3-way: a conflicted merge would leave markers in live
/// files. The isolated branch flow does use 3-way.
pub(crate) fn git_apply_stdin(repo: &std::path::Path, patch: &str) -> Result<()> {
    run_git_apply(repo, patch, false)
}

/// Commit `patch` to a new branch off HEAD, leaving the working tree
/// untouched. Throwaway worktree; the branch persists after it's removed.
/// Strict apply, then 3-way. Optionally opens a PR.
fn apply_to_branch(
    repo: &std::path::Path,
    branch: &str,
    patch: &str,
    agent: &str,
    task: &str,
    open_pr: bool,
) -> Result<()> {
    let git = |dir: &std::path::Path, args: &[&str]| -> Result<std::process::Output> {
        std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .context("failed to run git")
    };

    // Never reuse an existing branch: we must not move someone's ref.
    let exists = git(
        repo,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )?;
    anyhow::ensure!(
        !exists.status.success(),
        "branch {branch:?} already exists - pick another name"
    );

    // `git worktree add -b` creates the branch and checks it out, off HEAD.
    let wt = std::env::temp_dir().join(format!(
        "agon-branch-{}-{}",
        std::process::id(),
        branch.replace('/', "_")
    ));
    let add = git(
        repo,
        &[
            "worktree",
            "add",
            "-b",
            branch,
            &wt.to_string_lossy(),
            "HEAD",
        ],
    )?;
    anyhow::ensure!(
        add.status.success(),
        "could not create worktree/branch: {}",
        String::from_utf8_lossy(&add.stderr).trim()
    );

    // Clean up the worktree even on error: closure + explicit remove after.
    let build = || -> Result<()> {
        if run_git_apply(&wt, patch, false).is_err() {
            run_git_apply(&wt, patch, true)
                .context("patch did not apply cleanly, even with a 3-way merge")?;
        }
        let add = git(&wt, &["add", "-A"])?;
        anyhow::ensure!(add.status.success(), "git add failed in the new worktree");
        let msg = format!(
            "agon: apply {agent}'s winning patch\n\nTask: {}",
            task.lines().next().unwrap_or(task)
        );
        let commit = git(
            &wt,
            &[
                "-c",
                "user.email=agon@local",
                "-c",
                "user.name=agon",
                "commit",
                "-q",
                "-m",
                &msg,
            ],
        )?;
        anyhow::ensure!(
            commit.status.success(),
            "git commit failed: {}",
            String::from_utf8_lossy(&commit.stderr).trim()
        );
        Ok(())
    };
    let result = build();

    // Remove the worktree; the branch it created stays in the repo.
    let _ = git(
        repo,
        &["worktree", "remove", "--force", &wt.to_string_lossy()],
    );
    result?;

    if open_pr {
        // Best-effort: push first, then open the PR. Failure here is a warning.
        match open_pull_request(repo, branch, agent) {
            Ok(url) if !url.is_empty() => println!("opened PR: {url}"),
            Ok(_) => {}
            Err(e) => eprintln!("(PR not opened: {e:#} - the branch {branch} is ready to push)"),
        }
    }
    Ok(())
}

/// Push `branch` and open a PR with the GitHub CLI. Best-effort.
fn open_pull_request(repo: &std::path::Path, branch: &str, agent: &str) -> Result<String> {
    let git = std::process::Command::new("git")
        .current_dir(repo)
        .args(["push", "-u", "origin", branch])
        .output()
        .context("failed to run git push")?;
    anyhow::ensure!(
        git.status.success(),
        "git push failed: {}",
        String::from_utf8_lossy(&git.stderr).trim()
    );
    let title = format!("agon: {agent}'s fix");
    let out = std::process::Command::new("gh")
        .current_dir(repo)
        .args([
            "pr",
            "create",
            "--head",
            branch,
            "--title",
            &title,
            "--body",
            "Opened by `agon` - the winning patch from an agent race. Review before merging.",
        ])
        .output()
        .context("failed to run `gh` (is the GitHub CLI installed?)")?;
    anyhow::ensure!(
        out.status.success(),
        "gh pr create failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `~/.agon/patches/winner-<secs>-<pid>.patch`, unique per run.
fn unique_patch_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    PathBuf::from(home).join(format!(
        ".agon/patches/winner-{secs}-{}.patch",
        std::process::id()
    ))
}

/// Fixture repo + three scripted agents. Zero setup, no AI calls.
async fn demo_race() -> Result<()> {
    use tokio::process::Command;

    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("demo-project");
    std::fs::create_dir(&repo)?;

    // Wrong greeting + a shell test that demands the right one.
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
            Contender::plain(AgentSpec::Custom {
                name: "surgical-sam".into(),
                command: "sleep 1; printf 'hello agon\\n' > greeting.txt; true".into(),
            }),
            Contender::plain(AgentSpec::Custom {
                name: "wrong-wanda".into(),
                command: "printf 'hola agon\\n' > greeting.txt; true".into(),
            }),
            Contender::plain(AgentSpec::Custom {
                name: "crashing-carl".into(),
                command: "echo 'segfault (pretend)'; exit 1".into(),
            }),
        ],
        test_cmd: "sh check.sh".into(),
        agent_timeout: Duration::from_secs(30),
        test_timeout: Duration::from_secs(30),
        budget_usd: None,
        rubric: Rubric::Off,
    };
    let outcome = race_with_live_output(&repo, cfg, false, None).await?;
    print_podium(&outcome);
    if let Some(patch) = outcome.winner().map(|w| w.patch.as_str()) {
        if !patch.trim().is_empty() {
            println!("\nwinning patch:\n{}", patch.trim_end());
        }
    }
    println!("\n(that patch came from a real git worktree that has already cleaned itself up)");
    Ok(())
}

/// Isolates one concept: worktree lifecycle + RAII cleanup.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bin_available_finds_path_binaries() {
        assert!(bin_available("sh"), "sh is on every unix PATH");
        assert!(!bin_available("definitely-not-a-real-binary-xyz"));
        assert!(!bin_available("/no/such/tool"));
    }

    #[test]
    fn availability_reasons_are_spec_aware() {
        // Explicit script: never second-guessed.
        let custom = AgentSpec::Custom {
            name: "x".into(),
            command: "printf hi".into(),
        };
        assert!(agent_unavailable_reason(&custom, &None).is_none());

        let prov = AgentSpec::Provider {
            name: "ghost".into(),
            command: "definitely-not-a-real-binary-xyz --go".into(),
            rateable: true,
        };
        assert!(agent_unavailable_reason(&prov, &None)
            .unwrap()
            .contains("not installed"));

        let local = AgentSpec::Local {
            model: "qwen3.5:9b".into(),
        };
        assert!(agent_unavailable_reason(&local, &None)
            .unwrap()
            .contains("Ollama is not running"));
        let pulled = Some(vec!["qwen3.5:9b".to_string()]);
        assert!(agent_unavailable_reason(&local, &pulled).is_none());
    }
}
