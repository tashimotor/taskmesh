# AGENTS.md

These instructions apply to coding agents working inside the `taskmesh` Cargo workspace.

## Toolchain

Export Cargo and Homebrew paths before running Rust or macOS packaging commands:

```bash
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
```

The workspace uses Rust edition 2024 with Cargo resolver 3 and inherits `version`, `edition`, and `license` from the root `Cargo.toml`. Declare external crate versions and internal path dependencies in `[workspace.dependencies]` in the root manifest, and add a dependency to an individual crate only when that crate imports it.

## Layout

- **crates/taskmesh-core**: holds core domain types and synchronization logic.
- **crates/taskmesh-macos**: holds macOS platform integration code.
- **crates/taskmesh-provider-google**: holds the Google Tasks provider.
- **crates/taskmesh-provider-apple**: holds the Apple Reminders provider.
- **crates/taskmesh-cli**: produces the `taskmesh` executable.
- **scripts/build-macos.sh**: builds the release binary, validates the `__TEXT,__info_plist` section with `otool`, signs and verifies it with `codesign`, and copies it to `~/.local/bin/taskmesh` with `--install`.
- **.github/workflows/ci.yml**: runs formatting, Clippy, and workspace tests on `macos-latest`, plus `taskmesh-core` and `taskmesh-provider-google` tests on `ubuntu-latest`.

## Coding rules

Keep `taskmesh-core` and `taskmesh-provider-google` cross-platform so they compile and pass tests on Linux as well as macOS.

Do not use `unsafe` calls to `std::env::set_var` or `std::env::remove_var` in production code or tests. Pass explicit configuration overrides or closures instead.

Keep OAuth access tokens, refresh tokens, authorization codes, and client secrets out of `Debug` output, `stdout`, `stderr`, and logs. Never commit credentials, SQLite databases, or token files; `.gitignore` excludes `client_secret*.json`, `token*.json`, `*.sqlite3`, and `*.sqlite3-*`.

Do not trigger interactive browser OAuth flows, macOS Reminders TCC permission prompts, or live Google or Apple API mutations during automated tests.

Write code, comments, and documentation to describe the current state only. Leave change history in git commits.

## Verification

Run these checks after modifying code:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

On Linux, run `cargo test -p taskmesh-core -p taskmesh-provider-google`. Validate changes to `scripts/build-macos.sh` with `bash -n scripts/build-macos.sh`.
