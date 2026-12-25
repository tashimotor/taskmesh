# TaskMesh

TaskMesh is a Cargo workspace in Rust (edition 2024) for synchronizing tasks between Google Tasks and Apple Reminders on macOS.

## Workspace layout

- **crates/taskmesh-core**: holds the core domain model and synchronization engine crate.
- **crates/taskmesh-macos**: holds the macOS platform integration crate.
- **crates/taskmesh-provider-google**: holds the Google Tasks provider crate.
- **crates/taskmesh-provider-apple**: holds the Apple Reminders provider crate.
- **crates/taskmesh-cli**: builds the `taskmesh` command-line binary.
- **scripts/build-macos.sh**: builds the release binary, checks for the embedded `__TEXT,__info_plist` section, signs the executable, verifies the signature, and installs to `~/.local/bin/taskmesh` when `--install` is passed.

The root `Cargo.toml` pins shared dependency versions under `[workspace.dependencies]` and defines internal path dependencies between crates.

## Requirements

Building and testing the full workspace requires macOS with the Rust stable toolchain (`rustfmt` and `clippy` components installed), `otool`, and `codesign`. Cross-platform crates (`taskmesh-core` and `taskmesh-provider-google`) compile and test on Linux as well.

## Commands

Run checks from the repository root with Cargo on `PATH`:

```bash
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
cargo metadata --no-deps
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

On Linux, CI runs the cross-platform subset:

```bash
cargo test -p taskmesh-core -p taskmesh-provider-google
```

To build, inspect, sign, and optionally install the macOS binary:

```bash
./scripts/build-macos.sh
./scripts/build-macos.sh --install
```

Set `TASKMESH_SIGN_IDENTITY` to choose a code-signing identity; the script defaults to ad-hoc signing (`-`).

## License

TaskMesh is dual-licensed under the MIT License (`LICENSE-MIT`) or the Apache License, Version 2.0 (`LICENSE-APACHE`).
