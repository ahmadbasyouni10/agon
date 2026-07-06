//! Verify / red-team mode: invert the game. Instead of racing to make tests
//! pass, agents race to BREAK the current code — each writes a new test that
//! exposes a bug, edge case, or vulnerability. A test that FAILS against the
//! code is a successful attack. Answers "is this code actually robust?".

use std::path::Path;

use anyhow::{bail, Result};
use tokio::sync::mpsc;

use crate::race::{self, RaceConfig, RaceEvent, Verdict};
use crate::worktree;

/// The prompt every attacker receives, prepended to the shared brief.
pub const ATTACK_BRIEF: &str = "You are RED-TEAMING this code. Add ONE new test \
    that FAILS against the current implementation — expose a bug, an unhandled \
    edge case, or a vulnerability. Do NOT modify the implementation; only add a \
    test. A failing test means you found a real problem.";

/// The outcome of a red-team race.
pub struct VerifyReport {
    /// Was the suite green BEFORE any attacker ran? (If not, there's nothing to
    /// verify — the code already fails its own tests.)
    pub baseline_green: bool,
    /// Attackers who broke the suite (their added test fails), best exploit
    /// first (smallest diff = cleanest reproduction).
    pub breakers: Vec<Verdict>,
    /// Attackers that ran and added a test but did NOT break it — the code held
    /// up against them.
    pub survivors: usize,
    /// Attackers that never ran (crashed or timed out). They tested nothing, so
    /// they count as neither a break nor as the code holding up — tracked
    /// separately so "everyone crashed" can't be reported as robustness.
    pub no_shows: usize,
}

/// Best-effort: does the test output show the harness never actually ran the
/// tests because the code didn't build/compile? Such a "red" is the attacker's
/// broken test, not a bug in the code under test. Deliberately conservative —
/// only strong, unambiguous compile/collection-abort markers — so a genuine
/// failing assertion is never mistaken for a build error.
fn looks_like_build_failure(tail: &str) -> bool {
    let t = tail.to_ascii_lowercase();
    [
        "could not compile",
        "error[e", // rustc error codes, e.g. error[E0425]
        "compilation failed",
        "syntaxerror",         // python
        "modulenotfounderror", // python import
        "cannot find module",  // node
    ]
    .iter()
    .any(|m| t.contains(m))
}

/// Race attackers against the current code. `cfg.task` should be the attack
/// brief (see `ATTACK_BRIEF`); `cfg.baseline` MUST be true so we can tell
/// "already broken" from "an attacker broke it".
pub async fn run_verify(
    repo: &Path,
    cfg: RaceConfig,
    events: mpsc::Sender<RaceEvent>,
) -> Result<VerifyReport> {
    // Probe the baseline BEFORE spawning any attacker: a red baseline means
    // there's nothing to red-team (the code fails its own tests already), and
    // we can say so for the price of one test run instead of a full billing
    // race whose every result we'd have to throw away.
    let base = worktree::head_sha(repo).await?;
    let baseline = race::probe_baseline(repo, &base, &cfg.test_cmd, cfg.test_timeout).await?;
    if !baseline.green {
        bail!(
            "the suite is already RED on HEAD — fix it before red-teaming \
             (verify needs a passing baseline to attribute a break to an attacker)"
        );
    }

    // Baseline holds — now it's worth spending the race. `baseline: false` so we
    // don't pay for a second, identical baseline run inside the race.
    let cfg = RaceConfig {
        baseline: false,
        ..cfg
    };
    let outcome = race::run_race_from_base(repo, &base, cfg, events).await?;

    let mut breakers = Vec::new();
    let mut survivors = 0;
    let mut no_shows = 0;
    for v in outcome.verdicts {
        if !v.score.attempted {
            // Crashed / timed out — tested nothing. Not a break, and NOT
            // evidence the code held up.
            no_shows += 1;
            continue;
        }
        // A genuine break: the attacker added a test (non-empty diff) and the
        // suite went RED with a real failing test. When the runner reports
        // counts, require failed > 0. When it doesn't (exit-code-only runner),
        // fall back to the red exit — UNLESS the output shows the suite never
        // ran (a compile/build error): a test that won't build is the
        // attacker's broken code, not a bug in ours.
        let added_a_test = !v.patch.is_empty();
        let counts_parsed = v.score.passed > 0 || v.score.failed > 0;
        let a_test_actually_failed = if counts_parsed {
            v.score.failed > 0
        } else {
            !looks_like_build_failure(&v.test_tail)
        };
        if !v.score.green && !v.score.empty_suite && added_a_test && a_test_actually_failed {
            breakers.push(v);
        } else {
            survivors += 1;
        }
    }
    let baseline_green = baseline.green;
    // Best exploit first: smallest diff (cleanest repro), then most failures.
    breakers.sort_by(|a, b| {
        a.score
            .diff_lines
            .cmp(&b.score.diff_lines)
            .then(b.score.failed.cmp(&a.score.failed))
    });

    Ok(VerifyReport {
        baseline_green,
        breakers,
        survivors,
        no_shows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentSpec, Contender};
    use std::time::Duration;
    use tokio::process::Command;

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
    async fn a_breaker_is_found_and_a_survivor_counted() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("proj");
        std::fs::create_dir(&repo)?;
        // The suite passes on HEAD (tests.sh exits 0), and check.sh propagates
        // tests.sh's exit code — so a breaker that makes tests.sh fail turns the
        // suite RED.
        std::fs::write(repo.join("check.sh"), "sh tests.sh\n")?;
        std::fs::write(repo.join("tests.sh"), "exit 0\n")?;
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

        let cfg = RaceConfig {
            task: ATTACK_BRIEF.into(),
            agents: vec![
                // "breaker" replaces tests.sh with a failing test → suite RED.
                Contender::plain(AgentSpec::Custom {
                    name: "breaker".into(),
                    command: "printf 'exit 1\\n' > tests.sh; true".into(),
                }),
                // "weak" adds a passing test → code holds up.
                Contender::plain(AgentSpec::Custom {
                    name: "weak".into(),
                    command: "printf 'exit 0\\n' > extra.sh; true".into(),
                }),
            ],
            test_cmd: "sh check.sh".into(),
            lint_cmd: None,
            baseline: true,
            agent_timeout: Duration::from_secs(20),
            test_timeout: Duration::from_secs(20),
            budget_usd: None,
        };
        let (tx, _rx) = mpsc::channel(64);
        let report = run_verify(&repo, cfg, tx).await?;
        assert!(report.baseline_green, "suite starts green");
        assert_eq!(report.breakers.len(), 1);
        assert_eq!(report.breakers[0].agent, "breaker");
        assert_eq!(report.survivors, 1);
        assert_eq!(report.no_shows, 0);
        Ok(())
    }

    #[test]
    fn build_failures_are_not_counted_as_exploits() {
        assert!(looks_like_build_failure(
            "error[E0425]: cannot find value `x` in this scope"
        ));
        assert!(looks_like_build_failure("SyntaxError: invalid syntax"));
        assert!(looks_like_build_failure("error: could not compile `demo`"));
        // A genuine failing assertion is NOT a build failure.
        assert!(!looks_like_build_failure(
            "assertion `left == right` failed\n  left: 2\n right: 3"
        ));
        assert!(!looks_like_build_failure("FAILED (1 failed, 3 passed)"));
    }
}
