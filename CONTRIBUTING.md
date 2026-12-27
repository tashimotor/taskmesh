# Contributing to TaskTwine

Direct pushes to `main` are disabled. Every change enters through a Pull Request linked to an approved Issue.

## Issue-first workflow

Open an Issue using the bug report or feature request template before starting code changes. Wait for maintainer confirmation on scope and approach before opening a Pull Request. Unsolicited Pull Requests without a linked Issue reference (`Closes #<number>` or `Fixes #<number>`) are closed.

## Local verification

Run these checks before opening a Pull Request:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

On Linux, verify the cross-platform crates:

```bash
cargo test -p tasktwine-core -p tasktwine-provider-google
```

Automated tests must pass without interactive TTY prompts, browser OAuth flows, macOS Reminders TCC dialogs, or live Google or Apple API mutations.

## Continuous integration policy

GitHub Actions workflows do not run automatically on Pull Requests from external forks. The maintainer reviews incoming changes and approves workflow runs only after inspecting the diff.

## Privacy and security

Keep OAuth tokens, `client_secret.json`, SQLite state databases, local filesystem paths, and personal data out of commits, logs, Issues, and Pull Requests. Report security vulnerabilities privately using the procedure in [SECURITY.md](SECURITY.md).
