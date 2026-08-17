# agon

[![ci](https://github.com/ahmadbasyouni10/agon/actions/workflows/ci.yml/badge.svg)](https://github.com/ahmadbasyouni10/agon/actions/workflows/ci.yml)
[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Race a few AI coding agents on the same task. Your test suite picks the winner.

![agon racing three scripted agents; the test judge picks the winner](demo.gif)

`agon demo-race` is the GIF: three fake agents, no API keys, about five seconds.

## What this is

`agon` is a CLI. Run it in a git repo. It starts N agents on the same task,
each in its own git worktree, then ranks them by running **your real tests**.

`--rounds 3` feeds the best diff plus the failing output into the next try,
until tests go green or you hit the round / budget cap.

It is not an editor. Claude Code or Cursor can call it. It can also spawn
`claude`, `codex`, or a local Ollama model as the racers.

Same binary, a few ways in:

| | |
|---|---|
| CLI | `agon race "..."` / `agon fix` |
| TUI | `agon race --tui` |
| Claude Code | `/agon fix the parser` |
| MCP | `agon mcp` (any MCP client) |

## Install

```sh
cargo install --git https://github.com/ahmadbasyouni10/agon agon-cli
```

That puts an `agon` binary on your PATH.

```sh
cd your-project
agon doctor          # git, claude, ollama, configured providers
agon init            # writes .agon.toml (detects cargo / npm / pytest / go)
agon demo-race       # no AI, proves the judge
agon fix             # find what's failing, race a fix
```

Completions: `agon completions zsh > "${fpath[1]}/_agon"`

## Commands

| command | what it does |
|---|---|
| `agon fix` | find the failing tests, race agents, save the patch |
| `agon race "<task>"` | race on a task you write; `--rounds N` to iterate |
| `agon tdd "build X"` | write failing tests first, then race to pass them |
| `agon verify` | race to break green code with a new failing test |
| `agon bench --tasks f` | many tasks, who wins on this repo |
| `agon leaderboard` | Elo over past races on this repo |
| `agon init` / `doctor` / `clean` | config, preflight, sweep leftovers |

`--json` on any command (scripts / CI). `--tui` on `race`. `--apply` only
applies a GREEN winner. Default is save the patch; you `git apply` it.

Patches land in `~/.agon/patches/winner-<timestamp>-<pid>.patch`.

A copy-paste GitHub Action for your own repo is in `examples/github-action.yml`.

## Agents

```sh
# local only
agon race "fix the bugs in src/parse.rs" --agents ollama:qwen3.5:9b --rounds 3

# local vs Claude (pin the model)
agon race "fix the parser" --agents claude:sonnet,ollama:qwen3.5:9b

# same model, two strategies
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

`ollama:<model>` gets a snapshot of the worktree in the prompt (it has no
shell tools). Use `--rounds` so failing tests feed the next attempt.

Agon strips `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, and anything else that
looks like a secret from child processes, so `claude -p` stays on your
subscription. Agent-written code still runs as you; worktrees isolate
files, not the process.

Any CLI can be a racer:

```toml
# .agon.toml
[providers.gemini]
command = "gemini --yolo {task}"

[providers.aider]
command = "aider --yes-always --message {task}"

[providers.opencode]
command = "opencode run {task}"
```

`@surgical`, `@bold`, `@test-first`, `@cautious` change the prompt
strategy, not the model. You can combine them: `claude:sonnet@bold`.

## Judge

First differing tier wins. An LLM never overrides a test result.
`--rubric ollama:...` or `--rubric claude` can break a full quality tie,
and that's it.

1. produced an attempt (crashers last)
2. test command exits green
3. fewer failures, then more passes
4. fewer lint warnings
5. smaller diff
6. faster (last resort)

## Loop, config, ratings

`--rounds 3` rebuilds the next prompt from the best patch + failing output.
Stops on green, the round cap, two rounds with no quality progress, or
`--budget`.

Flags beat repo `.agon.toml` beat `~/.config/agon/agon.toml` beat defaults.

```toml
# .agon.toml
test_cmd = "cargo test"
lint_cmd = "cargo clippy --all-targets"
agents   = "claude:sonnet,ollama:qwen3.5:9b"
rounds   = 3
apply    = "green-only"
```

Elo: `~/.agon/ratings.json` (per repo). History: `~/.agon/history.jsonl`.

## Claude Code, MCP, TUI

Skill (binary already installed):

```
/plugin marketplace add ahmadbasyouni10/agon
/plugin install agon@agon
```

Then `/agon fix the failing test in src/parse.rs`.

MCP:

```json
{ "mcpServers": { "agon": { "command": "agon", "args": ["mcp"] } } }
```

TUI: `agon race "fix the parser" --tui`

## How this is different

| | parallel agents | judged by real tests | evidence between rounds | ratings |
|---|---|---|---|---|
| **agon** | yes | yes, deterministic | yes | yes |
| editor best-of-N | yes | LLM judge | no | no |
| worktree managers (claude-squad, uzi) | yes | you | no | no |
| retry loops (ralph) | one agent | exit-on-green | same prompt | no |

## License

MIT
