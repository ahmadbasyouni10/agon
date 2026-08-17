//! Rematch prompts for later evolve rounds.
//!
//! A plain retry just tries the same idea again. After round 1 we hand agents
//! the best patch so far plus the exact test failure it still produces.

use crate::race::Verdict;

/// Build the task text for round `round` (2+), given the best verdict so far.
///
/// Winner's patch goes in a ```diff fence; failing test output is quoted raw.
/// If the best attempt changed nothing, restate the task with whatever evidence we have.
pub fn rematch_prompt(original_task: &str, best: &Verdict, round: u32) -> String {
    let mut prompt = format!(
        "{original_task}\n\n\
         This is attempt round {round}. A previous agent already tried this task."
    );

    if best.patch.is_empty() {
        prompt.push_str("\nIts attempt changed no files.");
    } else {
        prompt.push_str(&format!(
            "\nIts attempt (the best so far, from `{agent}`) was:\n\n```diff\n{patch}```\n",
            agent = best.agent,
            patch = best.patch,
        ));
    }

    prompt.push_str(&format!(
        "\nThat attempt did NOT fully pass the test suite. The test run ended with:\n\n\
         ```\n{tail}\n```\n\n\
         Produce a BETTER solution: keep whatever the previous attempt got right, \
         fix what the failing output proves is still wrong, and do not repeat its mistake.",
        tail = best.test_tail,
    ));

    prompt
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::judge::Score;

    fn verdict(patch: &str, tail: &str) -> Verdict {
        Verdict {
            agent: "claude".into(),
            score: Score {
                attempted: true,
                green: false,
                empty_suite: false,
                modified_tests: false,
                passed: 3,
                failed: 1,
                lint_warnings: 0,
                diff_lines: 4,
                duration_ms: 1000,
            },
            explanation: String::new(),
            patch: patch.into(),
            test_tail: tail.into(),
            cost_usd: None,
        }
    }

    #[test]
    fn rematch_carries_task_patch_and_failure() {
        let v = verdict("--- a/x.rs\n+++ b/x.rs\n", "test iso ... FAILED");
        let p = rematch_prompt("fix the date parser", &v, 2);
        assert!(p.contains("fix the date parser"));
        assert!(p.contains("```diff"));
        assert!(p.contains("+++ b/x.rs"));
        assert!(p.contains("FAILED"));
        assert!(p.contains("round 2"));
    }

    #[test]
    fn empty_patch_gets_no_diff_fence() {
        let v = verdict("", "boom");
        let p = rematch_prompt("fix it", &v, 3);
        assert!(!p.contains("```diff"));
        assert!(p.contains("changed no files"));
        assert!(p.contains("boom"));
    }
}
