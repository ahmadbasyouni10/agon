//! Guided contributor exercises - three functions left as `todo!()`.
//!
//! A friendly on-ramp for learning the codebase: each is a small, real
//! improvement with a pre-written test (marked `#[ignore]` so `cargo test`
//! stays green until you start). To work on one:
//!
//! ```text
//! cargo test exercises -- --ignored        # run ONLY the exercise tests
//! ```
//!
//! Implement until it passes, remove the `#[ignore]`, then wire it into the
//! engine as noted on each function. `todo!()` compiles but panics if called,
//! which is why nothing on the main race path depends on these yet.

/// EXERCISE 1 - pytest parser (difficulty: warm-up, ~15 lines)
///
/// The judge currently parses only cargo output; make Agon useful on Python
/// repos. pytest ends its run with a summary line like:
///
/// ```text
/// ========== 3 passed, 1 failed in 0.12s ==========
/// ========== 5 passed in 0.03s ==========
/// ========== 2 failed, 1 error in 0.50s ==========
/// ```
///
/// Return `Some((passed, failed))` if any such line exists (missing counts are
/// 0), `None` otherwise. Study `judge::labeled_count` first - same idea, but
/// pytest separates with commas and pads with `=`, so you must adapt, not
/// copy. Wire-in step (after tests pass): call this from `judge::run_tests`
/// as a fallback when `parse_cargo_counts` returns `None`.
pub fn parse_pytest_counts(output: &str) -> Option<(u32, u32)> {
    let _ = output;
    todo!("Exercise 1 - see the doc comment above this function")
}

/// EXERCISE 2 - generalize the env scrub (difficulty: easy, teaches iterators)
///
/// The engine now has `agent::is_sensitive_env_var`. Write yours here without
/// peeking, then diff. Secrets travel
/// under many names. Decide whether `name` looks sensitive: case-insensitive,
/// return true when it contains "API_KEY", "SECRET", "TOKEN", or "PASSWORD",
/// EXCEPT names ending in "_PUBLIC" (e.g. `STRIPE_TOKEN_PUBLIC` is fine).
/// Aim for iterator style (`.any(...)`), not a pile of `if`s. Wire-in step:
/// in `agent::run_cli`, scrub every var of `std::env::vars()` whose name
/// matches, instead of just the fixed list.
pub fn is_sensitive_env_var(name: &str) -> bool {
    let _ = name;
    todo!("Exercise 2 - see the doc comment above this function")
}

/// EXERCISE 3 - the rematch prompt (difficulty: medium)
///
/// UPDATE: the loop got built and needed a working prompt, so a reference
/// implementation now exists in `feedback.rs`. DO NOT read it first. Write
/// yours here, make the tests pass, THEN diff against `feedback::rematch_prompt`
/// - if yours reads better, swap it into the loop and rerun the evolve tests.
///
/// The evolutionary loop needs a prompt that tells the next generation what
/// the best attempt so far was and where it still fails. Build it from parts:
///
/// - the original `task`
/// - `best_patch`: the current winner's diff (may be empty on round 1  -
///   omit that whole section then, don't print an empty header)
/// - `failing_tail`: the tail of the failing test output (the evidence)
///
/// Requirements the tests check: contains the task; contains the patch inside
/// a ```diff fenced block (only when non-empty); contains the failing output;
/// ends with an instruction to produce a BETTER attempt that fixes the
/// remaining failures. Exact wording is yours - you're designing the actual
/// prompt Agon will use. `String::push_str` or `format!` - your call.
pub fn build_rematch_prompt(task: &str, best_patch: &str, failing_tail: &str) -> String {
    let _ = (task, best_patch, failing_tail);
    todo!("Exercise 3 - see the doc comment above this function")
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- Exercise 1 ----

    #[test]
    #[ignore = "Exercise 1: implement parse_pytest_counts, then remove this line"]
    fn pytest_both_counts() {
        let out = "collected 4 items\n\n========== 3 passed, 1 failed in 0.12s ==========\n";
        assert_eq!(parse_pytest_counts(out), Some((3, 1)));
    }

    #[test]
    #[ignore = "Exercise 1: implement parse_pytest_counts, then remove this line"]
    fn pytest_passed_only_means_zero_failed() {
        let out = "========== 5 passed in 0.03s ==========\n";
        assert_eq!(parse_pytest_counts(out), Some((5, 0)));
    }

    #[test]
    #[ignore = "Exercise 1: implement parse_pytest_counts, then remove this line"]
    fn pytest_failed_only_means_zero_passed() {
        let out = "========== 2 failed, 1 error in 0.50s ==========\n";
        assert_eq!(parse_pytest_counts(out), Some((0, 2)));
    }

    #[test]
    #[ignore = "Exercise 1: implement parse_pytest_counts, then remove this line"]
    fn not_pytest_is_none() {
        assert_eq!(
            parse_pytest_counts("test result: ok. 2 passed; 0 failed;"),
            None
        );
    }

    // ---- Exercise 2 ----

    #[test]
    #[ignore = "Exercise 2: implement is_sensitive_env_var, then remove this line"]
    fn flags_secrets_case_insensitively() {
        for name in [
            "ANTHROPIC_API_KEY",
            "openai_api_key",
            "GH_TOKEN",
            "DbPassword",
            "MY_SECRET_SAUCE",
        ] {
            assert!(is_sensitive_env_var(name), "{name} should be scrubbed");
        }
    }

    #[test]
    #[ignore = "Exercise 2: implement is_sensitive_env_var, then remove this line"]
    fn leaves_normal_and_public_vars_alone() {
        for name in ["HOME", "PATH", "EDITOR", "STRIPE_TOKEN_PUBLIC"] {
            assert!(!is_sensitive_env_var(name), "{name} should survive");
        }
    }

    // ---- Exercise 3 ----

    #[test]
    #[ignore = "Exercise 3: implement build_rematch_prompt, then remove this line"]
    fn rematch_prompt_carries_all_evidence() {
        let p = build_rematch_prompt(
            "fix the date parser",
            "--- a/src/parse.rs\n+++ b/src/parse.rs\n",
            "test parse::iso ... FAILED",
        );
        assert!(p.contains("fix the date parser"));
        assert!(p.contains("```diff"));
        assert!(p.contains("+++ b/src/parse.rs"));
        assert!(p.contains("FAILED"));
    }

    #[test]
    #[ignore = "Exercise 3: implement build_rematch_prompt, then remove this line"]
    fn round_one_has_no_empty_patch_section() {
        let p = build_rematch_prompt("fix it", "", "boom");
        assert!(
            !p.contains("```diff"),
            "no diff fence when there is no patch"
        );
        assert!(p.contains("fix it") && p.contains("boom"));
    }
}
