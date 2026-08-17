# Agon code tour

Read this with the source open. One sitting = one file. After each sitting,
run the command at the bottom. If you cannot explain the file in three
sentences, you are not done.

How to use this: open the file, skim top to bottom, then come back here and
read the walkthrough. The walkthrough names the exact functions. Do not try
to memorize the whole repo.

```sh
cargo test -q
cargo run -q -p agon-cli -- demo-race
```

---

## What this program is (2 minutes)

You give Agon a task and a repo. It:

1. Pins the current git commit (the starting line).
2. Makes N cheap copies of the repo (git worktrees).
3. Runs N coding agents at the same time, one per copy.
4. Runs *your* test command in each copy.
5. Ranks them by evidence: green beats red, then fewer failures, then
   smaller diff, then speed. An LLM never overrides a test result.
6. Saves the winner's patch. Your real checkout is never edited unless
   you say `--apply`.

If you pass `--rounds 3`, losers die and the next round sees the best
patch plus the exact failing test output. That is the evolve loop.

**Mental model:** fork N workers, each mutates a private copy, a
deterministic referee picks a winner.

---

## How the crates fit

```
agon-cli  (the binary you type: agon race ...)
    |
    |  mpsc channel of RaceEvent
    v
agon-core (the library: worktrees, agents, judge, race, evolve)
```

`agon-core` has no `main`. It is a library. `agon-cli` parses flags,
calls the library, prints what comes back. The TUI and the MCP server
are also just consumers of the same events. That split is why adding a
UI does not rewrite the engine.

---

## How one race flows (under the hood)

```
main.rs          parse flags -> RaceConfig, open an mpsc channel
race.rs          head_sha, prune, spawn N tasks into a JoinSet
  worktree.rs    WorktreeGuard::create (isolated checkout)
  agent.rs       run claude / ollama / custom inside that path
  patch.rs       (ollama only) write <file> blocks, refuse path escape
  judge.rs       run your tests, parse counts, build a Score
  worktree.rs    diff_stats, then Drop deletes the checkout
race.rs          sort by cmp_scores, optional rubric on exact ties
main.rs          print podium, save patch
```

If `--rounds > 1`, `evolve.rs` wraps that loop and `feedback.rs` builds
the next prompt.

---

## Sitting 1: `crates/agon-core/src/worktree.rs`

**Job:** give each agent its own checkout, then delete it.

A worktree is a second working directory on the same repo. History is
shared (cheap). Files and branch are private (no collisions).

### Types

`WorktreeGuard` holds three owned values: `repo`, `worktree_path`,
`branch`. Fields are private. You create one with `create`, you read
the path with `path()`, and when the value dies, `Drop` runs cleanup.

**RAII:** resource lifetime = value lifetime. Same idea as a unique_ptr.
If the function returns early with `?`, Drop still runs.

### Functions to read

| Function | What it does |
|---|---|
| `create` | `git worktree add -b <branch> <path> <base>` then register for Ctrl-C |
| `path` | borrow the directory (`&Path`) so agent/judge can `cd` there |
| `Drop` | blocking `git worktree remove` + `git branch -D` |
| `head_sha` | `git rev-parse HEAD`: the fair starting line |
| `prune` | `git worktree prune`: recover from a crash |
| `diff_stats` | `git add -A` then numstat + full patch vs base |
| `cleanup` | best-effort delete, used by Drop and crash recovery |

### Rust to lock in

- **`Path` vs `PathBuf`:** `&Path` is a view (like `&str`). `PathBuf` is
  owned (like `String`). The guard *keeps* paths after the caller
  returns, so it stores `PathBuf`. `create` takes `&Path` and copies
  with `to_path_buf()`.
- **`async` / `.await`:** `create` waits on git without blocking the
  other agents. `Drop` cannot be async, so it uses `std::process`.
- **`Result` / `?` / `bail!`:** errors are values. `?` means "if Err,
  return it now."
- **`!Send`:** we do not use `git2` because its worktree type cannot
  move between threads. Agon is parallel, so we shell out to `git`.

### How it connects

`race.rs` calls `head_sha` once, then `create` per agent, then
`diff_stats` after the agent finishes. The patch string outlives the
guard. That is the product.

```sh
cargo test -p agon-core worktree -- --nocapture
```

---

## Sitting 2: `crates/agon-core/src/patch.rs`

**Job:** turn an Ollama chat reply into file writes, safely.

Claude and Codex edit files themselves (they are real CLIs). A local
chat model only returns text. The contract is whole-file blocks:

```
<file path="src/lib.rs">
...complete new contents...
</file>
```

Whole files, not diffs: small models emit broken hunks. The tradeoff is
this only works well on small files.

### Functions to read

| Function | What it does |
|---|---|
| `parse_file_blocks` | state machine: outside a tag / inside a tag |
| `validate_relative` | reject `..`, `/`, Windows prefixes |
| `apply_file_blocks` | write, but canonicalize so a symlink cannot escape |

**Untrusted input:** the model can say `path="../../.ssh/authorized_keys"`.
Checking the string for `../` is not enough. A symlink `link -> /etc`
plus path `link/passwd` resolves outside at write time. That is why
apply also checks the real filesystem.

### Rust to lock in

- **`Result`:** parse failures are `Err`, not panics.
- **`Component`:** Rust's way of splitting a path. `ParentDir` is `..`.
- **State machine with `Option`:** `None` = not in a block, `Some` =
  collecting lines. Enums/Options make illegal states hard.

```sh
cargo test -p agon-core patch -- --nocapture
```

---

## Sitting 3: `crates/agon-core/src/agent.rs`

**Job:** run one brain in one worktree.

### The enum (the whole provider model)

```text
AgentSpec::Local { model }     ollama chat + patch.rs
AgentSpec::Claude { model }    shell out to `claude -p`
AgentSpec::Codex { model }     shell out to `codex exec`
AgentSpec::Custom { name, command }   tests and one-off scripts
AgentSpec::Provider { ... }    anything in .agon.toml [providers.*]
```

Dispatch is `match`, not `Box<dyn Trait>`. Native `async fn` in traits
is not dyn-compatible. The enum also makes every backend visible in one
place.

`claude` uses the CLI's default model. `claude:sonnet` (or `claude:opus`)
passes `--model`. Same for `codex:o3`. Ollama always needs a model:
`ollama:qwen3.5:9b`. Local models are real racers: Agon dumps a snapshot of
the worktree into the prompt so they can see the files. They still have no
shell tools; `--rounds` is how they iterate.

### Functions to read

| Function | What it does |
|---|---|
| `AgentSpec::parse` | CLI string -> enum |
| `run` | match on the spec, return an `Attempt` |
| `run_cli` | `sh -c`, scrub secrets, own process group, timeout |
| `run_local` | snapshot the worktree, one Ollama turn (retry if blocks invalid) |
| `is_sensitive_env_var` | `API_KEY` / `TOKEN` / `SECRET` / `PASSWORD`, except `_PUBLIC` |
| `kill_process_group` | SIGKILL the whole tree (claude forks children) |
| `styled_task` | same style contract for every racer (fairness) |

**Timeout:** `tokio::time::timeout` + `kill_on_drop(true)` +
`process_group(0)`. Killing only `sh` would leave a live `claude`
billing you.

**Env scrub:** a stray `ANTHROPIC_API_KEY` makes `claude -p` bill
pay-as-you-go instead of the subscription. Tests and lint run
agent-written code, so they get the same scrub.

### Rust to lock in

- **Enums + exhaustive match:** add a backend, the compiler lists every
  `match` you forgot.
- **`Duration` / `Instant`:** wall clock for the score's last tie-break.
- **`unsafe` `killpg`:** tiny, documented. Worst case the pid is gone.

```sh
cargo test -p agon-core agent -- --nocapture
```

---

## Sitting 4: `crates/agon-core/src/judge.rs`

**Job:** run the repo's real tests and rank. This is the product.

### Score fields (priority order)

1. `attempted`: crashers last
2. `green`: test command exit 0
3. empty-suite penalty: green with 0 tests verified nothing
4. modified-tests penalty: green that edited the tests is suspect
5. red-idle penalty: red that changed nothing is almost a no-show
6. fewer `failed`, more `passed`
7. fewer `lint_warnings`
8. smaller `diff_lines`
9. faster `duration_ms`

`cmp_scores` returns `Less` when `a` is *better* (so `sort_by` puts the
winner first). Manual `Ord`, not `#[derive]`, because half the fields
rank descending.

`cmp_quality` is the same without duration. The evolve loop uses that
so "3ms faster, same wrong answer" is not progress.

### Functions to read

| Function | What it does |
|---|---|
| `run_tests` | sandboxed `sh -c`, timeout, parse counts |
| `parse_test_counts` | cargo, then pytest, then jest/mocha, go, JUnit |
| `cmp_scores` / `cmp_quality` | the published ranking |
| `diff_touches_tests` | anti-cheat: did the patch edit test files? |
| `explain` | one-line verdict text |

An LLM rubric (`rubric.rs`) may run *after* this, and *only* when
`cmp_quality` is Equal. It cannot make a red beat a green.

```sh
cargo test -p agon-core judge -- --nocapture
```

---

## Sitting 5: `crates/agon-core/src/race.rs`

**Job:** run everyone in parallel and return ranked verdicts.

### The `'static` lesson

`tokio::spawn` requires the future to be `'static`: it may outlive the
function that spawned it. So it cannot borrow `repo` from the stack.
That is why you see `let repo = repo.to_path_buf()` before spawn.
Clone at the boundary, then the task owns its data.

`Send` means the value can move to another thread. Tokio's runtime
does that. `PathBuf` and `String` are Send. `git2::Worktree` is not.

### Functions to read

| Function | What it does |
|---|---|
| `run_race` | pin HEAD, then `run_race_from_base` |
| `run_race_from_base` | prune, optional baseline, JoinSet, sort, rubric |
| `attempt_and_judge` | one agent: worktree -> run -> diff -> tests -> Score |
| `probe_baseline` | tests on untouched base (what was already broken?) |

`JoinSet` is a bag of tasks you drain in completion order. A semaphore
(`AGON_JOBS`) caps how many run at once so an 8-agent race does not
melt the laptop.

The engine never prints. It sends `RaceEvent`s on an `mpsc` channel.
CLI and TUI are two receivers.

```sh
cargo test -p agon-core race -- --nocapture
```

---

## Sitting 6: `crates/agon-cli/src/main.rs`

**Job:** flags in, events out. Thin on purpose.

`clap` derive: `Cli` -> `Cmd` enum (`Race`, `Fix`, `Tdd`, ...). Each
arm builds a `RaceConfig` and calls the library.

Config layers: flags > repo `.agon.toml` > `~/.config/agon/agon.toml`
> defaults. That lives in `config.rs`.

Watch `run_headless` and the event loop that prints `RaceEvent`s.
Channel close = race over. No extra "done" flag.

```sh
cargo test -p agon-cli -- --nocapture
cargo run -q -p agon-cli -- demo-race
```

---

## Sitting 7: `feedback.rs` + `evolve.rs`

**Job:** generations, not a one-shot.

`feedback::rematch_prompt` builds round 2+'s task: original task +
best diff in a ` ```diff ` fence + failing test tail + "do better."

`evolve::run_generations` loops:

1. Round 1 = user's task. Later rounds = rematch prompt.
2. Stop on green.
3. Stop at `--rounds`.
4. Stop on plateau: two rounds with no `cmp_quality` improvement.
5. Stop if `--budget` is hit.

That is a state machine. The state is `rounds`, `best_round`,
`stale_rounds`. The `StopReason` enum is what you print.

```sh
cargo test -p agon-core evolve -- --nocapture
cargo test -p agon-core feedback -- --nocapture
```

---

## Later (same engine, different wrapper)

| File | Command | Twist |
|---|---|---|
| `tdd.rs` | `agon tdd "build X"` | one agent writes failing tests, then a race from that commit |
| `verify.rs` | `agon verify` | race to *break* green code with a new failing test |
| `bench.rs` | `agon bench --tasks f` | many tasks, tally wins/greens |
| `synthesis.rs` | `agon race --synthesize` | merge diffs, keep only if judge says it is better |
| `rubric.rs` | `--rubric ollama:...` | LLM picks readability on a full quality tie |
| `tui.rs` | `agon race --tui` | same events, full-screen view |
| `ratings.rs` | `agon leaderboard` | Elo per repo |
| `cleanup.rs` | Ctrl-C | kill process groups + leftover worktrees |

Learn `attempt_and_judge` and `run_race_from_base`. Everything else
is a costume.

```sh
cargo test -p agon-core tdd verify bench synthesis rubric ratings -- --nocapture
```

---

## How you pick models

| You type | What runs |
|---|---|
| `claude` | `claude -p` with the CLI's default model |
| `claude:sonnet` | `claude -p --model sonnet` |
| `claude:opus` | `claude -p --model opus` |
| `codex` | `codex exec --full-auto` (CLI default) |
| `codex:o3` | same, plus `--model o3` |
| `ollama:qwen3.5:9b` | local Ollama, that exact tag |
| `gemini` | only if you defined `[providers.gemini]` in `.agon.toml` |

Examples:

```sh
agon race "fix the parser" --agents claude:sonnet,ollama:qwen3.5:9b
agon race "fix the parser" --agents claude@surgical,claude:opus@bold
```

Personas (`@surgical`, `@bold`, `@test-first`, `@cautious`) change the
prompt strategy, not the model. You can combine: `claude:sonnet@bold`.

---

## How Agon ships (four faces, one engine)

1. **CLI**: `agon` in your terminal. This is the product. Not an
   editor. Not Claude Code. A tool, like `git` or `rg`.
2. **Claude Code plugin / skill**: `/agon ...` inside Claude Code.
   Claude drives the `agon` binary with `--json` and keeps conversation
   context. You still need the binary installed.
3. **MCP server**: `agon mcp`. Any MCP client (Claude Desktop, Cursor
   if you add the server, etc.) can call `agon_race`, `agon_fix`, ...
4. **TUI**: `agon race --tui`. Same engine, full-screen.

**Not first-class today:** a Codex slash-command, an OpenCode plugin.
Those CLIs can still *be racers* via `--agents codex` or
`[providers.opencode]`. They cannot *drive* Agon unless they speak MCP.

---

## Exercises (done: read the diff)

Three functions in `exercises.rs`. The engine already had the same
ideas in `judge.rs`, `agent.rs`, and `feedback.rs`. The exercise copies
are so you can read a small implementation without the rest of the
file.

1. `parse_pytest_counts`: find a pytest summary line, split on commas,
   read the number before `passed` / `failed`. Missing = 0. `error` is
   ignored (the tests want `(0, 2)` for `2 failed, 1 error`).
2. `is_sensitive_env_var`: uppercase once, reject `*_PUBLIC`, then
   `.any()` over `API_KEY|SECRET|TOKEN|PASSWORD`.
3. `build_rematch_prompt`: task + optional ` ```diff ` + failure tail
   + "produce a BETTER attempt."

```sh
cargo test -p agon-core --features exercises exercises -- --nocapture
```

Then open `judge::parse_pytest_counts`, `agent::is_sensitive_env_var`,
and `feedback::rematch_prompt` and compare.

---

## Rust map (when a concept shows up)

| Concept | First file | One-liner |
|---|---|---|
| ownership / borrow | worktree | look with `&`, keep with owned |
| `Result` / `?` | worktree | errors are values |
| `async` / Tokio | worktree | pause while git/HTTP/CLI runs |
| `Drop` / RAII | worktree | cleanup is automatic |
| enums / match | agent | backends are variants |
| `'static` + clone | race | spawned tasks cannot borrow the stack |
| `Send` | worktree header | safe to move to another thread |
| channels | race / main | engine never prints |
| `JoinSet` | race | N tasks, drain as they finish |
| `Ordering` | judge | custom sort, not derive |

---

## Session checklist

```sh
cargo check -p agon-core
cargo test -p agon-core <module>
cargo test -q
cargo clippy --all-targets -- -D warnings
cargo fmt
cargo run -q -p agon-cli -- demo-race
```
