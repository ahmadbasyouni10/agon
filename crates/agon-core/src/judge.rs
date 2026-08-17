//! Test-execution-first scoring. An LLM never overrides a hard test result.
//!
//! Run the repo's real test command in each worktree, then rank with a
//! published ordering so a verdict is reproducible.

use std::cmp::Ordering;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::process::Command;

/// The result of running the test command once in one worktree.
#[derive(Debug)]
pub struct TestReport {
    /// Did the command exit 0? This is the universal signal that works for any
    /// test runner, even ones we can't parse.
    pub exit_ok: bool,
    /// Parsed `(passed, failed)` counts when the output format is one we
    /// understand (cargo, jest/mocha, go, JUnit XML); unrecognized runners fall
    /// back to the exit code alone. See `parse_test_counts`.
    pub counts: Option<(u32, u32)>,
    /// Last chunk of output - the evidence quoted in verdicts and (in multi-round mode)
    /// fed back into the next generation's prompts.
    pub tail: String,
    pub duration: Duration,
}

/// Build a `sh -c <cmd>` command that runs agent-authored code safely: keys
/// scrubbed (the test/build code is untrusted - same rule as spawning the
/// agent itself), its own process group so a timeout kills the whole tree,
/// no stdin, piped output, kill-on-drop.
fn sandboxed_sh(cmd: &str, workdir: &Path) -> Command {
    let mut command = Command::new("sh");
    command
        .args(["-c", cmd])
        .current_dir(workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    for (k, _) in std::env::vars() {
        if crate::agent::is_sensitive_env_var(&k) {
            command.env_remove(&k);
        }
    }
    command
}

/// Run `test_cmd` (a shell command, e.g. `cargo test` or `sh check.sh`) inside
/// `workdir` with a hard timeout.
pub async fn run_tests(test_cmd: &str, workdir: &Path, timeout: Duration) -> Result<TestReport> {
    let started = std::time::Instant::now();
    let child = sandboxed_sh(test_cmd, workdir)
        .spawn()
        .with_context(|| format!("could not spawn test command: {test_cmd}"))?;
    let pgid = child.id();
    if let Some(pgid) = pgid {
        crate::cleanup::register_group(pgid);
    }

    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        // A test suite that never finishes is a failing test suite. Reap the
        // whole group first - a hung `cargo test` leaves a live test binary.
        Err(_elapsed) => {
            if let Some(pgid) = pgid {
                crate::agent::kill_process_group(pgid);
                crate::cleanup::unregister_group(pgid);
            }
            return Ok(TestReport {
                exit_ok: false,
                counts: None,
                tail: format!("test command timed out after {timeout:?}"),
                duration: started.elapsed(),
            });
        }
        Ok(output) => {
            if let Some(pgid) = pgid {
                crate::cleanup::unregister_group(pgid);
            }
            output.context("failed waiting for the test command")?
        }
    };

    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));

    Ok(TestReport {
        exit_ok: output.status.success(),
        counts: parse_test_counts(&combined),
        tail: crate::agent::tail_of(&combined, 2000),
        duration: started.elapsed(),
    })
}

/// Parse `(passed, failed)` from a test run, trying each known runner format in
/// turn. `None` if we recognize none - the judge then falls back to the exit
/// code alone, which still works for any runner. Richer counts unlock the
/// "more passes / fewer failures" tie-breakers, so it's worth understanding the
/// common ecosystems.
pub fn parse_test_counts(output: &str) -> Option<(u32, u32)> {
    parse_cargo_counts(output)
        .or_else(|| parse_pytest_counts(output))
        .or_else(|| parse_jest_counts(output))
        .or_else(|| parse_go_counts(output))
        .or_else(|| parse_junit_counts(output))
}

/// pytest summary: `===== 3 passed, 1 failed in 0.12s =====`.
/// Missing counts are 0. `error` is ignored (the exercise treats it that way).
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

/// Pull `(passed, failed)` totals out of `cargo test` output.
///
/// Cargo prints one summary line per test target, e.g.
/// `test result: ok. 2 passed; 0 failed; 0 ignored; ...` - a workspace run
/// prints several (lib tests, integration tests, doc-tests), so we SUM them.
/// Returns `None` if no such line exists (not a cargo project).
pub fn parse_cargo_counts(output: &str) -> Option<(u32, u32)> {
    let mut totals: Option<(u32, u32)> = None;
    for line in output.lines() {
        let Some(rest) = line.trim().strip_prefix("test result:") else {
            continue;
        };
        let (Some(passed), Some(failed)) =
            (labeled_count(rest, "passed"), labeled_count(rest, "failed"))
        else {
            continue;
        };
        let (p, f) = totals.unwrap_or((0, 0));
        totals = Some((p + passed, f + failed));
    }
    totals
}

/// Find the number immediately before `label` in a line like
/// `ok. 2 passed; 0 failed; 0 ignored`.
///
/// Token-based (split on whitespace, trim `;`/`.`) instead of a regex: fewer
/// dependencies, and you can unit-test every edge in your head.
fn labeled_count(s: &str, label: &str) -> Option<u32> {
    let tokens: Vec<&str> = s.split_whitespace().collect();
    tokens.windows(2).find_map(|pair| {
        let value = pair[0];
        let name = pair[1].trim_end_matches([';', '.', ',']);
        (name == label).then(|| value.parse().ok()).flatten()
    })
}

/// jest (`Tests: 1 failed, 12 passed, 13 total`) and mocha (`12 passing` /
/// `2 failing`). Both put the number right before the label, so the same
/// token scan as cargo works - just different label words.
fn parse_jest_counts(output: &str) -> Option<(u32, u32)> {
    for line in output.lines() {
        if let Some(rest) = line.trim().strip_prefix("Tests:") {
            let (passed, failed) = (labeled_count(rest, "passed"), labeled_count(rest, "failed"));
            if passed.is_some() || failed.is_some() {
                return Some((passed.unwrap_or(0), failed.unwrap_or(0)));
            }
        }
    }
    let passing = output
        .lines()
        .find_map(|l| labeled_count(l.trim(), "passing"));
    let failing = output
        .lines()
        .find_map(|l| labeled_count(l.trim(), "failing"));
    (passing.is_some() || failing.is_some()).then(|| (passing.unwrap_or(0), failing.unwrap_or(0)))
}

/// `go test -v` prints one `--- PASS: TestX` / `--- FAIL: TestY` line per test.
/// Count them. (The bare `ok`/`FAIL` package lines have no per-test counts.)
fn parse_go_counts(output: &str) -> Option<(u32, u32)> {
    let mut passed = 0;
    let mut failed = 0;
    let mut saw = false;
    for line in output.lines() {
        let l = line.trim_start();
        if l.starts_with("--- PASS:") {
            passed += 1;
            saw = true;
        } else if l.starts_with("--- FAIL:") {
            failed += 1;
            saw = true;
        }
    }
    saw.then_some((passed, failed))
}

/// JUnit XML (`<testsuite tests="10" failures="2" errors="1" skipped="1">`),
/// the interchange format pytest/jest/gradle/… can all emit. Prefer the
/// aggregate `<testsuites>` element if present; else sum each `<testsuite>`.
/// passed = tests − failures − errors − skipped; failed = failures + errors.
fn parse_junit_counts(output: &str) -> Option<(u32, u32)> {
    let attr = |tag: &str, name: &str| -> Option<u32> {
        let start = tag.find(&format!("{name}=\""))? + name.len() + 2;
        let rest = tag.get(start..)?;
        rest[..rest.find('"')?].parse().ok()
    };
    let from = |tag: &str| -> Option<(u32, u32)> {
        let tests = attr(tag, "tests")?;
        let bad = attr(tag, "failures").unwrap_or(0) + attr(tag, "errors").unwrap_or(0);
        let skipped = attr(tag, "skipped").unwrap_or(0);
        Some((tests.saturating_sub(bad).saturating_sub(skipped), bad))
    };
    // The plural <testsuites> already aggregates - use it alone if present.
    for chunk in output.split('<') {
        if chunk.trim_start().starts_with("testsuites ") {
            if let Some(counts) = from(chunk) {
                return Some(counts);
            }
        }
    }
    let (mut passed, mut failed, mut saw) = (0, 0, false);
    for chunk in output.split('<') {
        if chunk.trim_start().starts_with("testsuite ") {
            if let Some((p, f)) = from(chunk) {
                passed += p;
                failed += f;
                saw = true;
            }
        }
    }
    saw.then_some((passed, failed))
}

/// Run a lint command in `workdir` and return its warning count.
///
/// Unlike `run_tests` this keeps the FULL output (counting on a truncated
/// tail would under-count), and a lint command that errors or times out is
/// reported as u32::MAX warnings - a contender whose lint step exploded
/// should rank below one that linted clean, not tie with it.
pub async fn run_lint(lint_cmd: &str, workdir: &Path, timeout: Duration) -> Result<u32> {
    let child = sandboxed_sh(lint_cmd, workdir)
        .spawn()
        .with_context(|| format!("could not spawn lint command: {lint_cmd}"))?;
    let pgid = child.id();
    if let Some(pgid) = pgid {
        crate::cleanup::register_group(pgid);
    }

    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Err(_elapsed) => {
            if let Some(pgid) = pgid {
                crate::agent::kill_process_group(pgid);
                crate::cleanup::unregister_group(pgid);
            }
            return Ok(u32::MAX);
        }
        Ok(output) => {
            if let Some(pgid) = pgid {
                crate::cleanup::unregister_group(pgid);
            }
            output.context("failed waiting for the lint command")?
        }
    };
    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    if !output.status.success() {
        return Ok(u32::MAX);
    }
    Ok(count_warnings(&combined))
}

/// Count lint warnings in linter output (cargo clippy, eslint, ...).
///
/// Heuristic on purpose: a line starting with "warning" is one warning. Cargo
/// also prints a summary line ("warning: `x` generated 3 warnings") which this
/// over-counts by one - harmless, because the judge only ever COMPARES counts
/// produced by the same rule. Fairness needs consistency, not precision.
pub fn count_warnings(output: &str) -> u32 {
    output
        .lines()
        .filter(|l| l.trim_start().starts_with("warning"))
        .count() as u32
}

/// Everything the ranking needs to know about one contender's attempt.
///
/// Field order mirrors judging priority - see `cmp_scores`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Score {
    /// Tier 0: the agent actually produced an attempt (didn't crash/time out).
    pub attempted: bool,
    /// Tier 1: the test command exited 0 in its worktree. THE headline result.
    pub green: bool,
    /// Tier 1b: green, but we parsed positive evidence that ZERO tests ran (an
    /// empty/trivial suite: `test result: ... 0 passed; 0 failed`). A
    /// green-but-empty run verified NOTHING - it must never be auto-applied and
    /// ranks below a green that actually exercised tests. This is the guard
    /// against the "no tests → instant false GREEN" trap.
    pub empty_suite: bool,
    /// Tier 1c: the agent's diff modified the TEST files themselves - the
    /// judge's one blind spot. A green earned while editing the tests may be
    /// the agent gaming the scorer (weaken an assertion, delete a case) rather
    /// than fixing the code, so such a green ranks below a green that left the
    /// tests alone and is never auto-applied without a warning. Detection is
    /// best-effort (see `diff_touches_tests`), so it INFORMS ranking, it doesn't
    /// hard-reject: legitimately, a fix sometimes must update a test.
    pub modified_tests: bool,
    /// Tier 2: parsed test counts, when available.
    pub passed: u32,
    pub failed: u32,
    /// Tier 3: lint warnings (0 when no lint command is configured - the same
    /// rule for every contender, so it never skews a race). Cleanliness ranks
    /// ABOVE diff size: a slightly bigger clean fix beats a compact lint-fest.
    pub lint_warnings: u32,
    /// Tier 4: total changed lines (added + removed). Smaller is better  -
    /// a surgical fix beats a rewrite that happens to pass.
    pub diff_lines: u64,
    /// Tier 5: wall-clock milliseconds. Final tie-breaker only.
    pub duration_ms: u128,
}

/// The published ranking function. Strict priority order, no weights to argue
/// about: attempted > green > fewer failed > more passed > fewer lint warnings
/// > smaller diff > faster.
///
/// Returns `Ordering::Less` when `a` is BETTER than `b` (so `sort_by` puts the
/// best contender first). Manual `impl` instead of `#[derive(Ord)]` because
/// half the fields rank descending and half ascending.
pub fn cmp_scores(a: &Score, b: &Score) -> Ordering {
    b.attempted
        .cmp(&a.attempted) // true first
        .then(b.green.cmp(&a.green)) // green first
        .then(empty_suite_penalty(a).cmp(&empty_suite_penalty(b))) // verified-green first
        .then(tests_modified_penalty(a).cmp(&tests_modified_penalty(b))) // didn't-touch-tests first
        .then(red_idle_penalty(a).cmp(&red_idle_penalty(b))) // see below
        .then(a.failed.cmp(&b.failed)) // fewer failures first
        .then(b.passed.cmp(&a.passed)) // more passes first
        .then(a.lint_warnings.cmp(&b.lint_warnings)) // cleaner first
        .then(a.diff_lines.cmp(&b.diff_lines)) // smaller diff first
        .then(a.duration_ms.cmp(&b.duration_ms)) // faster first
}

/// A green run that verified nothing (empty suite) ranks below a green run that
/// actually exercised tests. No effect on red runs.
fn empty_suite_penalty(s: &Score) -> u8 {
    u8::from(s.green && s.empty_suite)
}

/// A green earned while editing the tests ranks below a green that left them
/// alone - the anti-cheat tier. Only meaningful for greens: a red that touched
/// tests is still just red, and in `verify` mode every attacker adds a test so
/// the penalty applies uniformly and doesn't skew their ordering.
fn tests_modified_penalty(s: &Score) -> u8 {
    u8::from(s.green && s.modified_tests)
}

/// RED and changed nothing = ranks below RED with real work.
///
/// Without this tier, "do nothing" is unbeatable among red attempts whenever
/// test counts are unparseable (exit-code-only runners): everything ties and
/// the empty diff wins the smaller-diff tier. End-to-end testing caught the
/// consequence - the evolve loop fed a do-nothing "best" into round 2's
/// rematch prompt and starved the field of the real failure evidence. An
/// idle red attempt is barely better than not attempting; it must never
/// outrank progress. (Green with an empty diff stays legit - the base may
/// already pass.)
fn red_idle_penalty(s: &Score) -> u8 {
    u8::from(!s.green && s.diff_lines == 0)
}

/// Like `cmp_scores` but IGNORING wall-clock time - the comparison for "did
/// this round actually make progress?". Duration is a fine tie-breaker for
/// ranking a podium, but treating a few-milliseconds-faster rerun of the same
/// wrong answer as "improvement" would let timing jitter defeat plateau
/// detection (the evolve loop's stop guard - found by exactly that bug).
pub fn cmp_quality(a: &Score, b: &Score) -> Ordering {
    b.attempted
        .cmp(&a.attempted)
        .then(b.green.cmp(&a.green))
        .then(empty_suite_penalty(a).cmp(&empty_suite_penalty(b)))
        .then(tests_modified_penalty(a).cmp(&tests_modified_penalty(b)))
        .then(red_idle_penalty(a).cmp(&red_idle_penalty(b)))
        .then(a.failed.cmp(&b.failed))
        .then(b.passed.cmp(&a.passed))
        .then(a.lint_warnings.cmp(&b.lint_warnings))
        .then(a.diff_lines.cmp(&b.diff_lines))
}

/// Best-effort: does this diff modify test code? A green earned by editing the
/// tests is the judge's blind spot - the agent may have weakened an assertion
/// instead of fixing the code. Path-based (covers separate test files across
/// languages) plus a scan for test-marker lines (Rust `#[test]`/`#[cfg(test)]`,
/// python `def test_`) so same-file Rust tests aren't missed. It can't catch
/// every case (e.g. a subtle edit deep inside an existing `#[cfg(test)]`
/// module), which is why it INFORMS ranking and warns on apply rather than
/// hard-rejecting.
pub fn diff_touches_tests(patch: &str) -> bool {
    for line in patch.lines() {
        // Changed-file headers name the path: `+++ b/path`, `--- a/path`.
        if let Some(path) = line
            .strip_prefix("+++ b/")
            .or_else(|| line.strip_prefix("--- a/"))
        {
            if path_looks_like_tests(path) {
                return true;
            }
        }
        // An added/removed test marker (catches same-file Rust/python tests).
        if (line.starts_with('+') || line.starts_with('-'))
            && !line.starts_with("+++")
            && !line.starts_with("---")
        {
            let code = line[1..].trim_start();
            if code.starts_with("#[test]")
                || code.starts_with("#[cfg(test)]")
                || code.starts_with("def test_")
            {
                return true;
            }
        }
    }
    false
}

/// Does a changed file path look like a test file? Conventions across the
/// common languages: a `tests`/`spec`/`__tests__` directory, or a filename that
/// starts with `test_` / ends with `_test.*` / contains `.test.`/`.spec.`.
fn path_looks_like_tests(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    if p.contains("/tests/")
        || p.contains("/test/")
        || p.contains("__tests__")
        || p.contains("/spec/")
        || p.starts_with("tests/")
        || p.starts_with("test/")
    {
        return true;
    }
    let file = p.rsplit('/').next().unwrap_or(&p);
    file.starts_with("test_")
        || file.contains(".test.")
        || file.contains(".spec.")
        || file.ends_with("_test.rs")
        || file.ends_with("_test.py")
        || file.ends_with("_test.go")
        || file.ends_with("_spec.rb")
        || file == "tests.sh"
}

/// One line a human can read to know why this contender ranked where it did.
pub fn explain(score: &Score) -> String {
    if !score.attempted {
        return "did not produce an attempt (crashed or timed out)".to_string();
    }
    let tests = if score.green && score.empty_suite {
        // Honest about the trap: exit 0 but nothing ran.
        "GREEN but 0 tests ran - nothing verified".to_string()
    } else {
        match (score.green, score.passed + score.failed) {
            (true, 0) => "tests GREEN".to_string(),
            (true, _) => format!("tests GREEN ({} passed)", score.passed),
            (false, 0) => "tests RED".to_string(),
            (false, _) => format!(
                "tests RED ({} passed, {} failed)",
                score.passed, score.failed
            ),
        }
    };
    let lint = if score.lint_warnings > 0 {
        format!(" · {} lint warnings", score.lint_warnings)
    } else {
        String::new()
    };
    // Flag a green that edited the tests - the reader should double-check it
    // fixed the code rather than the scorer.
    let cheat = if score.green && score.modified_tests {
        " · ⚠ modified tests".to_string()
    } else {
        String::new()
    };
    format!(
        "{tests}{lint}{cheat} · {} changed lines · {:.1}s",
        score.diff_lines,
        score.duration_ms as f64 / 1000.0
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARGO_OUTPUT: &str = "\
running 2 tests
test tests::a ... ok
test tests::b ... ok

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.11s

   Doc-tests agon_core

running 0 tests

test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
";

    #[test]
    fn sums_cargo_summary_lines_across_targets() {
        assert_eq!(parse_cargo_counts(CARGO_OUTPUT), Some((2, 0)));
    }

    #[test]
    fn non_cargo_output_parses_to_none() {
        assert_eq!(parse_cargo_counts("all good, trust me"), None);
    }

    #[test]
    fn parses_jest_and_mocha() {
        assert_eq!(
            parse_jest_counts("Tests:       1 failed, 12 passed, 13 total"),
            Some((12, 1))
        );
        assert_eq!(parse_jest_counts("Tests: 5 passed, 5 total"), Some((5, 0)));
        // mocha, counts on separate lines
        assert_eq!(
            parse_jest_counts("  12 passing (2s)\n  2 failing\n"),
            Some((12, 2))
        );
        assert_eq!(parse_jest_counts("no test summary here"), None);
    }

    #[test]
    fn parses_go_test_verbose() {
        let out = "=== RUN   TestA\n--- PASS: TestA (0.00s)\n=== RUN   TestB\n\
                   --- FAIL: TestB (0.01s)\n--- PASS: TestC (0.00s)\nFAIL\n";
        assert_eq!(parse_go_counts(out), Some((2, 1)));
        assert_eq!(parse_go_counts("ok  \tpkg\t0.2s\n"), None);
    }

    #[test]
    fn parses_junit_xml() {
        // Single suite: 10 tests, 2 failures, 1 error, 1 skipped -> 6 passed, 3 failed.
        let one = r#"<testsuite name="s" tests="10" failures="2" errors="1" skipped="1">"#;
        assert_eq!(parse_junit_counts(one), Some((6, 3)));
        // The aggregate <testsuites> wins over inner <testsuite> (no double count).
        let agg = "<testsuites tests=\"4\" failures=\"1\" errors=\"0\">\
                   <testsuite tests=\"4\" failures=\"1\">";
        assert_eq!(parse_junit_counts(agg), Some((3, 1)));
    }

    #[test]
    fn parse_test_counts_prefers_cargo_then_falls_through() {
        assert_eq!(parse_test_counts(CARGO_OUTPUT), Some((2, 0)));
        assert_eq!(
            parse_test_counts("Tests: 3 passed, 1 failed, 4 total"),
            Some((3, 1))
        );
        assert_eq!(
            parse_test_counts("========== 3 passed, 1 failed in 0.12s ==========\n"),
            Some((3, 1))
        );
    }

    #[test]
    fn parses_pytest_summaries() {
        assert_eq!(
            parse_pytest_counts("========== 3 passed, 1 failed in 0.12s ==========\n"),
            Some((3, 1))
        );
        assert_eq!(
            parse_pytest_counts("========== 5 passed in 0.03s ==========\n"),
            Some((5, 0))
        );
        assert_eq!(
            parse_pytest_counts("========== 2 failed, 1 error in 0.50s ==========\n"),
            Some((0, 2))
        );
        assert_eq!(
            parse_pytest_counts("test result: ok. 2 passed; 0 failed;"),
            None
        );
    }

    fn base_score() -> Score {
        Score {
            attempted: true,
            green: true,
            empty_suite: false,
            modified_tests: false,
            passed: 2,
            failed: 0,
            lint_warnings: 0,
            diff_lines: 10,
            duration_ms: 5_000,
        }
    }

    #[test]
    fn clean_green_beats_a_green_that_edited_the_tests() {
        // Two greens with identical counts: the one that left the tests alone
        // must outrank the one that modified them (the anti-cheat tier).
        let clean = base_score();
        let cheater = Score {
            modified_tests: true,
            ..base_score()
        };
        assert_eq!(cmp_scores(&clean, &cheater), Ordering::Less);
        // But a green-that-touched-tests still beats an outright red.
        let red = Score {
            green: false,
            passed: 0,
            failed: 1,
            ..base_score()
        };
        assert_eq!(cmp_scores(&cheater, &red), Ordering::Less);
    }

    #[test]
    fn diff_touches_tests_spots_test_edits_across_languages() {
        // A separate test file, by path.
        assert!(diff_touches_tests(
            "--- a/x.rs\n+++ b/tests/auth_test.rs\n+assert!(true);\n"
        ));
        assert!(diff_touches_tests("+++ b/src/__tests__/login.test.js\n"));
        assert!(diff_touches_tests("+++ b/foo/test_parse.py\n"));
        // A same-file Rust test, by marker line.
        assert!(diff_touches_tests(
            "--- a/src/lib.rs\n+++ b/src/lib.rs\n+    #[test]\n+    fn sneaky() {}\n"
        ));
        // A real source-only fix touches no tests.
        assert!(!diff_touches_tests(
            "--- a/src/parse.rs\n+++ b/src/parse.rs\n-    a - b\n+    a + b\n"
        ));
    }

    #[test]
    fn verified_green_beats_empty_green() {
        // Two green contenders; the one that actually ran tests must win over
        // one whose suite was empty (verified nothing).
        let real = base_score();
        let empty = Score {
            empty_suite: true,
            passed: 0,
            failed: 0,
            ..base_score()
        };
        assert_eq!(cmp_scores(&real, &empty), Ordering::Less);
        // And an empty-green still beats an outright red.
        let red = Score {
            green: false,
            passed: 0,
            failed: 1,
            ..base_score()
        };
        assert_eq!(cmp_scores(&empty, &red), Ordering::Less);
    }

    #[test]
    fn warnings_counter_counts_warning_lines() {
        let out =
            "warning: unused variable `x`\n --> src/a.rs\nwarning: `demo` generated 1 warning\n";
        assert_eq!(count_warnings(out), 2);
        assert_eq!(count_warnings("all clean"), 0);
    }

    #[test]
    fn cleaner_code_beats_smaller_diff() {
        // Both green with equal test counts: fewer lint warnings wins even
        // against a smaller diff - cleanliness ranks above surgical size.
        let clean_but_bigger = Score {
            lint_warnings: 0,
            diff_lines: 40,
            ..base_score()
        };
        let lint_fest_tiny = Score {
            lint_warnings: 7,
            diff_lines: 2,
            ..base_score()
        };
        assert_eq!(
            cmp_scores(&clean_but_bigger, &lint_fest_tiny),
            Ordering::Less
        );
    }

    #[test]
    fn ranking_priority_is_strict() {
        let green = base_score();

        // RED with more passes still loses to GREEN.
        let red = Score {
            green: false,
            passed: 50,
            failed: 1,
            ..base_score()
        };
        assert_eq!(cmp_scores(&green, &red), Ordering::Less);

        // Both green: the smaller diff wins even if slower.
        let surgical = Score {
            diff_lines: 2,
            duration_ms: 60_000,
            ..base_score()
        };
        let rewrite = Score {
            diff_lines: 500,
            duration_ms: 1_000,
            ..base_score()
        };
        assert_eq!(cmp_scores(&surgical, &rewrite), Ordering::Less);

        // Not attempting at all ranks below everything.
        let ghost = Score {
            attempted: false,
            ..base_score()
        };
        assert_eq!(cmp_scores(&red, &ghost), Ordering::Less);
    }

    #[test]
    fn red_progress_beats_red_do_nothing() {
        // Exit-code-only test runner: no counts, both RED. The attempt that
        // did real work must outrank the empty diff, or the evolve loop gets
        // starved of evidence (found by the e2e gauntlet, not unit tests).
        let progress = Score {
            green: false,
            passed: 0,
            failed: 0,
            diff_lines: 2,
            ..base_score()
        };
        let do_nothing = Score {
            green: false,
            passed: 0,
            failed: 0,
            diff_lines: 0,
            ..base_score()
        };
        assert_eq!(cmp_scores(&progress, &do_nothing), Ordering::Less);
        assert_eq!(cmp_quality(&progress, &do_nothing), Ordering::Less);
        // But GREEN with an empty diff is still fine and still wins.
        let green_idle = Score {
            diff_lines: 0,
            ..base_score()
        };
        assert_eq!(cmp_scores(&green_idle, &progress), Ordering::Less);
    }

    #[tokio::test]
    async fn run_tests_reports_green_and_red() {
        let tmp = tempfile::tempdir().unwrap();
        let ok = run_tests("exit 0", tmp.path(), Duration::from_secs(5))
            .await
            .unwrap();
        assert!(ok.exit_ok);

        let bad = run_tests("echo boom; exit 1", tmp.path(), Duration::from_secs(5))
            .await
            .unwrap();
        assert!(!bad.exit_ok);
        assert!(bad.tail.contains("boom"));
    }

    #[tokio::test]
    async fn api_keys_never_reach_the_test_command() {
        // The test command runs code the agent wrote - it must not see keys.
        std::env::set_var("ANTHROPIC_API_KEY", "sk-must-not-leak");
        let tmp = tempfile::tempdir().unwrap();
        let report = run_tests(
            "printenv ANTHROPIC_API_KEY > leaked.txt; true",
            tmp.path(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(report.exit_ok);
        let leaked = std::fs::read_to_string(tmp.path().join("leaked.txt")).unwrap_or_default();
        assert!(leaked.trim().is_empty(), "API key leaked into the test env");
        std::env::remove_var("ANTHROPIC_API_KEY");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn timeout_reaps_grandchildren_not_just_the_shell() {
        // A compound command whose real work is a grandchild `sleep`. If the
        // timeout only killed the `sh`, the sleep would outlive it.
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("MARKER_pgroup_reap");
        let marks = marker.display().to_string();
        // sleep 30 then touch a marker; if reaping works, the marker never appears.
        let cmd = format!("sh -c 'sleep 30; touch {marks}'");
        let _ = run_tests(&cmd, tmp.path(), Duration::from_millis(300))
            .await
            .unwrap();
        // Give a killed-but-not-reaped grandchild generous time to misbehave.
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(
            !marker.exists(),
            "grandchild survived the timeout and touched the marker"
        );
    }

    #[tokio::test]
    async fn hanging_test_command_times_out_as_red() {
        let tmp = tempfile::tempdir().unwrap();
        let report = run_tests("sleep 30", tmp.path(), Duration::from_millis(300))
            .await
            .unwrap();
        assert!(!report.exit_ok);
        assert!(report.tail.contains("timed out"));
    }
}
