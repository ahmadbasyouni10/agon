# Contributing

Read [docs/TOUR.md](docs/TOUR.md) before changing the engine. Sittings 1-5
are the spine (`worktree` -> `patch` -> `agent` -> `judge` -> `race`).

```sh
cargo fmt --all
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
cargo run -p agon-cli -- demo-race
```

One idea per commit. Do not add planning notes (`SPEC.md`, `LEARN.md`, ...);
those stay local via `.gitignore`.
