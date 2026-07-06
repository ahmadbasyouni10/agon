//! Synthesis (idea-fusion): after a race, a synthesizer agent reads every
//! attempt's diff and forges ONE merged solution. It replaces the winner ONLY
//! if the deterministic judge says it's actually better — a frankenpatch that
//! regresses is discarded. (Mixture-of-agents for code: an ensemble that keeps
//! the best of each attempt often beats any single one.)

use std::path::Path;

use anyhow::Result;
use tokio::sync::mpsc;

use crate::agent::Contender;
use crate::judge;
use crate::race::{self, RaceConfig, RaceEvent, RaceOutcome, Verdict};

/// Run synthesis over a finished race. Returns `Some(verdict)` ONLY if the
/// merged solution beats the current winner; `None` if there's nothing to fuse
/// or it didn't improve on what the race already found.
pub async fn run_synthesis(
    repo: &Path,
    cfg: &RaceConfig,
    outcome: &RaceOutcome,
    synthesizer: &Contender,
) -> Result<Option<Verdict>> {
    // Need at least two real attempts (with diffs) to have ideas to combine.
    let contributors: Vec<&Verdict> = outcome
        .verdicts
        .iter()
        .filter(|v| v.score.attempted && !v.patch.is_empty())
        .collect();
    if contributors.len() < 2 {
        return Ok(None);
    }

    let prompt = build_prompt(&cfg.task, &contributors);
    let run_id = format!("{}-synth", std::process::id());
    let wt_path = race::runs_dir()?.join(&run_id);
    let branch = format!("agon/synth-{}", std::process::id());

    // A throwaway event channel — the CLI prints synthesis's own one-liner, so
    // these progress events are dropped (all sends are best-effort `.ok()`).
    let (tx, _rx) = mpsc::channel::<RaceEvent>(16);
    let mut verdict = race::attempt_and_judge(
        repo,
        &outcome.base,
        synthesizer,
        &prompt,
        cfg,
        &wt_path,
        &branch,
        &tx,
    )
    .await?;
    verdict.agent = "synthesis".to_string();

    // Keep it only if it genuinely beats the race winner.
    let better = match outcome.winner() {
        Some(w) => judge::cmp_scores(&verdict.score, &w.score) == std::cmp::Ordering::Less,
        None => true,
    };
    Ok(better.then_some(verdict))
}

/// The fusion prompt: the task + every attempt's diff and result.
fn build_prompt(task: &str, contributors: &[&Verdict]) -> String {
    let mut p = format!(
        "Several agents attempted the SAME task. Merge their best ideas into ONE \
         superior solution, fixing what each got wrong. Apply it directly to the files.\n\n\
         TASK:\n{task}\n\nATTEMPTS:\n"
    );
    for v in contributors {
        p.push_str(&format!(
            "\n=== {} ({}) ===\n```diff\n{}```\n",
            v.agent, v.explanation, v.patch
        ));
    }
    p.push_str(
        "\nProduce the single best combined solution. Keep only what makes the tests pass \
         and the code clean; discard the rest.",
    );
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentSpec;
    use crate::judge::Score;

    fn verdict(agent: &str, patch: &str, green: bool) -> Verdict {
        Verdict {
            agent: agent.into(),
            score: Score {
                attempted: true,
                green,
                empty_suite: false,
                modified_tests: false,
                passed: if green { 1 } else { 0 },
                failed: if green { 0 } else { 1 },
                lint_warnings: 0,
                diff_lines: 3,
                duration_ms: 100,
            },
            explanation: "x".into(),
            patch: patch.into(),
            test_tail: String::new(),
            cost_usd: None,
        }
    }

    #[test]
    fn prompt_carries_task_and_every_attempt() {
        let a = verdict("claude", "--- a\n+alpha\n", false);
        let b = verdict("qwen", "--- b\n+bravo\n", false);
        let p = build_prompt("fix it", &[&a, &b]);
        assert!(p.contains("fix it"));
        assert!(p.contains("+alpha") && p.contains("+bravo"));
        assert!(p.contains("claude") && p.contains("qwen"));
    }

    /// End-to-end: two agents each write half the answer; a synthesizer that
    /// combines them into the full answer must WIN and be returned.
    #[tokio::test]
    async fn synthesis_that_beats_the_winner_is_returned() -> Result<()> {
        use tokio::process::Command;
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("proj");
        std::fs::create_dir(&repo)?;
        std::fs::write(repo.join("out.txt"), "start\n")?;
        // Green requires BOTH lines; each racer writes only one → both RED.
        std::fs::write(
            repo.join("check.sh"),
            "grep -q alpha out.txt && grep -q bravo out.txt && echo ok || exit 1\n",
        )?;
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["add", "-A"],
            vec![
                "-c",
                "user.email=t@a.dev",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "-m",
                "i",
            ],
        ] {
            Command::new("git")
                .current_dir(&repo)
                .args(&args)
                .status()
                .await?;
        }

        let cfg = RaceConfig {
            task: "make check.sh pass".into(),
            agents: vec![
                Contender::plain(AgentSpec::Custom {
                    name: "half-a".into(),
                    command: "printf 'alpha\\n' >> out.txt; true".into(),
                }),
                Contender::plain(AgentSpec::Custom {
                    name: "half-b".into(),
                    command: "printf 'bravo\\n' >> out.txt; true".into(),
                }),
            ],
            test_cmd: "sh check.sh".into(),
            lint_cmd: None,
            baseline: false,
            agent_timeout: std::time::Duration::from_secs(20),
            test_timeout: std::time::Duration::from_secs(20),
            budget_usd: None,
        };
        let (tx, _rx) = mpsc::channel(64);
        let outcome = race::run_race(&repo, cfg.clone(), tx).await?;
        assert!(
            !outcome.winner().unwrap().score.green,
            "both racers RED alone"
        );

        // The synthesizer writes BOTH lines — it should go green and win.
        let synthesizer = Contender::plain(AgentSpec::Custom {
            name: "synth".into(),
            command: "printf 'alpha\\nbravo\\n' >> out.txt; true".into(),
        });
        let merged = run_synthesis(&repo, &cfg, &outcome, &synthesizer)
            .await?
            .expect("synthesis should beat two RED halves");
        assert_eq!(merged.agent, "synthesis");
        assert!(merged.score.green, "the merged solution passes");
        Ok(())
    }
}
