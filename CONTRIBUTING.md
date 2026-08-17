# Contributing

```sh
cargo fmt --all
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
cargo run -p agon-cli -- demo-race
```

One idea per commit. Leave planning notes (`SPEC.md`, `LEARN.md`, …) off
the repo; they are gitignored on purpose.
