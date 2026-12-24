# Notes for agents and contributors

The timeline engine: which regions, notes, automation and launches fall in each block. One crate, `procession`.

Read [README.md](README.md) first: it says what exists today and what is planned. Do not use or document a planned API.

## Rules

- **No unsafe code.** Every crate forbids it.
- **The audio callback never allocates, frees, locks, waits or makes a system call.** Build what it needs beforehand and hand it over.
- **Block size never changes the result.** The same timeline gives the same events under any cut into blocks.
- **Time comes from `orrery-time`.** Do not compute tempo here.
- **A change comes with the test that fails without it.**

## Before you push

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
cargo test --workspace --locked --no-fail-fast
```

These are the commands of [the CI workflow](.github/workflows/ci.yml). `rust-toolchain.toml` pins the Rust version, and `rustup` installs it on first use.

`cargo run -p procession --example basic` shows it at work.
