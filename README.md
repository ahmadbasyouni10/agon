# agon

[![ci](https://github.com/ahmadbasyouni10/agon/actions/workflows/ci.yml/badge.svg)](https://github.com/ahmadbasyouni10/agon/actions/workflows/ci.yml)
[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

**Race AI coding agents on one task. Your test suite picks the winner. Losers
feed the next generation.**

![agon racing three scripted agents; the test judge picks the winner](demo.gif)

`agon demo-race` is the GIF above: three fake agents, no API keys, ~5 seconds.

## What this is

One Rust **CLI** named `agon`. You run it in a git repo. It starts N agents on
the same task, each in its own git worktree, then ranks them by running **your
real tests**. Multi-round mode feeds the best diff plus the failing output into
the next generation until tests go green (or the round/budget cap stops it).

It is not an editor and not Claude Code. Those can *call* agon. Agon can also
*spawn* `claude` / `codex` / a local Ollama model as racers.

**Four ways to talk to the same binary:**

| How | When you use it |
|---|---|
| **CLI** | `agon race "..."` / `agon fix` in a terminal. This is the product. |
| **TUI** | `agon race --tui`. Same race, full-screen live view. |
| **Claude Code skill** | `/agon fix the parser`. Claude drives the binary with `--json`. |
| **MCP server** | `agon mcp`. Claude Desktop, Cursor, Codex, or any MCP client can call the same commands as tools. |

Install the binary once. The skill and MCP are just frontends.

## Install

```sh
cargo install --git https://github.com/ahmadbasyouni10/agon agon-cli
# that installs the `agon` binary
```

Then:

```sh
cd your-project
agon doctor          # git, claude, ollama, configured providers
agon init            # writes .agon.toml (detects cargo/npm/pytest/go)
agon demo-race       # no AI, proves the judge
agon fix             # find what is failing, race a fix
```

After a GitHub release you can also `cargo binstall agon-cli`. Completions:
`agon completions zsh > "${fpath[1]}/_agon"`.

## Daily commands

| command | what it does |
|---|---|
| `agon fix` | find the failing tests, race agents, save the patch |
| `agon race "<task>"` | race on an explicit task; `--rounds N` for the loop |
| `agon tdd "build X"` | write failing acceptance tests, then race to pass them |
| `agon verify` | race to break green code with a new failing test |
| `agon bench --tasks f` | many tasks, report card for this repo |
| `agon leaderboard` | Elo: which racer wins on this repo |
| `agon init` / `doctor` / `clean` | config, preflight, sweep leftovers |

`--json` on anything (scripts/CI). `--tui` on `race`. `--apply` only applies a
GREEN winner. Default is save the patch; you `git apply` it. A copy-paste
Action for your own repo is in `examples/github-action.yml`.

Patches land in `~/.agon/patches/winner-<timestamp>-<pid>.patch`.

## Agents (including local models)

`ollama:<model>` is a real racer, not a demo. It sees a snapshot of the
worktree, writes whole files, and is judged by the same tests as Claude. It
has no shell tools; use `--rounds 3` so failing tests feed the next attempt.

```sh
# free local only
agon race "fix the bugs in src/parse.rs" --agents ollama:qwen3.5:9b --rounds 3

# local vs your Claude subscription (pin the model)
agon race "fix the parser" --agents claude:sonnet,ollama:qwen3.5:9b

# two Claudes, different strategies
agon race "fix the parser" --agents claude:sonnet@surgical,claude:opus@bold
```

| spec | what runs | cost |
|---|---|---|
| `claude` | `claude -p` (CLI default model) | Claude subscription |
| `claude:sonnet` / `claude:opus` | `claude -p --model ...` | Claude subscription |
| `codex` / `codex:<model>` | `codex exec --full-auto` | OpenAI subscription |
| `ollama:<model>` | local Ollama, whole-file edits | free |
| `<name>` | `[providers.<name>]` in `.agon.toml` | depends |
| `custom:<name>=<cmd>` | any shell command (not rated) | - |

`ANTHROPIC_API_KEY` and `OPENAI_API_KEY` are stripped from every child, and so
is any env var whose name looks like a secret. A stray key must not switch
`claude -p` to pay-as-you-go. Agent-written code runs as your user: worktrees
isolate files, not the process.

Any CLI agent can be a rated racer:

```toml
# .agon.toml
[providers.gemini]
command = "gemini --yolo {task}"

[providers.aider]
command = "aider --yes-always --message {task}"

[providers.opencode]
command = "opencode run {task}"
```

Personas (`@surgical`, `@bold`, `@test-first`, `@cautious`) change the prompt
strategy, not the model. Combine: `claude:sonnet@bold`.

## Judge (deterministic)

Compare the first differing tier. An LLM never overrides a test result.
`--rubric ollama:...` or `--rubric claude` may break a *full quality tie* only.

1. produced an attempt (crashers last)
2. test command exits green
3. fewer failures, then more passes
4. fewer lint warnings
5. smaller diff
6. faster (last resort)

## Loop, config, ratings

`--rounds 3` rebuilds the next prompt from the best patch + failing output.
Stops on green, on the round cap, on two rounds with no quality progress, or
on `--budget`.

Flags beat repo `.agon.toml` beat `~/.config/agon/agon.toml` beat defaults.

```toml
# .agon.toml
test_cmd = "cargo test"
lint_cmd = "cargo clippy --all-targets"
agents   = "claude:sonnet,ollama:qwen3.5:9b"
rounds   = 3
apply    = "green-only"
```

Elo lives in `~/.agon/ratings.json` (per repo). History is
`~/.agon/history.jsonl`.

## Claude Code, MCP, TUI

**Skill** (needs the binary installed):

```
/plugin marketplace add ahmadbasyouni10/agon
/plugin install agon@agon
```

Then `/agon fix the failing test in src/parse.rs`.

**MCP** (Claude Desktop, Cursor, Codex, anything that speaks MCP):

```json
{ "mcpServers": { "agon": { "command": "agon", "args": ["mcp"] } } }
```

**TUI:** `agon race "fix the parser" --tui`

## How this is different

| | parallel agents | judged by real tests | evidence between rounds | ratings |
|---|---|---|---|---|
| **agon** | yes | yes, deterministic | yes | yes |
| editor best-of-N | yes | LLM judge | no | no |
| worktree managers (claude-squad, uzi) | yes | you | no | no |
| retry loops (ralph) | one agent | exit-on-green | same prompt | no |

## Learn the code

[docs/TOUR.md](docs/TOUR.md) is a sitting-by-sitting walkthrough of the engine.

```sh
cargo test
cargo run -p agon-cli -- demo-race
```

## License

MIT
