//! The competitors in a race.
//!
//! Every agent gets the same task and its own isolated worktree, how it does
//! the work is its own business. The provider list is an `enum` dispatched by
//! `match`, not `Box<dyn Agent>`, Rust's native `async fn` in traits isn't
//! dyn compatible, and the enum keeps every supported provider visible in one
//! place.
//!
//! - `Local` (Ollama) is free and the default.
//! - `Claude`/`Codex` shell out to the official CLIs, which use the user's
//!   already authenticated subscription. Never reimplement OAuth.
//! - Scrub `ANTHROPIC_API_KEY`/`OPENAI_API_KEY` from every child process:
//!   a stray key makes `claude -p` silently bill pay as you go instead of the
//!   subscription.

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::process::Command;

use crate::patch;

/// Environment variables that must never reach a spawned agent OR any command
/// run inside its worktree (tests, lint), because those execute code the
/// agent just wrote. `pub(crate)` so the judge scrubs the same list.
/// Names that look like secrets. `_PUBLIC` suffix is allowed (publishable tokens).
pub(crate) fn is_sensitive_env_var(name: &str) -> bool {
    let u = name.to_ascii_uppercase();
    if u.ends_with("_PUBLIC") {
        return false;
    }
    ["API_KEY", "SECRET", "TOKEN", "PASSWORD"]
        .iter()
        .any(|n| u.contains(n))
}

fn scrub_child_env(cmd: &mut Command) {
    for (k, _) in std::env::vars() {
        if is_sensitive_env_var(&k) {
            cmd.env_remove(&k);
        }
    }
}

/// Which brain drives a competitor.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentSpec {
    /// A free local model served by Ollama (e.g. `qwen3.5:9b`). The default.
    Local { model: String },
    /// Official `claude` CLI. `model` is `--model` (None = whatever the CLI defaults to).
    Claude { model: Option<String> },
    /// Official `codex` CLI. `model` is `--model` (None = CLI default).
    Codex { model: Option<String> },
    /// Any shell command. The task is appended as the last argument. This is
    /// how tests race deterministic "agents", and how users plug in anything
    /// we haven't wrapped yet.
    Custom { name: String, command: String },
    /// A user-defined agent from `[providers.<name>]` config: a named CLI agent
    /// with a command template (`{task}` placeholder). This is the extension
    /// point that makes agon provider-agnostic. Any CLI (gemini, aider,
    /// opencode, cursor-agent, your own script) is a rateable, persona-capable
    /// first-class racer, not an anonymous `custom:` one-off.
    Provider {
        name: String,
        command: String,
        rateable: bool,
    },
}

impl AgentSpec {
    /// Parse the CLI syntax: `ollama:<model>`, `claude`, `codex`,
    /// or `custom:<name>=<shell command>`.
    pub fn parse(s: &str) -> Result<Self> {
        if let Some(model) = s.strip_prefix("ollama:") {
            return Ok(Self::Local {
                model: model.to_string(),
            });
        }
        if let Some(rest) = s.strip_prefix("custom:") {
            let Some((name, command)) = rest.split_once('=') else {
                anyhow::bail!("custom agent must look like custom:<name>=<shell command>");
            };
            return Ok(Self::Custom {
                name: name.to_string(),
                command: command.to_string(),
            });
        }
        if let Some(model) = s.strip_prefix("claude:") {
            anyhow::ensure!(
                !model.is_empty(),
                "claude: needs a model (e.g. claude:sonnet)"
            );
            return Ok(Self::Claude {
                model: Some(model.to_string()),
            });
        }
        if let Some(model) = s.strip_prefix("codex:") {
            anyhow::ensure!(!model.is_empty(), "codex: needs a model (e.g. codex:o3)");
            return Ok(Self::Codex {
                model: Some(model.to_string()),
            });
        }
        match s {
            "claude" => Ok(Self::Claude { model: None }),
            "codex" => Ok(Self::Codex { model: None }),
            other => anyhow::bail!(
                "unknown agent '{other}' (expected claude, claude:<model>, codex, \
                 codex:<model>, ollama:<model>, or custom:<name>=<command>)"
            ),
        }
    }

    /// Short display name used in progress output and verdicts.
    pub fn name(&self) -> String {
        match self {
            Self::Local { model } => format!("ollama:{model}"),
            Self::Claude { model: None } => "claude".to_string(),
            Self::Claude { model: Some(m) } => format!("claude:{m}"),
            Self::Codex { model: None } => "codex".to_string(),
            Self::Codex { model: Some(m) } => format!("codex:{m}"),
            Self::Custom { name, .. } => name.clone(),
            Self::Provider { name, .. } => name.clone(),
        }
    }

    /// Whether results for this brain should update the persistent leaderboard.
    /// Fixed form providers (claude, codex, ollama) and named config providers
    /// have a stable identity worth tracking, a `custom:` scratch agent is
    /// throwaway. Decided by the spec variant not the display name, so a
    /// `custom:` agent named "claude" can't be mistaken for the real provider
    /// and mess up its elo.
    pub fn is_rateable(&self) -> bool {
        match self {
            Self::Custom { .. } => false,
            Self::Provider { rateable, .. } => *rateable,
            _ => true,
        }
    }
}

/// Substitute the task into a command template: `{task}` / `{prompt}` are
/// replaced with the task text (shell-quoted). If neither placeholder appears,
/// the task is appended as a final argument, so both `aider --message {task}`
/// (task in the middle) and a bare `mytool` (task appended) just work.
fn render_command(command: &str, task: &str) -> String {
    let quoted = shell_quote(task);
    if command.contains("{task}") || command.contains("{prompt}") {
        command
            .replace("{task}", &quoted)
            .replace("{prompt}", &quoted)
    } else {
        format!("{command} {quoted}")
    }
}

/// A persona: a strategy prompt prefix + a short label. Lets the same model
/// compete against itself under different strategies (surgical vs bold vs
/// test first), can have multiple claudes competing at once for example.
#[derive(Debug, Clone, PartialEq)]
pub struct Persona {
    pub name: String,
    pub prompt: String,
}

/// Resolve a built in persona by name, or `None` if it isn't one.
pub fn builtin_persona(name: &str) -> Option<Persona> {
    let prompt = match name {
        "surgical" => {
            "STRATEGY: Make the smallest, cleanest change that fixes the \
            problem. Touch as few lines as possible; do not refactor unrelated code."
        }
        "bold" => {
            "STRATEGY: Fix the root cause even if it takes a larger refactor. \
            Prefer the cleanest final design over the smallest diff."
        }
        "test-first" => {
            "STRATEGY: First add a test that reproduces the problem, then \
            make it pass. Favor stronger coverage."
        }
        "cautious" => {
            "STRATEGY: Prefer a minimal, low-risk fix. Avoid new dependencies \
            and avoid changing public APIs or behavior beyond the task."
        }
        _ => return None,
    };
    Some(Persona {
        name: name.to_string(),
        prompt: prompt.to_string(),
    })
}

/// The built in persona names, for help text and error messages.
pub const BUILTIN_PERSONAS: &[&str] = &["surgical", "bold", "test-first", "cautious"];

/// A race entrant: which brain (`spec`) plus an optional persona strategy.
/// The race works in terms of Contenders so the same model can enter several
/// times under different personas, each with a distinct display name.
#[derive(Debug, Clone, PartialEq)]
pub struct Contender {
    pub spec: AgentSpec,
    pub persona: Option<Persona>,
}

impl Contender {
    /// A contender with no persona (the common case).
    pub fn plain(spec: AgentSpec) -> Self {
        Self {
            spec,
            persona: None,
        }
    }

    /// Display name: `claude`, or `claude@surgical` when a persona is set.
    pub fn name(&self) -> String {
        match &self.persona {
            Some(p) => format!("{}@{}", self.spec.name(), p.name),
            None => self.spec.name(),
        }
    }

    /// The task text this contender receives: its persona strategy (if any)
    /// prepended to the shared task.
    pub fn task(&self, base_task: &str) -> String {
        match &self.persona {
            Some(p) => format!("{}\n\n{base_task}", p.prompt),
            None => base_task.to_string(),
        }
    }

    /// Whether this contender's results feed the persistent leaderboard  -
    /// delegates to the spec so the decision is by brain, not display name.
    pub fn is_rateable(&self) -> bool {
        self.spec.is_rateable()
    }
}

/// What happened when an agent attempted the task.
#[derive(Debug)]
pub enum AttemptOutcome {
    /// The agent ran to completion (its edits may still be wrong - the judge
    /// decides that, not us).
    Completed,
    /// The agent blew its time budget and was killed.
    TimedOut,
    /// The agent could not run at all (binary missing, Ollama down, ...).
    Failed { reason: String },
}

/// One agent's finished attempt, ready for judging.
#[derive(Debug)]
pub struct Attempt {
    pub agent: String,
    pub outcome: AttemptOutcome,
    pub duration: Duration,
    /// The last chunk of the agent's combined stdout+stderr - enough to debug
    /// a weird attempt without storing megabytes.
    pub output_tail: String,
    /// Dollars this attempt cost, when we can know it: 0.0 for local (free)
    /// models, the parsed `total_cost_usd` for claude WHEN cost capture is on
    /// (opt-in via AGON_CAPTURE_COST / `--budget`), and None otherwise.
    pub cost_usd: Option<f64>,
}

/// Cost capture is opt-in because it changes claude's invocation to JSON output
/// (`main` sets AGON_CAPTURE_COST when `--budget` is passed). Kept off by
/// default so the proven default invocation is never altered unasked.
fn cost_capture_on() -> bool {
    std::env::var("AGON_CAPTURE_COST").is_ok()
}

/// Pull `total_cost_usd` out of `claude -p --output-format json` output.
/// Best-effort: None if the field isn't present (e.g. capture was off).
pub fn parse_claude_cost(output: &str) -> Option<f64> {
    let key = "\"total_cost_usd\"";
    let after = output.find(key)? + key.len();
    let rest = output[after..].trim_start().strip_prefix(':')?.trim_start();
    let end = rest
        .find(|c: char| !matches!(c, '0'..='9' | '.' | '-' | '+' | 'e' | 'E'))
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// Run one agent against `task` inside `workdir`, with a hard time budget.
pub async fn run(spec: &AgentSpec, task: &str, workdir: &Path, timeout: Duration) -> Attempt {
    let started = Instant::now();
    let result = match spec {
        AgentSpec::Local { model } => run_local(model, task, workdir, timeout).await,
        AgentSpec::Claude { model } => {
            // -p = print/headless mode; acceptEdits lets it write files without
            // an interactive permission prompt (it's editing a throwaway
            // worktree, not the user's checkout). --output-format json (only
            // when cost capture is on) adds a machine-readable trailer carrying
            // total_cost_usd; it still edits files exactly the same.
            let fmt = if cost_capture_on() {
                " --output-format json"
            } else {
                ""
            };
            let model_flag = model
                .as_deref()
                .map(|m| format!(" --model {}", shell_quote(m)))
                .unwrap_or_default();
            let cmd = format!(
                "claude -p --permission-mode acceptEdits{fmt}{model_flag} {}",
                shell_quote(task)
            );
            run_cli(&cmd, workdir, timeout).await
        }
        AgentSpec::Codex { model } => {
            let model_flag = model
                .as_deref()
                .map(|m| format!(" --model {}", shell_quote(m)))
                .unwrap_or_default();
            let cmd = format!("codex exec --full-auto{model_flag} {}", shell_quote(task));
            run_cli(&cmd, workdir, timeout).await
        }
        AgentSpec::Custom { command, .. } => {
            run_cli(&render_command(command, task), workdir, timeout).await
        }
        AgentSpec::Provider { command, .. } => {
            run_cli(&render_command(command, task), workdir, timeout).await
        }
    };

    let duration = started.elapsed();
    match result {
        Ok((outcome, output_tail)) => {
            let cost_usd = match spec {
                AgentSpec::Local { .. } => Some(0.0), // local models are free
                // claude reports total_cost_usd (when capture is on); codex and
                // custom agents may too - parse it if present, else None.
                _ => parse_claude_cost(&output_tail),
            };
            Attempt {
                agent: spec.name(),
                outcome,
                duration,
                output_tail,
                cost_usd,
            }
        }
        Err(err) => Attempt {
            agent: spec.name(),
            // `{err:#}` prints the whole anyhow context chain on one line  -
            // "could not reach Ollama...: connection refused" - which is what
            // you want in a verdict.
            outcome: AttemptOutcome::Failed {
                reason: format!("{err:#}"),
            },
            duration,
            output_tail: String::new(),
            cost_usd: None,
        },
    }
}

/// Spawn a CLI agent via `sh -c`, scrubbed and sandboxed to `workdir`.
async fn run_cli(
    command: &str,
    workdir: &Path,
    timeout: Duration,
) -> Result<(AttemptOutcome, String)> {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", command])
        .current_dir(workdir)
        // No interactive input: an agent that waits for a keypress would hang
        // until the timeout instead of blocking the whole race.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Own process group, so a timeout can SIGKILL the WHOLE tree - a
        // `claude` CLI forks its own children, and kill_on_drop only reaps
        // the direct `sh`. Without this, a timed-out agent leaks a live
        // subprocess that keeps billing (the exact footgun we guard against).
        .process_group(0)
        .kill_on_drop(true);
    scrub_child_env(&mut cmd);

    let child = cmd
        .spawn()
        .with_context(|| format!("could not spawn agent command: {command}"))?;
    // Capture the group id (== the leader's pid) BEFORE wait_with_output
    // consumes the child, so the timeout branch can reap grandchildren.
    let pgid = child.id();
    // Register the group so a Ctrl-C anywhere kills this agent's whole tree
    // (otherwise a live `claude` keeps billing after agon dies).
    if let Some(pgid) = pgid {
        crate::cleanup::register_group(pgid);
    }

    let result = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Err(_elapsed) => {
            if let Some(pgid) = pgid {
                kill_process_group(pgid);
            }
            Ok((AttemptOutcome::TimedOut, String::new()))
        }
        Ok(Ok(output)) => {
            let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
            combined.push_str(&String::from_utf8_lossy(&output.stderr));
            let tail = tail_of(&combined, 2000);
            if output.status.success() {
                Ok((AttemptOutcome::Completed, tail))
            } else {
                Ok((
                    AttemptOutcome::Failed {
                        reason: format!("agent exited with {}", output.status),
                    },
                    tail,
                ))
            }
        }
        // The wait itself failed (rare I/O error). Do NOT `?` out here - that
        // would return before the unregister below and leak this pgid in the
        // Ctrl-C reaper registry, where after PID reuse reap_all could SIGKILL
        // an innocent process. Kill the group defensively and report a failed
        // attempt (last place), same as any other agent infra failure.
        Ok(Err(e)) => {
            if let Some(pgid) = pgid {
                kill_process_group(pgid);
            }
            Ok((
                AttemptOutcome::Failed {
                    reason: format!("failed waiting for the agent process: {e}"),
                },
                String::new(),
            ))
        }
    };
    // The group is reaped (finished or killed) - forget it either way.
    if let Some(pgid) = pgid {
        crate::cleanup::unregister_group(pgid);
    }
    result
}

/// Run a local Ollama model: one (or two) chat turns, then apply `<file>` blocks.
///
/// This is a first-class racer, same worktree and judge as claude/codex. It has
/// no shell tools; we snapshot the worktree into the prompt so the model can
/// see the files it is supposed to edit. `--rounds` is how it iterates: the
/// evolve loop feeds failing tests back, like a multi-turn session.
async fn run_local(
    model: &str,
    task: &str,
    workdir: &Path,
    timeout: Duration,
) -> Result<(AttemptOutcome, String)> {
    let snapshot = worktree_snapshot(workdir);
    let prompt = local_prompt(task, &snapshot);
    let deadline = Instant::now() + timeout;

    let reply = match chat_until(deadline, model, &prompt).await {
        Err(_elapsed) => return Ok((AttemptOutcome::TimedOut, String::new())),
        Ok(reply) => reply?,
    };

    let blocks = match patch::parse_file_blocks(&reply) {
        Ok(blocks) => blocks,
        Err(err) => {
            let retry = format!(
                "Your previous reply was not valid file blocks ({err:#}).\n\
                 Reply ONLY with one or more <file path=\"...\">...</file> blocks. No prose.\n\n\
                 TASK:\n{task}\n{snapshot}"
            );
            let reply2 = match chat_until(deadline, model, &retry).await {
                Err(_elapsed) => return Ok((AttemptOutcome::TimedOut, tail_of(&reply, 2000))),
                Ok(r) => r.context("local model retry failed")?,
            };
            patch::parse_file_blocks(&reply2)
                .context("local model reply was not valid <file> blocks")?
        }
    };
    patch::apply_file_blocks(workdir, &blocks)?;
    Ok((AttemptOutcome::Completed, tail_of(&reply, 2000)))
}

async fn chat_until(deadline: Instant, model: &str, prompt: &str) -> Result<Result<String>, ()> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(());
    }
    match tokio::time::timeout(left, crate::chat_once(model, prompt)).await {
        Err(_elapsed) => Err(()),
        Ok(r) => Ok(r),
    }
}

/// Text files in `workdir` the local model should see. Skips VCS/build dirs
/// and binaries. Capped so a huge repo does not blow the context window.
fn worktree_snapshot(workdir: &Path) -> String {
    const MAX_TOTAL: usize = 80_000;
    const MAX_FILE: usize = 24_000;
    let mut files = Vec::new();
    collect_source_files(workdir, workdir, &mut files);
    files.sort();
    let mut out = String::from("\n\nREPO SNAPSHOT (paths relative to the worktree):\n");
    let mut used = 0usize;
    let mut truncated = false;
    for rel in files {
        if used >= MAX_TOTAL {
            truncated = true;
            break;
        }
        let abs = workdir.join(&rel);
        let Ok(bytes) = std::fs::read(&abs) else {
            continue;
        };
        if bytes.contains(&0) || bytes.len() > MAX_FILE {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let block = format!(
            "\n<current path=\"{}\">\n{text}\n</current>\n",
            rel.display()
        );
        if used + block.len() > MAX_TOTAL {
            truncated = true;
            break;
        }
        out.push_str(&block);
        used += block.len();
    }
    if truncated {
        out.push_str("\n[truncated: more files not shown]\n");
    }
    out
}

fn collect_source_files(root: &Path, dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.')
            || matches!(
                name.as_ref(),
                "target" | "node_modules" | "dist" | "build" | "__pycache__" | "vendor"
            )
        {
            continue;
        }
        if path.is_dir() {
            collect_source_files(root, &path, out);
        } else if path.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_path_buf());
            }
        }
    }
}

/// The shared style contract every competitor receives with its task.
///
/// Same rules for everyone - a fairness requirement, not just taste: the judge
/// penalizes bloat (diff size ranks above speed), so every agent must hear the
/// same "write it like a senior engineer" brief or the comparison is rigged.
/// Lint count and the optional LLM rubric on ties are the measuring side.
pub fn styled_task(task: &str) -> String {
    format!(
        "{task}\n\n\
         STYLE RULES (you are competing; violations cost you the win):\n\
         - Make the smallest clean change that solves the task. No unrelated edits.\n\
         - No defensive bloat, no commented-out code, no TODO litter, no rambling comments.\n\
         - Match the repo's existing style and naming exactly.\n\
         - No new dependencies unless the task is impossible without one."
    )
}

/// The instruction wrapper that teaches a chat model the file-block protocol.
fn local_prompt(task: &str, snapshot: &str) -> String {
    format!(
        "You are a coding agent. Complete this task by rewriting whole files.\n\
         Reply ONLY with one or more blocks in exactly this format:\n\
         <file path=\"relative/path\">\n\
         ...complete new contents of that file...\n\
         </file>\n\
         No explanations outside the blocks.\n\nTASK:\n{task}{snapshot}"
    )
}

/// Last `max` bytes of `s`, on a char boundary (multi-byte-safe).
/// `pub(crate)` = visible to the rest of agon-core (the judge reuses it) but
/// not part of the library's public API.
pub(crate) fn tail_of(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.trim_end().to_string();
    }
    let mut start = s.len() - max;
    // Byte-slicing a UTF-8 string mid-character panics, so nudge forward to
    // the next character boundary first.
    while !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].trim_end().to_string()
}

/// SIGKILL an entire process group (children spawned with `process_group(0)`
/// become their own group leader, so their pid == their pgid). Best-effort:
/// if the group is already gone, `killpg` fails harmlessly.
pub(crate) fn kill_process_group(pgid: u32) {
    // SAFETY: killpg is a plain libc call with no memory effects; the worst a
    // stale/recycled pgid can do is fail with ESRCH, which we ignore.
    unsafe {
        libc::killpg(pgid as libc::pid_t, libc::SIGKILL);
    }
}

/// Quote a string for `sh -c` (single-quote wrapping, POSIX style).
pub(crate) fn shell_quote(s: &str) -> String {
    // In single quotes everything is literal except ' itself, which is spelled
    // '\'' (close quote, escaped quote, reopen quote).
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_command_substitutes_or_appends_the_task() {
        // Placeholder in the middle → task goes there (shell-quoted).
        assert_eq!(
            render_command("aider --message {task}", "fix it"),
            "aider --message 'fix it'"
        );
        // {prompt} is an accepted alias.
        assert_eq!(render_command("run {prompt}", "go"), "run 'go'");
        // No placeholder → appended (the historical custom: behavior).
        assert_eq!(
            render_command("mytool --yes", "do x"),
            "mytool --yes 'do x'"
        );
    }

    #[test]
    fn provider_rateability_follows_its_flag() {
        let rated = AgentSpec::Provider {
            name: "gemini".into(),
            command: "gemini {task}".into(),
            rateable: true,
        };
        let scratch = AgentSpec::Provider {
            name: "throwaway".into(),
            command: "x".into(),
            rateable: false,
        };
        assert!(rated.is_rateable());
        assert!(!scratch.is_rateable());
        assert_eq!(rated.name(), "gemini");
    }

    #[test]
    fn parses_claude_cost_from_json_trailer() {
        let json = r#"{"type":"result","result":"done","session_id":"x","total_cost_usd":0.0123,"usage":{}}"#;
        assert_eq!(parse_claude_cost(json), Some(0.0123));
        // Integer / no-decimal form.
        assert_eq!(parse_claude_cost(r#""total_cost_usd": 2 }"#), Some(2.0));
        // Absent field → None (e.g. capture was off, plain text output).
        assert_eq!(parse_claude_cost("just some text, no cost here"), None);
    }

    #[test]
    fn parses_every_spec_shape() {
        assert_eq!(
            AgentSpec::parse("ollama:qwen3.5:9b").unwrap(),
            AgentSpec::Local {
                model: "qwen3.5:9b".into()
            }
        );
        assert_eq!(
            AgentSpec::parse("claude").unwrap(),
            AgentSpec::Claude { model: None }
        );
        assert_eq!(
            AgentSpec::parse("claude:sonnet").unwrap(),
            AgentSpec::Claude {
                model: Some("sonnet".into())
            }
        );
        assert_eq!(
            AgentSpec::parse("codex").unwrap(),
            AgentSpec::Codex { model: None }
        );
        assert_eq!(
            AgentSpec::parse("codex:o3").unwrap(),
            AgentSpec::Codex {
                model: Some("o3".into())
            }
        );
        assert_eq!(
            AgentSpec::parse("custom:fixer=./fix.sh").unwrap(),
            AgentSpec::Custom {
                name: "fixer".into(),
                command: "./fix.sh".into()
            }
        );
        assert!(AgentSpec::parse("gpt-99").is_err());
    }

    #[test]
    fn personas_shape_name_and_task() {
        let surgical = builtin_persona("surgical").unwrap();
        let c = Contender {
            spec: AgentSpec::Claude { model: None },
            persona: Some(surgical),
        };
        // Distinct display name so it can compete with other personas.
        assert_eq!(c.name(), "claude@surgical");
        // The task carries the strategy prefix, then the base task.
        let task = c.task("fix the bug");
        assert!(task.contains("STRATEGY"));
        assert!(task.trim_end().ends_with("fix the bug"));

        // A plain contender is unchanged.
        let plain = Contender::plain(AgentSpec::Claude { model: None });
        assert_eq!(plain.name(), "claude");
        assert_eq!(plain.task("fix the bug"), "fix the bug");

        // Unknown persona name → None (the CLI turns this into a clear error).
        assert!(builtin_persona("nonsense").is_none());
    }

    #[test]
    fn styled_task_keeps_the_task_and_adds_the_contract() {
        let t = styled_task("fix the parser");
        assert!(t.starts_with("fix the parser"));
        assert!(t.contains("smallest clean change"));
    }

    #[test]
    fn shell_quote_defuses_injection() {
        // A task containing quotes/metacharacters must arrive as ONE literal
        // argument, not execute anything.
        assert_eq!(shell_quote("fix the bug"), "'fix the bug'");
        assert_eq!(shell_quote("don't"), r"'don'\''t'");
    }

    #[test]
    fn tail_is_char_boundary_safe() {
        let s = "héllo wörld".repeat(300);
        let t = tail_of(&s, 10);
        assert!(t.len() <= 10);
    }

    #[tokio::test]
    async fn custom_agent_edits_files_and_completes() {
        let tmp = tempfile::tempdir().unwrap();
        let spec = AgentSpec::Custom {
            name: "toucher".into(),
            // A one-line shell "agent": ignores the task arg, writes a file.
            command: "echo fixed > out.txt; true".into(),
        };
        let attempt = run(&spec, "whatever", tmp.path(), Duration::from_secs(10)).await;
        assert!(matches!(attempt.outcome, AttemptOutcome::Completed));
        assert!(tmp.path().join("out.txt").exists());
    }

    #[tokio::test]
    async fn timeout_kills_a_stuck_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let spec = AgentSpec::Custom {
            name: "sleeper".into(),
            // The runner appends the task as a final argument; the trailing
            // `#` comments it out so this really runs `sleep 30` (a bare
            // "sleep 30" would become `sleep 30 'nap'` - a usage error that
            // exits instantly instead of hanging. Ask the git log how we know.)
            command: "sleep 30 #".into(),
        };
        let started = Instant::now();
        let attempt = run(&spec, "nap", tmp.path(), Duration::from_millis(300)).await;
        assert!(matches!(attempt.outcome, AttemptOutcome::TimedOut));
        // Prove we waited ~300ms, not 30s: the child really was killed.
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn scrubbed_env_never_reaches_children() {
        std::env::set_var("ANTHROPIC_API_KEY", "sk-should-never-leak");
        std::env::set_var("GH_TOKEN", "ghs-should-never-leak");
        let tmp = tempfile::tempdir().unwrap();
        let spec = AgentSpec::Custom {
            name: "leak-check".into(),
            command:
                "printenv ANTHROPIC_API_KEY > leaked.txt; printenv GH_TOKEN >> leaked.txt; true"
                    .into(),
        };
        let attempt = run(&spec, "x", tmp.path(), Duration::from_secs(10)).await;
        assert!(matches!(attempt.outcome, AttemptOutcome::Completed));
        let leaked = std::fs::read_to_string(tmp.path().join("leaked.txt")).unwrap_or_default();
        assert!(
            leaked.trim().is_empty(),
            "secret leaked into the child environment"
        );
        std::env::remove_var("ANTHROPIC_API_KEY");
        std::env::remove_var("GH_TOKEN");
    }

    #[test]
    fn sensitive_env_names() {
        assert!(is_sensitive_env_var("openai_api_key"));
        assert!(is_sensitive_env_var("GH_TOKEN"));
        assert!(!is_sensitive_env_var("HOME"));
        assert!(!is_sensitive_env_var("STRIPE_TOKEN_PUBLIC"));
    }

    #[test]
    fn worktree_snapshot_includes_text_and_skips_noise() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("hello.txt"), "hi\n").unwrap();
        std::fs::create_dir(tmp.path().join("target")).unwrap();
        std::fs::write(tmp.path().join("target").join("junk"), "nope\n").unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        std::fs::write(tmp.path().join(".git").join("config"), "secret\n").unwrap();
        std::fs::write(tmp.path().join("blob.bin"), [0u8, 1, 2, 0]).unwrap();
        let snap = worktree_snapshot(tmp.path());
        assert!(snap.contains("hello.txt"), "source file missing");
        assert!(snap.contains("hi"));
        assert!(!snap.contains("junk"), "build dir leaked");
        assert!(!snap.contains("secret"), ".git leaked");
        assert!(!snap.contains("blob.bin"));
    }
}
