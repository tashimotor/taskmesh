# AGENTS.md

These instructions apply to coding agents working inside the `tasktwine` Cargo workspace.

## Toolchain

Export Cargo and Homebrew paths before running Rust or macOS packaging commands:

```bash
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
```

The workspace uses Rust edition 2024 with Cargo resolver 3 and inherits `version`, `edition`, and `license` from the root `Cargo.toml`. Declare external crate versions and internal path dependencies in `[workspace.dependencies]` in the root manifest, and add a dependency to an individual crate only when that crate imports it. Keep `inquire = "0.9"` confined to `crates/tasktwine-cli/Cargo.toml`.

## Layout

- **crates/tasktwine-core**: holds domain types (`model.rs`), configuration schema and validated mutations (`config.rs`), token storage traits and file/memory backends (`auth.rs`), SQLite state store under schema v2 with transactional v1-to-v2 upgrade and `StateStore::open_read_only` (`store.rs`), and the three-way merge synchronization engine (`engine.rs`).
- **crates/tasktwine-macos**: holds macOS Keychain storage (`keychain.rs`), `CFRunLoop` change and wake watchers (`watcher.rs`), LaunchAgent management (`launchd.rs`), and binary signing, embedded `Info.plist`, System Settings, and Finder helpers (`permissions.rs`).
- **crates/tasktwine-provider-google**: holds Google OAuth 2.0 PKCE (`oauth.rs`), the Streamable HTTP MCP client with sanitized HTTP error extraction and daily-429 fast-fail (`mcp.rs`), and the Google Tasks provider with container caching (`provider.rs`).
- **crates/tasktwine-provider-apple**: holds the EventKit reminders provider with non-prompting authorization checks (`eventkit.rs`) and structured read-only SQLite subtask probing (`subtasks_sqlite.rs`).
- **crates/tasktwine-cli**: produces the `tasktwine` executable across `main.rs` (CLI dispatch and TTY entry handling), `daemon.rs` (background sync loop and HTTP 429 exponential backoff), `dashboard.rs` (local status snapshot and rendering), `interactive.rs` (`inquire`-based menus and sync-link builder), `manage.rs` (account, endpoint, path, and credential helpers), and `onboarding.rs` (interactive setup wizard).
- **scripts/build-macos.sh**: builds the release binary, validates `__TEXT,__info_plist` with `otool`, signs and verifies it with `codesign`, and copies it to `~/.local/bin/tasktwine` with `--install`.
- **docs/**: holds the static GitHub Pages site (`index.html`, `privacy.html`, `terms.html`, `styles.css`, `.nojekyll`).
- **.github/**: holds `workflows/ci.yml`, `CODEOWNERS`, `ISSUE_TEMPLATE/`, and `PULL_REQUEST_TEMPLATE.md`.
- **CONTRIBUTING.md** and **SECURITY.md**: document the Issue-first Pull Request policy and private vulnerability reporting.

## Architecture and coding rules

- **Cross-platform crates**: keep `tasktwine-core` and `tasktwine-provider-google` free of platform-specific code so they compile and pass tests on Linux as well as macOS.
- **No unsafe environment mutations**: do not use `unsafe` calls to `std::env::set_var` or `std::env::remove_var` in production code or tests. Pass explicit configuration overrides or closures instead.
- **Secret and path hygiene**: keep OAuth access tokens, refresh tokens, authorization codes, and client secrets out of `Debug` output, `stdout`, `stderr`, error messages, and logs. Never commit credentials, SQLite databases, token files, or personal filesystem paths; `.gitignore` excludes `client_secret*.json`, `token*.json`, `*.sqlite3`, and `*.sqlite3-*`.
- **Test isolation**: never trigger interactive TTY prompts, browser OAuth flows, macOS Reminders TCC permission prompts, or live Google or Apple API mutations during automated tests.
- **Local dashboard invariant**: `dashboard::collect_snapshot` performs zero network calls, triggers zero TCC prompts, avoids creating missing `state.sqlite3`, and opens existing state databases via `StateStore::open_read_only`. Show `apple:reminders` consistently via `dashboard::should_show_apple_account` and keep subtask SQLite probing gated on `apple_used`.
- **Non-destructive account and link management**: removing an account or sync link cleans up local config and SQLite state rows without deleting remote Google or Apple tasks. `remove_google_account_with_cleanup` handles corrupt secret JSON cleanly during existence checks and preserves shared `default` credentials under `--purge-secrets` while other Google accounts remain configured.
- **Provider-agnostic interactive menus**: keep top-level interactive menu and onboarding actions labeled `Add account` and `Manage accounts`, branching into provider submenus (`Google Tasks`, `Apple Reminders`).
- **Google Tasks MCP quota safeguards**: keep `ensure_container` skipping `list_task_lists` for `~default` and caching named lists, keep incremental sync skipping proactive `get_task` calls for unchanged completed tasks (with lazy on-demand lookups in Pass 3 when another endpoint changes or tombstones them), fail fast on daily HTTP 429 quota errors, and preserve daemon rate-limit exponential backoff.
- **`WriteOp::Create` completion follow-up**: persist the initial binding with `created.completed` before calling `set_completed` whenever `created.completed != canonical.completed` so completed tasks sync cleanly to providers whose `create_task` returns open tasks without duplicates or reopen loops on partial failure.
- **Link defaults and filter relaxation**: interactive link creation defaults to syncing all tasks (`only_scheduled = false`, `include_completed = true`) without an upfront filter prompt, and relaxing either filter in `Edit or remove sync link` resets `last_full_sync_at` so historical tasks backfill on the next sync.
- **Current-state documentation**: write code, comments, and documentation to describe the current state only. Leave change history in git commits.

## Verification

Run these checks after modifying code:

```bash
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

On Linux, check the cross-platform subset:

```bash
cargo fmt --all --check
cargo clippy -p tasktwine-core -p tasktwine-provider-google --all-targets -- -D warnings
cargo test -p tasktwine-core -p tasktwine-provider-google
```

Validate changes to `scripts/build-macos.sh` with `bash -n scripts/build-macos.sh`.

## Git and pull requests

The `main` branch is protected by a repository ruleset requiring Pull Requests, code-owner review, linear history (squash merges), and passing CI checks. Develop on feature branches, never push directly to `main` or force-push protected branches, and link Pull Requests to an Issue as described in [CONTRIBUTING.md](CONTRIBUTING.md). GitHub Actions CI skips Pull Requests from external forks until explicitly approved by the maintainer.
