//! LLM quality rubric: breaks full quality ties only.
//!
//! Never overrides a hard test, lint, or diff result. If two patches are
//! equal on `cmp_quality`, we ask a local model or `claude -p` which is more
//! readable. Paid APIs are not used. If the rubric fails or disagrees with
//! itself, the existing duration tie-break stays.

use std::cmp::Ordering;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::judge;
use crate::race::Verdict;

/// Who breaks exact quality ties. Default is off (duration wins, as before).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Rubric {
    #[default]
    Off,
    /// Local Ollama model (`ollama:<name>`).
    Local { model: String },
    /// Official `claude -p` (subscription, never an API key).
    Claude,
    /// Test hook: prefer this agent name when quality is tied.
    Prefer(String),
}

impl Rubric {
    /// Parse `off`, `claude`, `ollama:<model>`, or `prefer:<name>` (tests).
    pub fn parse(s: &str) -> Result<Self> {
        let s = s.trim();
        if s.is_empty() || s.eq_ignore_ascii_case("off") || s.eq_ignore_ascii_case("none") {
            return Ok(Self::Off);
        }
        if s.eq_ignore_ascii_case("claude") {
            return Ok(Self::Claude);
        }
        if let Some(model) = s.strip_prefix("ollama:") {
            anyhow::ensure!(!model.is_empty(), "rubric ollama: needs a model name");
            return Ok(Self::Local {
                model: model.to_string(),
            });
        }
        if let Some(name) = s.strip_prefix("prefer:") {
            anyhow::ensure!(!name.is_empty(), "rubric prefer: needs an agent name");
            return Ok(Self::Prefer(name.to_string()));
        }
        anyhow::bail!("unknown rubric {s:?} (expected off, claude, or ollama:<model>)")
    }

    pub fn is_off(&self) -> bool {
        matches!(self, Self::Off)
    }
}

/// Reorder `verdicts` inside groups that are equal on `cmp_quality`.
/// Call after the deterministic sort. Groups of one are left alone.
pub async fn break_quality_ties(verdicts: &mut [Verdict], rubric: &Rubric, task: &str) {
    if rubric.is_off() || verdicts.len() < 2 {
        return;
    }
    let n = verdicts.len();
    let mut i = 0;
    while i < n {
        let mut j = i + 1;
        while j < n && judge::cmp_quality(&verdicts[i].score, &verdicts[j].score) == Ordering::Equal
        {
            j += 1;
        }
        if j - i >= 2 {
            apply_to_group(&mut verdicts[i..j], rubric, task).await;
        }
        i = j;
    }
}

async fn apply_to_group(group: &mut [Verdict], rubric: &Rubric, task: &str) {
    match rubric {
        Rubric::Off => {}
        Rubric::Prefer(name) => {
            if let Some(pos) = group.iter().position(|v| v.agent == *name) {
                group.swap(0, pos);
                mark_tie_break(&mut group[0]);
            }
        }
        Rubric::Local { .. } | Rubric::Claude => {
            let mut wins = vec![0u32; group.len()];
            for a in 0..group.len() {
                for b in (a + 1)..group.len() {
                    match pairwise(rubric, task, &group[a], &group[b]).await {
                        Some(Ordering::Less) => wins[a] += 1,
                        Some(Ordering::Greater) => wins[b] += 1,
                        _ => {}
                    }
                }
            }
            if wins.iter().any(|&w| w > 0) {
                let mut keyed: Vec<(u32, u128, usize)> = group
                    .iter()
                    .enumerate()
                    .map(|(i, v)| (wins[i], v.score.duration_ms, i))
                    .collect();
                // More rubric wins first; duration only if the rubric tied.
                keyed.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
                let order: Vec<usize> = keyed.into_iter().map(|k| k.2).collect();
                permute(group, &order);
                mark_tie_break(&mut group[0]);
            }
        }
    }
}

fn mark_tie_break(v: &mut Verdict) {
    if !v.explanation.contains("rubric tie-break") {
        v.explanation.push_str(" · rubric tie-break");
    }
}

fn permute<T>(items: &mut [T], order: &[usize]) {
    let mut idxs: Vec<usize> = (0..items.len()).collect();
    for i in 0..items.len() {
        while idxs[i] != order[i] {
            let j = idxs.iter().position(|&x| x == order[i]).expect("perm");
            items.swap(i, j);
            idxs.swap(i, j);
        }
    }
}

/// Ask both orderings. Only count a win if they agree (de-bias).
async fn pairwise(rubric: &Rubric, task: &str, a: &Verdict, b: &Verdict) -> Option<Ordering> {
    let ab = ask(rubric, task, a, b).await?;
    let ba = ask(rubric, task, b, a).await?;
    match (ab, ba) {
        (true, false) => Some(Ordering::Less),
        (false, true) => Some(Ordering::Greater),
        _ => None,
    }
}

/// `true` if the first patch is preferred.
async fn ask(rubric: &Rubric, task: &str, first: &Verdict, second: &Verdict) -> Option<bool> {
    let prompt = rubric_prompt(task, &first.patch, &second.patch);
    let reply = match rubric {
        Rubric::Local { model } => crate::chat_once(model, &prompt).await.ok()?,
        Rubric::Claude => claude_once(&prompt).await.ok()?,
        _ => return None,
    };
    parse_choice(&reply)
}

fn rubric_prompt(task: &str, patch_a: &str, patch_b: &str) -> String {
    format!(
        "Two patches solve the same task with the same test/lint/diff score.\n\
         Pick the more readable, idiomatic one. Reply with ONLY the letter A or B.\n\n\
         TASK:\n{task}\n\n\
         PATCH A:\n```diff\n{patch_a}\n```\n\n\
         PATCH B:\n```diff\n{patch_b}\n```\n"
    )
}

fn parse_choice(reply: &str) -> Option<bool> {
    for line in reply.lines().rev() {
        let l = line
            .trim()
            .trim_matches(|c: char| matches!(c, '.' | '*' | '`' | '"' | '\'' | ':'));
        if l.eq_ignore_ascii_case("a") {
            return Some(true);
        }
        if l.eq_ignore_ascii_case("b") {
            return Some(false);
        }
    }
    let upper = reply.to_ascii_uppercase();
    let a = upper
        .find(" A")
        .or_else(|| upper.starts_with('A').then_some(0));
    let b = upper
        .find(" B")
        .or_else(|| upper.starts_with('B').then_some(0));
    match (a, b) {
        (Some(ai), Some(bi)) if ai < bi => Some(true),
        (Some(ai), Some(bi)) if bi < ai => Some(false),
        (Some(_), None) => Some(true),
        (None, Some(_)) => Some(false),
        _ => None,
    }
}

async fn claude_once(prompt: &str) -> Result<String> {
    let cmd = format!("claude -p {}", crate::agent::shell_quote(prompt));
    let mut command = tokio::process::Command::new("sh");
    command
        .args(["-c", &cmd])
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
    let child = command
        .spawn()
        .context("could not spawn claude for rubric")?;
    let pgid = child.id();
    if let Some(pgid) = pgid {
        crate::cleanup::register_group(pgid);
    }
    let output = match tokio::time::timeout(Duration::from_secs(90), child.wait_with_output()).await
    {
        Err(_) => {
            if let Some(pgid) = pgid {
                crate::agent::kill_process_group(pgid);
                crate::cleanup::unregister_group(pgid);
            }
            anyhow::bail!("rubric claude timed out");
        }
        Ok(out) => {
            if let Some(pgid) = pgid {
                crate::cleanup::unregister_group(pgid);
            }
            out.context("failed waiting for rubric claude")?
        }
    };
    anyhow::ensure!(
        output.status.success(),
        "rubric claude exited {}",
        output.status
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::judge::Score;
    use crate::race::Verdict;

    fn score(green: bool, diff: u64, ms: u128) -> Score {
        Score {
            attempted: true,
            green,
            empty_suite: false,
            modified_tests: false,
            passed: if green { 2 } else { 1 },
            failed: if green { 0 } else { 1 },
            lint_warnings: 0,
            diff_lines: diff,
            duration_ms: ms,
        }
    }

    fn verdict(agent: &str, s: Score) -> Verdict {
        Verdict {
            agent: agent.into(),
            score: s,
            explanation: "tests GREEN · 4 changed lines · 1.0s".into(),
            patch: format!("patch-{agent}"),
            test_tail: String::new(),
            cost_usd: None,
        }
    }

    #[tokio::test]
    async fn prefer_breaks_a_quality_tie_without_overriding_tests() {
        // Same quality, different speed: duration would pick "fast".
        let mut tied = vec![
            verdict("fast", score(true, 4, 100)),
            verdict("clean", score(true, 4, 5000)),
        ];
        assert_eq!(
            judge::cmp_quality(&tied[0].score, &tied[1].score),
            Ordering::Equal
        );
        break_quality_ties(&mut tied, &Rubric::Prefer("clean".into()), "fix it").await;
        assert_eq!(tied[0].agent, "clean");
        assert!(tied[0].explanation.contains("rubric tie-break"));

        // Green vs red: rubric must not promote the red.
        let mut mixed = vec![
            verdict("green", score(true, 4, 100)),
            verdict("red", score(false, 4, 100)),
        ];
        break_quality_ties(&mut mixed, &Rubric::Prefer("red".into()), "fix it").await;
        assert_eq!(mixed[0].agent, "green");
    }

    #[test]
    fn parse_choice_reads_a_or_b() {
        assert_eq!(parse_choice("A"), Some(true));
        assert_eq!(parse_choice("I pick B."), Some(false));
        assert_eq!(parse_choice("nope"), None);
    }

    #[test]
    fn parse_rubric_specs() {
        assert_eq!(Rubric::parse("off").unwrap(), Rubric::Off);
        assert_eq!(Rubric::parse("claude").unwrap(), Rubric::Claude);
        assert_eq!(
            Rubric::parse("ollama:qwen3.5:9b").unwrap(),
            Rubric::Local {
                model: "qwen3.5:9b".into()
            }
        );
        assert!(Rubric::parse("openai").is_err());
    }
}
