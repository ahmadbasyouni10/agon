---
name: agon
description: Race AI coding agents (claude, codex, local ollama) on a task in the current repo via the agon CLI; judge by real tests, iterate rounds, review/apply the winning patch. Use when the user types /agon or asks to "race agents" on a task.
---

# /agon — drive the Agon race engine from Claude Code

Agon is a Rust CLI (`agon`) that races N coding agents on one task, each in an
isolated git worktree, judged by the repo's real test suite. You are the
conversational layer on top: keep context across races, interpret results, and
decide follow-ups WITH the user.

## Ensure the binary exists

```sh
command -v agon || echo "not installed"
```

If it's missing, tell the user to install it once:
`cargo install --git https://github.com/ahmadbasyouni10/agon agon-cli`
(or `cargo install --path crates/agon-cli` from a local clone). Don't try to
build it yourself unless they ask.

## Running a race

1. If the repo has no `.agon.toml`, run `agon init` first (auto-detects the
   test command) and show the user what it detected.
2. Run with JSON output; progress streams to stderr, the result is JSON on stdout:
   `agon race "<task>" --json [--rounds 3] [--agents ...]`
   - Default agents are `claude,ollama:qwen3.5:9b`. The `claude` agent spends
     the user's Claude subscription credits — if the task looks trivial, offer
     `--agents ollama:qwen3.5:9b` (free, needs `ollama serve`) first.
   - Use `--rounds 3` when the task likely needs iteration; 1 for mechanical fixes.
     A single round that ends red will itself suggest rerunning with --rounds.
3. Parse the JSON: `outcome.verdicts` is ranked best-first; each has `agent`,
   `score` (green/passed/failed/lint_warnings/diff_lines), `explanation`,
   `patch`, `test_tail`. Also `rounds_run`, `stop_reason`, `outcome.baseline`,
   `patch_file`, `applied`.

## Reporting to the user

- Lead with the podium (agent + explanation per contender) and whether the
  winner is GREEN. Compare against `baseline` ("fixed the 2 failing tests").
- Show the winner's patch as a diff block if short; summarize if long.
- NEVER apply a patch without the user saying so. When they approve, re-run
  with `--apply` (applies only a GREEN winner) or `git apply <patch_file>`.
  A RED winner: warn clearly before any apply.

## Context across follow-ups

This is the point of /agon over the raw CLI: when the user says "now also
handle X" or "that broke Y", craft the next race's task string yourself —
include what the previous winner did and what must change. Keep tasks specific
and testable; if no test captures the ask, offer to write one FIRST (a race is
only as good as its judge).

## Other commands

- `agon leaderboard` — skill ratings across all races on this machine.
- `agon race --tui ...` — interactive full-screen cockpit; suggest the user
  run this themselves in their terminal (don't launch it from a tool call).
- History lives at `~/.agon/history.jsonl` (jq-able).
