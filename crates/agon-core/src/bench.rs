//! Bench mode: run a gauntlet of tasks across your agents on THIS repo, then
//! report which model actually wins here — the leaderboard grown into a
//! decision tool ("on this codebase, claude wins refactors, qwen is fine for
//! docs"). You supply the tasks; agon races each and aggregates the results.

use std::collections::BTreeMap;

use crate::race::RaceOutcome;

/// One agent's record across the gauntlet.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BenchTally {
    pub agent: String,
    /// Tasks this agent won (ranked first).
    pub wins: u32,
    /// Tasks this agent got GREEN on (whether or not it won).
    pub greens: u32,
    /// Tasks this agent competed in.
    pub races: u32,
}

/// The aggregate report over a gauntlet of tasks.
#[derive(Debug, serde::Serialize)]
pub struct BenchReport {
    pub tasks_run: usize,
    /// Per-agent tallies, best (most wins, then most greens) first.
    pub tallies: Vec<BenchTally>,
}

/// Aggregate one race-outcome per task into a per-agent report.
pub fn tally(outcomes: &[RaceOutcome]) -> BenchReport {
    let mut m: BTreeMap<String, BenchTally> = BTreeMap::new();
    let ensure = |m: &mut BTreeMap<String, BenchTally>, agent: &str| {
        m.entry(agent.to_string()).or_insert_with(|| BenchTally {
            agent: agent.to_string(),
            wins: 0,
            greens: 0,
            races: 0,
        });
    };

    for outcome in outcomes {
        if let Some(w) = outcome.winner() {
            // A "win" requires an actually-verified GREEN, not merely ranking
            // first: `winner()` is the least-bad verdict, which on a task nobody
            // passed is a red or crashed attempt. Crediting that would let an
            // agent that never passed anything top the board.
            if w.score.green && !w.score.empty_suite {
                ensure(&mut m, &w.agent);
                m.get_mut(&w.agent).unwrap().wins += 1;
            }
        }
        for v in &outcome.verdicts {
            ensure(&mut m, &v.agent);
            let t = m.get_mut(&v.agent).unwrap();
            t.races += 1;
            if v.score.green && !v.score.empty_suite {
                t.greens += 1;
            }
        }
    }

    let mut tallies: Vec<BenchTally> = m.into_values().collect();
    tallies.sort_by(|a, b| b.wins.cmp(&a.wins).then(b.greens.cmp(&a.greens)));
    BenchReport {
        tasks_run: outcomes.len(),
        tallies,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::judge::Score;
    use crate::race::{Baseline, Verdict};

    fn score(green: bool) -> Score {
        Score {
            attempted: true,
            green,
            empty_suite: false,
            modified_tests: false,
            passed: if green { 1 } else { 0 },
            failed: if green { 0 } else { 1 },
            lint_warnings: 0,
            diff_lines: 5,
            duration_ms: 10,
        }
    }

    fn verdict(agent: &str, green: bool) -> Verdict {
        Verdict {
            agent: agent.into(),
            score: score(green),
            explanation: String::new(),
            patch: "x".into(),
            test_tail: String::new(),
            cost_usd: None,
        }
    }

    fn outcome(verdicts: Vec<Verdict>) -> RaceOutcome {
        RaceOutcome {
            base: "abc".into(),
            baseline: Some(Baseline {
                green: false,
                passed: 0,
                failed: 1,
            }),
            verdicts,
        }
    }

    #[test]
    fn tally_counts_wins_greens_and_races() {
        // Task 1: claude green (wins), qwen red. Task 2: claude green (wins), qwen green.
        let outcomes = vec![
            outcome(vec![verdict("claude", true), verdict("qwen", false)]),
            outcome(vec![verdict("claude", true), verdict("qwen", true)]),
        ];
        let report = tally(&outcomes);
        assert_eq!(report.tasks_run, 2);
        let claude = report.tallies.iter().find(|t| t.agent == "claude").unwrap();
        let qwen = report.tallies.iter().find(|t| t.agent == "qwen").unwrap();
        assert_eq!(claude.wins, 2);
        assert_eq!(claude.greens, 2);
        assert_eq!(claude.races, 2);
        assert_eq!(qwen.wins, 0);
        assert_eq!(qwen.greens, 1);
        assert_eq!(qwen.races, 2);
        // Best-first ordering: claude leads.
        assert_eq!(report.tallies[0].agent, "claude");
    }

    #[test]
    fn a_task_nobody_passed_credits_no_win() {
        // Both red: winner() is the least-bad verdict, but nobody actually
        // passed, so no win is credited — only races (and zero greens).
        let outcomes = vec![outcome(vec![
            verdict("claude", false),
            verdict("qwen", false),
        ])];
        let report = tally(&outcomes);
        let claude = report.tallies.iter().find(|t| t.agent == "claude").unwrap();
        assert_eq!(claude.wins, 0, "a red 'winner' is not a win");
        assert_eq!(claude.greens, 0);
        assert_eq!(claude.races, 1);
    }
}
