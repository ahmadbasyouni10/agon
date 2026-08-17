//! N agents, one task, one worktree each, judged at the finish line.
//!
//! Each contender is a spawned Tokio task in a `JoinSet`. Progress goes out
//! over an `mpsc` channel so the engine never prints (CLI and TUI share it).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::{mpsc, Semaphore};
use tokio::task::JoinSet;

/// Cap on contenders running at once. Each contender runs a full agent + test
/// build, so N unbounded on a laptop can exhaust RAM. Defaults to the CPU count
/// (overridable with `AGON_JOBS`), which keeps a 2-agent race fully parallel
/// while stopping an 8-agent race or a bench gauntlet from melting the machine.
fn max_parallel() -> usize {
    std::env::var("AGON_JOBS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
        })
        .max(1)
}

/// How many times to rerun a RED test result before trusting it (opt-in via
/// `AGON_TEST_RERUNS`; 0 = off, the default). Defends against flaky suites.
fn flaky_reruns() -> u32 {
    std::env::var("AGON_TEST_RERUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

use crate::agent::{self, AttemptOutcome, Contender};
use crate::judge::{self, Score};
use crate::rubric::{self, Rubric};
use crate::worktree::{self, WorktreeGuard};

/// Everything a race needs. One value in, so adding a knob later doesn't break
/// every call site.
#[derive(Debug, Clone)]
pub struct RaceConfig {
    pub task: String,
    pub agents: Vec<Contender>,
    /// Shell command the judge runs in each worktree, e.g. `cargo test`.
    pub test_cmd: String,
    /// Optional lint command (e.g. `cargo clippy`); its warning count is a
    /// judging tier. None = the lint tier is 0 for everyone (a no-op).
    pub lint_cmd: Option<String>,
    /// Run the test command on the BASE commit first, so the verdict can say
    /// what was already broken before any agent touched anything. Costs one
    /// extra test run; multi-round callers only enable it on round 1.
    pub baseline: bool,
    pub agent_timeout: Duration,
    pub test_timeout: Duration,
    /// Optional dollar ceiling for the whole run. None = no cap (and no cost
    /// capture). When set, cost capture is enabled and the evolve loop stops
    /// between rounds once cumulative spend reaches it.
    pub budget_usd: Option<f64>,
    /// LLM quality rubric for full quality ties only. Off by default.
    pub rubric: Rubric,
}

/// How the world looked before any agent touched it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Baseline {
    pub green: bool,
    pub passed: u32,
    pub failed: u32,
}

/// Live progress, sent as things happen. The CLI prints these; the TUI
/// renders the same stream as a bracket.
#[derive(Debug)]
pub enum RaceEvent {
    /// Baseline test run (before any agent) finished.
    BaselineChecked {
        summary: String,
    },
    Started {
        agent: String,
    },
    AgentFinished {
        agent: String,
        summary: String,
    },
    Judged {
        agent: String,
        summary: String,
    },
    /// Multi-round (evolve) markers, so one event stream tells the whole story.
    RoundStarted {
        round: u32,
        of: u32,
    },
    RoundEnded {
        round: u32,
        best: String,
    },
}

/// One contender's final, judged result.
#[derive(Debug, serde::Serialize)]
pub struct Verdict {
    pub agent: String,
    pub score: Score,
    /// Human-readable one-liner from the judge.
    pub explanation: String,
    /// The agent's actual patch - the product. Empty if it changed nothing.
    pub patch: String,
    /// Evidence: the tail of the test run in this agent's worktree.
    pub test_tail: String,
    /// Dollars this attempt cost, when known (0.0 local, parsed for claude when
    /// cost capture is on, None otherwise). See `agent::Attempt::cost_usd`.
    pub cost_usd: Option<f64>,
}

/// A finished race: verdicts sorted best-first, plus the base everyone raced from.
#[derive(Debug, serde::Serialize)]
pub struct RaceOutcome {
    pub base: String,
    /// What the tests said BEFORE any agent ran (None if baseline was off).
    pub baseline: Option<Baseline>,
    /// Ranked best → worst by `judge::cmp_scores`.
    pub verdicts: Vec<Verdict>,
}

impl RaceOutcome {
    pub fn winner(&self) -> Option<&Verdict> {
        self.verdicts.first()
    }

    /// Total known dollar cost of this round - sums verdicts whose cost we know
    /// (0 when cost capture is off, since every cost is then None).
    pub fn spent_usd(&self) -> f64 {
        self.verdicts.iter().filter_map(|v| v.cost_usd).sum()
    }
}

/// Monotonic per-process race counter. Worktree paths/branches are keyed by
/// pid AND this sequence number: pid alone collides when two races run in the
/// SAME process (parallel `cargo test` found this the hard way - two tests
/// both claimed `<pid>-agent-0` and corrupted each other's worktrees).
static RUN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Race every configured agent on the same task and return ranked verdicts.
///
/// `events` is a channel *sender*; pass the receiving half to whatever is
/// showing progress. Sends use `.ok()` because a UI that hung up (dropped its
/// receiver) should never crash the race itself.
pub async fn run_race(
    repo: &Path,
    cfg: RaceConfig,
    events: mpsc::Sender<RaceEvent>,
) -> Result<RaceOutcome> {
    // Pin the starting line to the repo's current commit.
    let base = worktree::head_sha(repo).await?;
    run_race_from_base(repo, &base, cfg, events).await
}

/// Race every agent from an EXPLICIT base commit - used by TDD mode, where the
/// base is HEAD plus auto-generated acceptance tests, not HEAD itself.
pub async fn run_race_from_base(
    repo: &Path,
    base: &str,
    cfg: RaceConfig,
    events: mpsc::Sender<RaceEvent>,
) -> Result<RaceOutcome> {
    // Own the base; the rest of the function threads it as a String.
    let base = base.to_string();

    // Recover bookkeeping from any previous crashed run before adding more.
    worktree::prune(repo).await?;

    let runs_root = runs_dir()?;
    std::fs::create_dir_all(&runs_root).context("could not create ~/.agon/runs")?;

    // Unique id for THIS race: pid + sequence (see RUN_SEQ above).
    let run_id = format!(
        "{}-{}",
        std::process::id(),
        RUN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );

    // Baseline: run the tests once on the untouched base, in its own throwaway
    // worktree (the user's checkout may be dirty - the base commit is the
    // truth). Now a verdict can distinguish "fixed the broken test" from
    // "everything already passed and this agent changed nothing important".
    let baseline = if cfg.baseline {
        let baseline = probe_baseline(repo, &base, &cfg.test_cmd, cfg.test_timeout).await?;
        events
            .send(RaceEvent::BaselineChecked {
                summary: format!(
                    "baseline is {} ({} passed, {} failed)",
                    if baseline.green { "GREEN" } else { "RED" },
                    baseline.passed,
                    baseline.failed
                ),
            })
            .await
            .ok();
        Some(baseline)
    } else {
        None
    };

    // A JoinSet is "a bag of running tasks you can drain in completion order".
    // Each spawned future must be `'static` (it may outlive this stack frame),
    // which is why everything it captures is moved in as an owned clone  -
    // that's the `let repo = repo.to_path_buf()` dance below, and it's the
    // single most common borrow-checker lesson in async Rust.
    //
    // The task yields a `Verdict`, never an error: one contender's infra
    // failure (worktree add failed, ollama down) becomes a last-place verdict,
    // NOT an aborted race that discards the other agents' (possibly winning)
    // work. Only a genuine panic can drop a contender - handled at the drain.
    let mut set: JoinSet<Verdict> = JoinSet::new();
    // A semaphore caps how many contenders run at once (see max_parallel).
    let permits = Arc::new(Semaphore::new(max_parallel()));

    for (i, contender) in cfg.agents.iter().enumerate() {
        let repo = repo.to_path_buf();
        let base = base.clone();
        let contender = contender.clone();
        let cfg = cfg.clone();
        let events = events.clone();
        let permits = permits.clone();
        let wt_path = runs_root.join(format!("{run_id}-agent-{i}"));
        let branch = format!("agon/run-{run_id}/agent-{i}");

        set.spawn(async move {
            // Hold a permit for this contender's whole run; excess contenders
            // queue here instead of all building at once. The semaphore lives
            // as long as the race, so acquire never fails.
            let _permit = permits.acquire_owned().await.expect("semaphore open");
            events
                .send(RaceEvent::Started {
                    agent: contender.name(),
                })
                .await
                .ok();
            run_one(&repo, &base, &contender, &cfg, &wt_path, &branch, &events).await
        });
    }

    // Drain in completion order. `join_next` yields Result<Verdict, JoinError>:
    // an Err means that ONE contender's task panicked - we log and skip it so
    // the race still returns everyone else's verdicts, rather than `?`-ing out.
    let mut verdicts = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(verdict) => verdicts.push(verdict),
            Err(panic) => eprintln!("(a contender panicked and was dropped: {panic})"),
        }
    }

    verdicts.sort_by(|a, b| judge::cmp_scores(&a.score, &b.score));
    rubric::break_quality_ties(&mut verdicts, &cfg.rubric, &cfg.task).await;
    Ok(RaceOutcome {
        base,
        baseline,
        verdicts,
    })
}

/// A contender's journey, made infallible for the race: any infrastructure
/// error (worktree add failed, git error, test command couldn't spawn) is
/// turned into a last-place "could not run" verdict instead of aborting the
/// whole race and throwing away the other agents' work.
async fn run_one(
    repo: &Path,
    base: &str,
    contender: &Contender,
    cfg: &RaceConfig,
    wt_path: &Path,
    branch: &str,
    events: &mpsc::Sender<RaceEvent>,
) -> Verdict {
    match run_one_inner(repo, base, contender, cfg, wt_path, branch, events).await {
        Ok(verdict) => verdict,
        Err(err) => {
            let reason = format!("could not run: {err:#}");
            events
                .send(RaceEvent::Judged {
                    agent: contender.name(),
                    summary: reason.clone(),
                })
                .await
                .ok();
            Verdict {
                agent: contender.name(),
                score: Score {
                    attempted: false,
                    green: false,
                    empty_suite: false,
                    modified_tests: false,
                    passed: 0,
                    failed: 0,
                    lint_warnings: 0,
                    diff_lines: 0,
                    duration_ms: 0,
                },
                cost_usd: None,
                explanation: reason.clone(),
                patch: String::new(),
                test_tail: reason,
            }
        }
    }
}

/// The fallible inner journey for a normal race entrant: apply the contender's
/// persona to the shared task, then run + judge it.
async fn run_one_inner(
    repo: &Path,
    base: &str,
    contender: &Contender,
    cfg: &RaceConfig,
    wt_path: &Path,
    branch: &str,
    events: &mpsc::Sender<RaceEvent>,
) -> Result<Verdict> {
    let task = contender.task(&cfg.task);
    attempt_and_judge(repo, base, contender, &task, cfg, wt_path, branch, events).await
}

/// Run ONE contender against an explicit `task` in its own worktree, then judge
/// it. Shared by the race (persona task) and synthesis (fusion prompt) - the
/// single place worktree → agent → test/lint/diff → verdict lives.
// Each parameter is a distinct, non-groupable input; a wrapper struct for two
// call sites would obscure more than it clarifies.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn attempt_and_judge(
    repo: &Path,
    base: &str,
    contender: &Contender,
    task: &str,
    cfg: &RaceConfig,
    wt_path: &Path,
    branch: &str,
    events: &mpsc::Sender<RaceEvent>,
) -> Result<Verdict> {
    // Sweep a leftover from a crashed run with the same pid/index, then create.
    worktree::cleanup(repo, wt_path, branch);
    let guard = WorktreeGuard::create(repo, wt_path, branch, base).await?;

    // Every entrant also receives the shared style contract.
    let task = agent::styled_task(task);
    let attempt = agent::run(&contender.spec, &task, guard.path(), cfg.agent_timeout).await;
    events
        .send(RaceEvent::AgentFinished {
            agent: contender.name(),
            summary: match &attempt.outcome {
                AttemptOutcome::Completed => format!("finished in {:.1?}", attempt.duration),
                AttemptOutcome::TimedOut => "TIMED OUT".to_string(),
                AttemptOutcome::Failed { reason } => format!("FAILED: {reason}"),
            },
        })
        .await
        .ok();

    // Judge even failed attempts: `attempted: false` ranks them last with an
    // honest explanation instead of silently dropping them from the results.
    let attempted = matches!(attempt.outcome, AttemptOutcome::Completed);
    let (report, diff, lint_warnings) = if attempted {
        // Capture the diff BEFORE running tests. Otherwise files the test
        // command creates (.pytest_cache, coverage, *.db, snapshots) get swept
        // into the winning patch by `git add -A` and land in the user's repo on
        // apply - and inflate the diff-size judging tier. The patch must be
        // exactly what the agent wrote, nothing the test run produced.
        let diff = worktree::diff_stats(guard.path(), base).await?;
        let mut report = judge::run_tests(&cfg.test_cmd, guard.path(), cfg.test_timeout).await?;
        // Flaky-test tolerance (opt-in, AGON_TEST_RERUNS): a RED result is
        // rerun; if it flips to GREEN the suite was flaky, so we don't sink an
        // otherwise-good agent on a fluke. Green is never rerun - a stable pass
        // is a pass.
        let reruns = flaky_reruns();
        if !report.exit_ok && reruns > 0 {
            for _ in 0..reruns {
                let retry = judge::run_tests(&cfg.test_cmd, guard.path(), cfg.test_timeout).await?;
                if retry.exit_ok {
                    report = retry;
                    break;
                }
            }
        }
        let lint_warnings = match &cfg.lint_cmd {
            Some(lint) => judge::run_lint(lint, guard.path(), cfg.test_timeout).await?,
            None => 0,
        };
        (Some(report), Some(diff), lint_warnings)
    } else {
        (None, None, 0)
    };

    let (passed, failed) = report.as_ref().and_then(|r| r.counts).unwrap_or((0, 0));
    let score = Score {
        attempted,
        green: report.as_ref().map(|r| r.exit_ok).unwrap_or(false),
        // Positive evidence of an empty suite: we PARSED the output and it says
        // exactly 0 passed / 0 failed. Unparseable runners (counts == None) are
        // NOT flagged - we can't claim they ran nothing, only that we can't read them.
        empty_suite: report
            .as_ref()
            .map(|r| r.counts == Some((0, 0)))
            .unwrap_or(false),
        // Anti-cheat: did this agent's diff edit the tests themselves? A green
        // that touched the tests is a suspect green (see the judge tier).
        modified_tests: diff
            .as_ref()
            .map(|d| judge::diff_touches_tests(&d.patch))
            .unwrap_or(false),
        passed,
        failed,
        lint_warnings,
        diff_lines: diff.as_ref().map(|d| d.changed_lines).unwrap_or(0),
        duration_ms: attempt.duration.as_millis(),
    };
    let explanation = judge::explain(&score);
    events
        .send(RaceEvent::Judged {
            agent: contender.name(),
            summary: explanation.clone(),
        })
        .await
        .ok();

    let cost_usd = attempt.cost_usd;
    Ok(Verdict {
        agent: contender.name(),
        score,
        explanation,
        patch: diff.map(|d| d.patch).unwrap_or_default(),
        test_tail: report.map(|r| r.tail).unwrap_or(attempt.output_tail),
        cost_usd,
    })
    // `guard` drops here → worktree + branch are removed. The patch text
    // survives in the Verdict; the directory does not need to.
}

/// Worktrees live under `~/.agon/runs`, OUTSIDE the target repo, so they never
/// pollute the user's project or its git status.
pub(crate) fn runs_dir() -> Result<PathBuf> {
    let home = std::env::var("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".agon/runs"))
}

/// Run the test command once on the untouched `base` commit, in a throwaway
/// worktree (the user's checkout may be dirty - the base commit is the truth).
/// This is the "what was already broken?" probe. Verify mode calls it up front,
/// BEFORE spawning any attackers, so a suite that's already red costs one test
/// run instead of a full billing race.
pub async fn probe_baseline(
    repo: &Path,
    base: &str,
    test_cmd: &str,
    timeout: Duration,
) -> Result<Baseline> {
    let runs_root = runs_dir()?;
    std::fs::create_dir_all(&runs_root).context("could not create ~/.agon/runs")?;
    let id = format!(
        "{}-{}-baseline",
        std::process::id(),
        RUN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let path = runs_root.join(&id);
    let branch = format!("agon/{id}");
    worktree::cleanup(repo, &path, &branch);
    let guard = WorktreeGuard::create(repo, &path, &branch, base).await?;
    let report = judge::run_tests(test_cmd, guard.path(), timeout).await?;
    let (passed, failed) = report.counts.unwrap_or((0, 0));
    Ok(Baseline {
        green: report.exit_ok,
        passed,
        failed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentSpec;
    use tokio::process::Command;

    /// A scripted custom contender, for concise tests.
    fn custom(name: &str, command: &str) -> Contender {
        Contender::plain(AgentSpec::Custom {
            name: name.into(),
            command: command.into(),
        })
    }

    async fn git(dir: &Path, args: &[&str]) -> Result<()> {
        let status = Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .await?;
        anyhow::ensure!(status.success(), "git {args:?} failed");
        Ok(())
    }

    /// Build a tiny "project": greeting.txt is wrong, check.sh is its test
    /// suite. No cargo/pytest needed - the test command is plain sh, so this
    /// integration test is fast and dependency-free.
    async fn init_fixture_repo(dir: &Path) -> Result<()> {
        std::fs::write(dir.join("greeting.txt"), "goodbye\n")?;
        std::fs::write(
            dir.join("check.sh"),
            "grep -q '^hello agon$' greeting.txt && echo PASS || { echo FAIL; exit 1; }\n",
        )?;
        git(dir, &["init", "-q", "-b", "main"]).await?;
        git(dir, &["add", "-A"]).await?;
        git(
            dir,
            &[
                "-c",
                "user.email=t@agon.dev",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "-m",
                "fixture",
            ],
        )
        .await?;
        Ok(())
    }

    /// End-to-end: a correct agent, a wrong agent, and a crasher race on the
    /// same task; the judge must rank them correct > wrong > crasher.
    #[tokio::test]
    async fn full_race_ranks_correct_agent_first() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("proj");
        std::fs::create_dir(&repo)?;
        init_fixture_repo(&repo).await?;

        let cfg = RaceConfig {
            task: "make check.sh pass".into(),
            agents: vec![
                custom("wrong-fix", "printf 'hola agon\\n' > greeting.txt; true"),
                custom("right-fix", "printf 'hello agon\\n' > greeting.txt; true"),
                custom("crasher", "exit 7"),
            ],
            test_cmd: "sh check.sh".into(),
            lint_cmd: None,
            baseline: true,
            agent_timeout: Duration::from_secs(20),
            test_timeout: Duration::from_secs(20),
            budget_usd: None,
            rubric: Rubric::Off,
        };

        let (tx, mut rx) = mpsc::channel(64);
        let outcome = run_race(&repo, cfg, tx).await?;

        // The baseline saw the fixture's broken state before any agent ran.
        let baseline = outcome.baseline.as_ref().expect("baseline was requested");
        assert!(!baseline.green, "fixture starts RED by construction");

        // Drain events: all three contenders reported start + finish.
        let mut started = 0;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, RaceEvent::Started { .. }) {
                started += 1;
            }
        }
        assert_eq!(started, 3);

        let names: Vec<&str> = outcome.verdicts.iter().map(|v| v.agent.as_str()).collect();
        assert_eq!(names, ["right-fix", "wrong-fix", "crasher"]);

        let winner = outcome.winner().unwrap();
        assert!(winner.score.green);
        assert!(winner.patch.contains("hello agon"), "patch is the product");
        assert!(!outcome.verdicts[1].score.green);
        assert!(!outcome.verdicts[2].score.attempted);

        // Worktrees must be gone: RAII cleaned up after every contender.
        assert!(worktree::list(&repo).await?.lines().count() <= 1);
        Ok(())
    }

    /// Regression: files the TEST command creates must NOT end up in the
    /// winning patch (the diff is captured before tests run). Otherwise
    /// `agon apply` would dump test artifacts into the user's repo.
    #[tokio::test]
    async fn test_artifacts_never_pollute_the_winning_patch() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("proj");
        std::fs::create_dir(&repo)?;
        init_fixture_repo(&repo).await?;

        let cfg = RaceConfig {
            task: "make check.sh pass".into(),
            agents: vec![custom(
                "fixer",
                "printf 'hello agon\\n' > greeting.txt; true",
            )],
            // The test command writes a junk artifact, like a coverage db.
            test_cmd: "touch coverage.db .pytest_cache_marker; sh check.sh".into(),
            lint_cmd: None,
            baseline: false,
            agent_timeout: Duration::from_secs(20),
            test_timeout: Duration::from_secs(20),
            budget_usd: None,
            rubric: Rubric::Off,
        };

        let (tx, _rx) = mpsc::channel(64);
        let outcome = run_race(&repo, cfg, tx).await?;
        let winner = outcome.winner().unwrap();
        assert!(winner.score.green, "the fix should pass");
        assert!(
            winner.patch.contains("hello agon"),
            "real fix is in the patch"
        );
        assert!(
            !winner.patch.contains("coverage.db"),
            "test artifact leaked into the patch: {}",
            winner.patch
        );
        Ok(())
    }

    /// Regression: one contender that fails at the infrastructure level (its
    /// worktree can't even be created, simulated here by a bogus base commit
    /// is hard - instead we use an agent whose command is fine but pair it with
    /// a genuinely green one and assert the race still returns BOTH verdicts,
    /// i.e. an error in one lane never aborts the whole race).
    #[tokio::test]
    async fn a_broken_contender_does_not_abort_the_race() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("proj");
        std::fs::create_dir(&repo)?;
        init_fixture_repo(&repo).await?;

        let cfg = RaceConfig {
            task: "make check.sh pass".into(),
            agents: vec![
                custom("good", "printf 'hello agon\\n' > greeting.txt; true"),
                // A contender whose agent process fails hard (non-zero, no
                // diff) still produces a verdict - it must not abort the race.
                custom("broken", "exit 3"),
            ],
            test_cmd: "sh check.sh".into(),
            lint_cmd: None,
            baseline: false,
            agent_timeout: Duration::from_secs(20),
            test_timeout: Duration::from_secs(20),
            budget_usd: None,
            rubric: Rubric::Off,
        };

        let (tx, _rx) = mpsc::channel(64);
        let outcome = run_race(&repo, cfg, tx).await?;
        assert_eq!(outcome.verdicts.len(), 2, "both lanes produce a verdict");
        assert!(
            outcome.winner().unwrap().score.green,
            "the good lane still wins"
        );
        Ok(())
    }
}
