//! Run history — one JSON line per race, appended to `~/.agon/history.jsonl`.
//!
//! Two consumers: humans (`grep`/`jq` your past races) and the ratings system
//! (every record is a rated match result). JSONL because append-only never
//! corrupts on crash and needs no database — one line, one fact, forever.

use std::path::PathBuf;

use agon_core::race::RaceOutcome;
use anyhow::{Context, Result};
use serde::Serialize;

#[derive(Serialize)]
struct HistoryRecord<'a> {
    /// Seconds since the Unix epoch — universal, timezone-free.
    ts: u64,
    repo: String,
    task: &'a str,
    rounds_run: usize,
    /// Agent names in FINAL RANKED ORDER (winner first) with their headline.
    ranked: Vec<RankedEntry<'a>>,
    winner_green: bool,
}

#[derive(Serialize)]
struct RankedEntry<'a> {
    agent: &'a str,
    explanation: &'a str,
}

/// Append one race to the history log. Failing to record history must never
/// fail the race itself — the caller decides whether to surface the error.
pub fn append(
    repo: &std::path::Path,
    task: &str,
    rounds_run: usize,
    outcome: &RaceOutcome,
) -> Result<()> {
    let record = HistoryRecord {
        ts: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        repo: repo.display().to_string(),
        task,
        rounds_run,
        ranked: outcome
            .verdicts
            .iter()
            .map(|v| RankedEntry {
                agent: &v.agent,
                explanation: &v.explanation,
            })
            .collect(),
        // "verified green" everywhere else means green AND a non-empty suite;
        // a 0-tests-ran pass verified nothing, so don't log it as a real green.
        winner_green: outcome
            .winner()
            .map(|w| w.score.green && !w.score.empty_suite)
            .unwrap_or(false),
    };

    let path = history_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("could not create ~/.agon")?;
    }
    let mut line = serde_json::to_string(&record).context("could not serialize history record")?;
    line.push('\n');
    // OpenOptions append = atomic-enough for single-user JSONL: each write is
    // one line, and a torn final line is detectable (invalid JSON) and skippable.
    use std::io::Write;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("could not open {}", path.display()))?
        .write_all(line.as_bytes())
        .context("could not append history line")?;
    Ok(())
}

fn history_path() -> Result<PathBuf> {
    let home = std::env::var("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".agon/history.jsonl"))
}
