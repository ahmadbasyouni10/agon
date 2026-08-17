//! Multi-round races: keep competing until tests go green or a guardrail fires.
//!
//! Each later round's task is rebuilt by `feedback::rematch_prompt` from the
//! best attempt so far. Stops on green, max rounds, plateau, or dollar budget.

use std::path::Path;

use anyhow::Result;
use tokio::sync::mpsc;

use crate::feedback;
use crate::judge;
use crate::race::{self, RaceConfig, RaceEvent, RaceOutcome};

/// Multi-round settings on top of a single race's config.
#[derive(Debug, Clone)]
pub struct EvolveConfig {
    pub race: RaceConfig,
    /// Hard cap on rounds. 1 = a plain race.
    pub max_rounds: u32,
    /// Stop after two consecutive rounds with no improvement.
    pub stop_on_plateau: bool,
}

/// Why the loop stopped.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub enum StopReason {
    /// A contender went green.
    Green,
    /// Round budget exhausted.
    MaxRounds,
    /// Two consecutive rounds without improvement.
    Plateau,
    /// The dollar budget (`--budget`) was reached.
    Budget,
}

/// Result of a multi-round run.
#[derive(Debug, serde::Serialize)]
pub struct EvolveOutcome {
    /// Every round's outcome, in order. `best` may come from an earlier round:
    /// a later generation can regress, and we keep the better ancestor.
    pub rounds: Vec<RaceOutcome>,
    /// Index into `rounds` of the overall best verdict (verdicts are sorted best-first).
    pub best_round: usize,
    pub reason: StopReason,
}

impl EvolveOutcome {
    /// The single best verdict across all rounds.
    pub fn best(&self) -> Option<&race::Verdict> {
        self.rounds.get(self.best_round)?.verdicts.first()
    }
}

/// Run up to `max_rounds` races, feeding each round's best attempt into the
/// next round's prompts. Emits the same `RaceEvent` stream as a single race,
/// bracketed by `RoundStarted`/`RoundEnded` markers.
pub async fn run_generations(
    repo: &Path,
    cfg: EvolveConfig,
    events: mpsc::Sender<RaceEvent>,
) -> Result<EvolveOutcome> {
    let original_task = cfg.race.task.clone();
    let mut rounds: Vec<RaceOutcome> = Vec::new();
    let mut best_round: usize = 0;
    let mut stale_rounds: u32 = 0;

    for round in 1..=cfg.max_rounds {
        events
            .send(RaceEvent::RoundStarted {
                round,
                of: cfg.max_rounds,
            })
            .await
            .ok();

        // Round 1 uses the user's task; later rounds use the rematch prompt.
        // Baseline tests run once: the base commit does not change.
        let mut race_cfg = cfg.race.clone();
        race_cfg.baseline = cfg.race.baseline && round == 1;
        if round > 1 {
            // Safe: rounds is non-empty after round 1, and every race has verdicts.
            let best = rounds[best_round]
                .verdicts
                .first()
                .expect("a finished race always has verdicts");
            race_cfg.task = feedback::rematch_prompt(&original_task, best, round);
        }

        let outcome = race::run_race(repo, race_cfg, events.clone()).await?;

        // Across rounds, not just the latest. cmp_quality: being a few ms faster
        // with the same wrong answer is not progress and must not reset the plateau.
        let improved = match (
            outcome.winner(),
            rounds.get(best_round).and_then(|r| r.winner()),
        ) {
            (Some(new), Some(old)) => {
                judge::cmp_quality(&new.score, &old.score) == std::cmp::Ordering::Less
            }
            (Some(_), None) => true,
            (None, _) => false,
        };

        let round_best_summary = outcome
            .winner()
            .map(|w| format!("{} - {}", w.agent, w.explanation))
            .unwrap_or_else(|| "no verdicts".to_string());
        events
            .send(RaceEvent::RoundEnded {
                round,
                best: round_best_summary,
            })
            .await
            .ok();

        let round_ix = rounds.len();
        let round_went_green = outcome.winner().map(|w| w.score.green).unwrap_or(false);
        rounds.push(outcome);
        if improved {
            best_round = round_ix;
            stale_rounds = 0;
        } else {
            stale_rounds += 1;
        }

        if round_went_green {
            return Ok(EvolveOutcome {
                rounds,
                best_round,
                reason: StopReason::Green,
            });
        }
        if cfg.stop_on_plateau && stale_rounds >= 2 {
            return Ok(EvolveOutcome {
                rounds,
                best_round,
                reason: StopReason::Plateau,
            });
        }
        // Cost is only known after a round, so the cap is per-round. Agents in
        // a round run in parallel and can't be halted mid-flight.
        if let Some(budget) = cfg.race.budget_usd {
            let spent: f64 = rounds.iter().map(|r| r.spent_usd()).sum();
            if spent >= budget {
                return Ok(EvolveOutcome {
                    rounds,
                    best_round,
                    reason: StopReason::Budget,
                });
            }
        }
    }

    Ok(EvolveOutcome {
        rounds,
        best_round,
        reason: StopReason::MaxRounds,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentSpec, Contender};
    use crate::rubric::Rubric;

    fn custom(name: &str, command: &str) -> Contender {
        Contender::plain(AgentSpec::Custom {
            name: name.into(),
            command: command.into(),
        })
    }
    use std::time::Duration;
    use tokio::process::Command;

    async fn git(dir: &Path, args: &[&str]) -> Result<()> {
        let status = Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .await?;
        anyhow::ensure!(status.success(), "git {args:?} failed");
        Ok(())
    }

    /// Fixture where success needs the feedback loop: check.sh wants two lines
    /// in secret.txt. The agent always writes line 1; it can only learn line 2
    /// from the failing output quoted in the rematch prompt.
    async fn init_loop_fixture(dir: &Path) -> Result<()> {
        std::fs::write(dir.join("secret.txt"), "wrong\n")?;
        std::fs::write(
            dir.join("check.sh"),
            r#"grep -q '^alpha$' secret.txt || { echo 'HINT: first line must be alpha'; exit 1; }
grep -q '^bravo$' secret.txt || { echo 'HINT: second line must be bravo'; exit 1; }
echo PASS
"#,
        )?;
        // Always writes alpha; adds bravo only if the rematch prompt has the hint.
        std::fs::write(
            dir.join("agent.sh"),
            r#"#!/bin/sh
task="$1"
printf 'alpha\n' > secret.txt
case "$task" in
  *bravo*) printf 'bravo\n' >> secret.txt ;;
esac
"#,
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

    #[tokio::test]
    async fn evidence_flows_between_generations_until_green() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("proj");
        std::fs::create_dir(&repo)?;
        init_loop_fixture(&repo).await?;

        let cfg = EvolveConfig {
            race: RaceConfig {
                task: "make check.sh pass".into(),
                agents: vec![custom("learner", "sh agent.sh")],
                test_cmd: "sh check.sh".into(),
                lint_cmd: None,
                baseline: true,
                agent_timeout: Duration::from_secs(20),
                test_timeout: Duration::from_secs(20),
                budget_usd: None,
                rubric: Rubric::Off,
            },
            max_rounds: 4,
            stop_on_plateau: true,
        };

        let (tx, mut rx) = mpsc::channel(256);
        let outcome = run_generations(&repo, cfg, tx).await?;

        assert_eq!(outcome.reason, StopReason::Green);
        assert_eq!(outcome.rounds.len(), 2, "round 1 red, round 2 green");
        assert!(!outcome.rounds[0].winner().unwrap().score.green);
        assert!(outcome.best().unwrap().score.green);
        assert!(outcome.best().unwrap().patch.contains("bravo"));

        let mut markers = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let RaceEvent::RoundStarted { round, .. } = ev {
                markers.push(round);
            }
        }
        assert_eq!(markers, vec![1, 2]);
        Ok(())
    }

    #[tokio::test]
    async fn plateau_stops_a_hopeless_loop() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("proj");
        std::fs::create_dir(&repo)?;
        init_loop_fixture(&repo).await?;

        let cfg = EvolveConfig {
            race: RaceConfig {
                task: "make check.sh pass".into(),
                // Never learns: same wrong answer every round.
                agents: vec![custom("stubborn", "printf 'nope\\n' > secret.txt; true")],
                test_cmd: "sh check.sh".into(),
                lint_cmd: None,
                baseline: false,
                agent_timeout: Duration::from_secs(20),
                test_timeout: Duration::from_secs(20),
                budget_usd: None,
                rubric: Rubric::Off,
            },
            max_rounds: 10,
            stop_on_plateau: true,
        };

        let (tx, _rx) = mpsc::channel(256);
        let outcome = run_generations(&repo, cfg, tx).await?;

        // Round 1 sets the best; 2 and 3 tie it, so plateau fires before max_rounds.
        assert_eq!(outcome.reason, StopReason::Plateau);
        assert_eq!(outcome.rounds.len(), 3);
        Ok(())
    }

    #[tokio::test]
    async fn budget_stops_the_loop_after_the_cap_is_reached() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("proj");
        std::fs::create_dir(&repo)?;
        std::fs::write(repo.join("check.sh"), "exit 1\n")?;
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

        let cfg = EvolveConfig {
            race: RaceConfig {
                task: "never passes".into(),
                // Each attempt "costs" $1 (total_cost_usd trailer) and writes a file.
                agents: vec![custom(
                    "spender",
                    "printf 'try\\n' > out.txt; echo '{\"total_cost_usd\": 1.0}'; true",
                )],
                test_cmd: "sh check.sh".into(),
                lint_cmd: None,
                baseline: false,
                agent_timeout: Duration::from_secs(20),
                test_timeout: Duration::from_secs(20),
                budget_usd: Some(0.5), // one round ($1) already blows the cap
                rubric: Rubric::Off,
            },
            max_rounds: 10,
            stop_on_plateau: false, // isolate budget stop from plateau
        };

        let (tx, _rx) = mpsc::channel(256);
        let outcome = run_generations(&repo, cfg, tx).await?;

        assert_eq!(outcome.reason, StopReason::Budget);
        assert_eq!(
            outcome.rounds.len(),
            1,
            "stops after the first over-budget round"
        );
        assert!(outcome.rounds[0].spent_usd() >= 1.0, "cost was captured");
        Ok(())
    }
}
