//! Feedback between generations — the evolutionary pressure.
//!
//! A plain retry loop (Ralph-style) has a known weakness: one agent stubbornly
//! re-attempting the same broken idea with no new information. Agon's answer
//! is *selection with evidence*: every round after the first, agents receive
//! the best attempt so far AND the exact test failure it still produces. Fresh
//! context + hard evidence + competition — that's the whole Phase-4 thesis.
//!
//! NOTE for Ahmad: Exercise 3 in `exercises.rs` asks you to design this same
//! prompt yourself. Write yours WITHOUT reading this file first, then compare —
//! and if yours reads better, swap it in here. Prompt design is product design.

use crate::race::Verdict;

/// Build the task text for round `round` (2+), given the best verdict so far.
///
/// The winner's patch is quoted in a ```diff fence (models treat fenced diffs
/// as ground truth to build on), and the failing test output is quoted raw —
/// evidence beats description. If the best attempt changed nothing (all
/// agents crashed in round 1), we fall back to just re-stating the task with
/// the failure evidence we have.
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
                passed: 3,
                failed: 1,
                lint_warnings: 0,
                diff_lines: 4,
                duration_ms: 1000,
            },
            explanation: String::new(),
            patch: patch.into(),
            test_tail: tail.into(),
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
