# agon

[![ci](https://github.com/ahmadbasyouni10/agon/actions/workflows/ci.yml/badge.svg)](https://github.com/ahmadbasyouni10/agon/actions/workflows/ci.yml)
[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

**Race AI coding agents on one task. Your test suite picks the winner. Losers
feed the next generation.**

![agon racing three agents; the deterministic judge picks a winner](demo.gif)

*Zero-setup: `agon demo-race` runs the race above with three scripted agents —
no AI keys, no network. The multi-round evolutionary loop looks like this:*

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
# any one of:
cargo install --git https://github.com/ahmadbasyouni10/agon agon-cli   # from source
cargo binstall agon-cli                                                # prebuilt binary (no compile)
brew install ahmadbasyouni10/agon/agon                                 # macOS/Linux via Homebrew

cd your-project
agon doctor                              # check git/claude/ollama are ready
agon fix                                 # zero-config: fix whatever's failing
```

Shell completions and a man page ship with the binary:

```sh
agon completions zsh > "${fpath[1]}/_agon"   # (bash|zsh|fish|powershell|elvish)
agon man > /usr/local/share/man/man1/agon.1
```

Zero-setup proof it works (no AI calls, ~5 seconds): `agon demo-race`.

## Commands

| command | what it does |
|---|---|
| `agon fix` | **the daily driver** — finds the failing test, races agents, hands you the patch. Zero config. |
| `agon race "<task>"` | race agents on an explicit task; `--rounds N` for the evolutionary loop |
| `agon tdd "build X"` | greenfield: an agent writes acceptance tests first, then agents race to pass them |
| `agon verify` | red-team: agents compete to *break* your code with a failing test |
| `agon bench --tasks f` | benchmark models on a gauntlet across THIS repo → report card |
| `agon leaderboard` | which model actually wins on this repo (per-repo Elo) |
| `agon init` · `agon doctor` · `agon clean` | detect config · preflight check · sweep after a crash |

Add `--tui` to `race` for the full-screen cockpit; `--json` to anything for scripts.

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
| `<name>` | a `[providers.<name>]` you defined (see below) | depends |
| `custom:<name>=<cmd>` | any shell command, inline (not rated) | — |

`ANTHROPIC_API_KEY`/`OPENAI_API_KEY` are scrubbed from every agent process, so
a stray key can never silently switch a subscription CLI to pay-as-you-go.

**Bring any agent — providers.** agon isn't limited to claude/codex. Define any
CLI coding agent in `.agon.toml` and it becomes a first-class, *rated*,
persona-capable racer (`{task}` is the task, shell-quoted; omit it to append):

```toml
[providers.gemini]
command = "gemini --yolo {task}"

[providers.aider]
command = "aider --yes-always --message {task}"

[providers.opencode]
command = "opencode run {task}"
```

Then `agon race "..." --agents claude,gemini,aider`. A provider name can even
override a built-in (point `claude` at a specific model). `agon doctor` checks
each configured provider's binary is installed.

### Personas — the same model, different strategies

Append `@persona` to make one model compete against itself under different
strategies, each with its own name and rating:

```sh
agon race "fix the parser" --agents claude@surgical,claude@bold,claude@test-first
```

Built-in personas: `surgical` (smallest clean change), `bold` (root-cause
refactor), `test-first` (write a test, then fix), `cautious` (minimal, low-risk).
Which strategy wins on *your* code becomes leaderboard data.

## Modes beyond fixing tests

The engine is the same race + deterministic judge; the framing changes:

- **`agon tdd "build a rate limiter"`** — no tests yet? An agent writes the
  acceptance tests first (they must fail), then agents race to pass them.
  `--apply` writes both the tests and the winning implementation.
- **`agon verify`** — inverts the game: every agent tries to *break* your code
  by writing a test that fails against it. The cleanest exploit wins; if none
  break it, your code held up. Requires a green baseline.
- **`agon race --synthesize`** — after the race, a synthesizer agent merges the
  best ideas from every attempt into one patch, kept only if the judge says it
  beats the winner (mixture-of-agents for code).
- **`agon bench --tasks bench.txt`** — race a gauntlet of tasks across your
  agents and get a report card: which model wins on *this* repo.

## Interfaces

- **CLI** — everything above; `--json` for scripts/CI (progress on stderr,
  pure JSON on stdout).
- **`--tui`** — full-screen cockpit: watch the race live, then scroll through
  contenders, read each diff with syntax coloring, and apply *whichever one
  you pick* (applying a RED contender warns loudly and asks twice).
- **`/agon` Claude Code skill** — talk to your races conversationally; the
  conversation carries context between rounds.
- **MCP server** — `agon mcp` speaks the Model Context Protocol over stdio, so
  any MCP client (Claude Desktop, etc.) can drive races as tools (`agon_race`,
  `agon_fix`, `agon_tdd`, `agon_verify`, `agon_bench`, `agon_leaderboard`,
  `agon_doctor`). Point your client at it:

  ```json
  { "mcpServers": { "agon": { "command": "agon", "args": ["mcp"] } } }
  ```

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

Active. Built: worktree isolation, agents + personas, deterministic judge,
parallel race, evolutionary loop, the daily `fix`/`clean`/`doctor` commands,
four modes (synthesis, tdd, verify, bench), per-repo Elo leaderboard, config/
init/JSON/history, the World-Cup TUI cockpit, Ctrl-C-safe process reaping, and
CI. Coming: OpenSkill ratings, `stream-json` cost capture, MCP server mode.
