//! Guided contributor exercises. Implemented so you can read the diff and
//! compare against the real engine (`judge`, `agent`, `feedback`).

/// Exercise 1: pytest summary line -> (passed, failed). Missing counts are 0.
pub fn parse_pytest_counts(output: &str) -> Option<(u32, u32)> {
    for line in output.lines() {
        let t = line.trim().trim_matches('=').trim();
        if !t.contains(" in ") {
            continue;
        }
        if !(t.contains(" passed") || t.contains(" failed") || t.contains(" error")) {
            continue;
        }
        let mut passed = 0u32;
        let mut failed = 0u32;
        let mut saw = false;
        for part in t.split(',') {
            let tokens: Vec<&str> = part.split_whitespace().collect();
            for w in tokens.windows(2) {
                let label = w[1].trim_end_matches(|c: char| !c.is_ascii_alphabetic());
                let Ok(n) = w[0].parse::<u32>() else {
                    continue;
                };
                if label == "passed" {
                    passed = n;
                    saw = true;
                } else if label == "failed" {
                    failed = n;
                    saw = true;
                }
            }
        }
        if saw {
            return Some((passed, failed));
        }
    }
    None
}

/// Exercise 2: does this env var name look like a secret?
pub fn is_sensitive_env_var(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    !upper.ends_with("_PUBLIC")
        && ["API_KEY", "SECRET", "TOKEN", "PASSWORD"]
            .iter()
            .any(|needle| upper.contains(needle))
}

/// Exercise 3: rematch prompt for the next evolve round.
pub fn build_rematch_prompt(task: &str, best_patch: &str, failing_tail: &str) -> String {
    let mut prompt = format!("{task}\n\nA previous attempt did not fully pass the tests.");
    if !best_patch.is_empty() {
        prompt.push_str("\n\nBest attempt so far:\n\n```diff\n");
        prompt.push_str(best_patch);
        prompt.push_str("```\n");
    }
    prompt.push_str("\nThe test run ended with:\n\n```\n");
    prompt.push_str(failing_tail);
    prompt.push_str("```\n\nProduce a BETTER attempt that fixes the remaining failures.");
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pytest_both_counts() {
        let out = "collected 4 items\n\n========== 3 passed, 1 failed in 0.12s ==========\n";
        assert_eq!(parse_pytest_counts(out), Some((3, 1)));
    }

    #[test]
    fn pytest_passed_only_means_zero_failed() {
        let out = "========== 5 passed in 0.03s ==========\n";
        assert_eq!(parse_pytest_counts(out), Some((5, 0)));
    }

    #[test]
    fn pytest_failed_only_means_zero_passed() {
        let out = "========== 2 failed, 1 error in 0.50s ==========\n";
        assert_eq!(parse_pytest_counts(out), Some((0, 2)));
    }

    #[test]
    fn not_pytest_is_none() {
        assert_eq!(
            parse_pytest_counts("test result: ok. 2 passed; 0 failed;"),
            None
        );
    }

    #[test]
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
    fn leaves_normal_and_public_vars_alone() {
        for name in ["HOME", "PATH", "EDITOR", "STRIPE_TOKEN_PUBLIC"] {
            assert!(!is_sensitive_env_var(name), "{name} should survive");
        }
    }

    #[test]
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
    fn round_one_has_no_empty_patch_section() {
        let p = build_rematch_prompt("fix it", "", "boom");
        assert!(
            !p.contains("```diff"),
            "no diff fence when there is no patch"
        );
        assert!(p.contains("fix it") && p.contains("boom"));
    }
}
