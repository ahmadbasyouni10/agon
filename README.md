# agon

**Race AI coding agents on one task. Your test suite picks the winner. Losers
feed the next generation.**

```
$ agon race "fix the failing date parser test" --rounds 3

⚑ baseline is RED (34 passed, 2 failed)

── ROUND 1/3 ──
▶ claude: started                    ▶ ollama:qwen3.5:9b: started
■ ollama:qwen3.5:9b: finished in 41.2s
⚖ ollama:qwen3.5:9b: tests RED (35 passed, 1 failed) · 12 changed lines · 41.2s
■ claude: finished in 88.7s
⚖ claude: tests RED (35 passed, 1 failed) · 6 changed lines · 88.7s
── round 1 best: claude — tests RED (35 passed, 1 failed) · 6 changed lines ──

── ROUND 2/3 ──          ← every agent now sees claude's diff + the exact failure
⚖ claude: tests GREEN (36 passed) · 9 changed lines · 71.3s

=== VERDICT (base a1b2c3d4e5f6) ===
🥇 claude — tests GREEN (36 passed) · 9 changed lines · 71.3s
🥈 ollama:qwen3.5:9b — tests RED (35 passed, 1 failed) · 12 changed lines

winning patch saved to ~/.agon/last-winner.patch
```

Think *AlphaEvolve for your repo*: N agents attempt the same task in parallel —
each in its own isolated git worktree — a deterministic judge runs your repo's
**real tests** in each attempt, and in multi-round mode the best diff plus the
exact failing output seed the next generation's prompts until the suite goes
green. Over time, a persistent Elo leaderboard answers a question nothing else
does: **which model actually wins on *your* codebase.**

## Why this exists

- **One-shot best-of-N is table stakes** (your editor probably does it). The
  differentiators here: the *evolutionary loop* (evidence flows between
  generations), the *deterministic judge* (an LLM never overrides a test
  result), and *ratings over time*.
- **Loops without guardrails burn money.** Agon's loop exits on green, caps
  rounds, and stops on plateau (two rounds without quality improvement — and
  "0.2s faster with the same wrong answer" does not count as improvement).
- **Your repo is never touched.** Agents work in throwaway worktrees that
  delete themselves; the only output is a patch you review and apply.

## Install & first run

```sh
cargo install --git https://github.com/ahmadbasyouni10/agon agon-cli
cd your-project
agon init                                # detects your test command → .agon.toml
agon race "make the flaky auth test pass"
```

Zero-setup proof it works (no AI calls, ~5 seconds): `agon demo-race`.

## Use it from Claude Code (the `/agon` skill)

Agon ships as a Claude Code plugin — install it and type `/agon` in any repo to
have Claude drive races for you, keeping context across rounds:

```
/plugin marketplace add ahmadbasyouni10/agon
/plugin install agon@agon
```

Then, in a repo: `/agon fix the failing test in src/parse.rs`. (The skill calls
the `agon` binary, so `cargo install` it first — see above.)

## The judge (published, deterministic)

Contenders are ranked by strict priority — compare on the first tier; only on
a tie move to the next:

1. produced an attempt at all (crashers rank last)
2. **test command exits green**
3. fewer failing tests
4. more passing tests
5. fewer lint warnings (`lint_cmd`, e.g. clippy — cleanliness beats size)
6. smaller diff (a 2-line fix beats a 500-line rewrite that also passes)
7. wall-clock time (last resort)

Every agent also receives the same style contract with its task (smallest
clean change, no bloat, match repo style) — fairness requires identical briefs.

## Agents

| spec | what runs | cost |
|---|---|---|
| `claude` | official `claude` CLI, headless | your Claude subscription |
| `codex` | official `codex` CLI | your OpenAI subscription |
| `ollama:<model>` | local model via Ollama, whole-file edit protocol | free |
| `custom:<name>=<cmd>` | any shell command (task appended as arg) | — |

`ANTHROPIC_API_KEY`/`OPENAI_API_KEY` are scrubbed from every agent process, so
a stray key can never silently switch a subscription CLI to pay-as-you-go.

## Interfaces

- **CLI** — everything above; `--json` for scripts/CI (progress on stderr,
  pure JSON on stdout).
- **`--tui`** — full-screen cockpit: watch the race live, then scroll through
  contenders, read each diff with syntax coloring, and apply *whichever one
  you pick* (applying a RED contender warns loudly and asks twice).
- **`/agon` Claude Code skill** — talk to your races conversationally; the
  conversation carries context between rounds.

## Config

Flags > `.agon.toml` (repo) > `~/.config/agon/agon.toml` (global) > defaults.

```toml
# .agon.toml
test_cmd = "cargo test"
lint_cmd = "cargo clippy --all-targets"
agents   = "claude,ollama:qwen3.5:9b"
rounds   = 3
apply    = "green-only"   # auto-apply the winner only when tests pass
```

## Leaderboard

```
$ agon leaderboard
#   agent                        rating   races   wins
1   claude                         1063      12      9
2   ollama:qwen3.5:9b               937      12      3
```

Every race updates persistent Elo ratings (`~/.agon/ratings.json`); history is
append-only JSONL (`~/.agon/history.jsonl`). Upsets move ratings hard — if the
free local model starts beating claude on your repo, you'll see it fast.

## How is this different from…

| | parallel agents | judged by real tests | evidence loop between rounds | ratings over time |
|---|---|---|---|---|
| **agon** | ✅ | ✅ deterministic | ✅ | ✅ |
| editor best-of-N | ✅ | LLM judge | ❌ | ❌ |
| worktree managers (uzi, claude-squad) | ✅ | you, manually | ❌ | ❌ |
| plain retry loops (ralph) | ❌ one agent | exit-on-green | same prompt each time | ❌ |

## Built with

Rust · tokio (`JoinSet`, mpsc channels, `kill_on_drop` process control) ·
git worktrees with RAII cleanup · ratatui · clap. Engine (`agon-core`) and
frontends (`agon-cli`) are separate crates joined only by an event channel.

## Status

Active. Phases 1–6 of the [roadmap](ROADMAP.md) are built: worktree isolation,
agents, judge, parallel race, evolutionary loop, config/init/JSON/history,
Elo leaderboard, TUI cockpit. Coming: OpenSkill ratings, AI quality rubric on
exact ties (subscription/local only), flaky-test rerun, release binaries.
