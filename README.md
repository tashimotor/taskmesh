# TaskMesh

TaskMesh is a Cargo workspace in Rust (edition 2024) that synchronizes tasks bidirectionally across Google Tasks (`https://tasksmcp.googleapis.com/mcp/v1`) and Apple Reminders on macOS. Sync groups support any-to-any pairings, including same-provider lists and groups with more than two endpoints.

## Quick start

Build, sign, and install the executable into `~/.local/bin/taskmesh`:

```bash
TASKMESH_SIGN_IDENTITY="TaskMesh Local Dev" ./scripts/build-macos.sh --install
```

Replace `"TaskMesh Local Dev"` with a stable local code-signing identity from Keychain Access so macOS preserves Keychain and Full Disk Access permissions across rebuilds.

Run `taskmesh` in an interactive terminal to launch the setup wizard when `config.toml` does not exist yet (or run `taskmesh setup`). The wizard connects accounts (`Google Tasks`, `Apple Reminders`), builds bidirectional sync links, guides optional Full Disk Access setup for Apple Reminders subtasks, runs an initial sync or dry-run preview, and installs the macOS LaunchAgent.

After setup, running `taskmesh` in a terminal prints the local live status dashboard (LaunchAgent state, last sync summary, connected accounts, and sync links) and opens the interactive menu: `Add sync link`, `Edit or remove sync link`, `Add account`, `Manage accounts`, `Sync now`, `Permissions & diagnostics (doctor)`, `Background service`, `Re-run onboarding`, and `Exit`. Selecting `Add account` or `Manage accounts` opens provider submenus (`Google Tasks`, `Apple Reminders`).

## Sync behavior and Google Tasks MCP quota

The synchronization engine runs a bidirectional three-way merge with configurable conflict policies, snooze handling (`reschedule` or `local_only`), and mass-delete circuit breakers. Local state lives in SQLite under schema v2, which keys bindings by `(canonical_id, provider_id, list_id)` and upgrades schema v1 databases transactionally on write open.

Apple Reminders changes trigger debounced syncs (`debounce_ms = 1500`) via macOS EventKit notifications. Google Tasks changes are polled every `poll_interval_secs = 180` (3 minutes) by default, and a full reconciliation runs every `full_sync_interval_hours = 6`.

Google Tasks MCP enforces a free Standard Tier quota of 5,000 requests per day per Google Cloud project (`Daily Free Requests`). TaskMesh reduces request usage with these safeguards:

- **Default list and container caching**: `ensure_container` resolves `~default` without calling `list_task_lists` and caches named Google lists for 1 hour (refreshing on cache miss or explicit `list_containers` calls).
- **On-demand completed task lookups**: incremental sync skips proactive `get_task` calls for unchanged completed tasks on all providers, looks them up on demand when another endpoint changes or tombstones them, and cleans up physically deleted historical completed tasks during periodic full reconciliations.
- **Fast-fail and daemon backoff on HTTP 429**: daily quota HTTP 429 responses fail immediately without retries and extract the clean message from JSON-RPC `result.content`; the background daemon pauses polling with exponential backoff from 60 seconds (or `poll_interval_secs`) up to 30 minutes and skips wake retry loops on HTTP 429.

## macOS permissions

Reminders access is requested when adding Apple Reminders or executing a sync. Running `taskmesh status` and viewing the interactive dashboard check authorization via `EKEventStore::authorizationStatusForEntityType` without triggering TCC permission dialogs.

Full Disk Access is optional and enables read-only discovery of Apple Reminders subtasks (`subtasks_sqlite = "auto"` falls back to flat mode when unavailable). macOS evaluates Full Disk Access separately for your terminal application during manual CLI commands and for `~/.local/bin/taskmesh` when launched by `launchd`.

## Workspace layout

- **crates/taskmesh-core**: holds domain types, configuration schema and validated mutations (`config.rs`), token store traits and file/memory backends (`auth.rs`), SQLite state store with schema v2 migration and read-only open (`store.rs`), and the three-way merge synchronization engine (`engine.rs`).
- **crates/taskmesh-macos**: integrates with macOS Keychain (`io.github.tashimotor.taskmesh`, `keychain.rs`), `CFRunLoop` change and wake watchers (`watcher.rs`), LaunchAgent management (`launchd.rs`), and binary signing, embedded `Info.plist`, System Settings, and Finder helpers (`permissions.rs`).
- **crates/taskmesh-provider-google**: implements Google OAuth 2.0 PKCE (`S256`, `oauth.rs`), the Streamable HTTP MCP client with sanitized HTTP error extraction and daily-429 fast-fail (`mcp.rs`), and the Google Tasks provider with container caching (`provider.rs`).
- **crates/taskmesh-provider-apple**: implements the EventKit reminders provider with non-prompting authorization checks (`eventkit.rs`), alarm snooze handling, and structured read-only SQLite subtask probing (`subtasks_sqlite.rs`).
- **crates/taskmesh-cli**: builds the `taskmesh` binary and reactive daemon across `main.rs` (CLI dispatch), `daemon.rs` (background sync loop and rate-limit backoff), `dashboard.rs` (local status snapshot and rendering), `interactive.rs` (`inquire`-based menus and sync-link builder), `manage.rs` (account, endpoint, path, and credential helpers), and `onboarding.rs` (interactive setup wizard).
- **scripts/build-macos.sh**: builds the release binary, validates `__TEXT,__info_plist` with `otool`, signs and verifies it with `codesign`, and copies it to `~/.local/bin/taskmesh` with `--install`.
- **docs/**: holds the static GitHub Pages site (`index.html`, `privacy.html`, `terms.html`, `styles.css`, and `.nojekyll`).
- **.github/**: holds the fork-safe CI workflow (`workflows/ci.yml`), `CODEOWNERS`, Issue Forms (`ISSUE_TEMPLATE/`), and Pull Request template (`PULL_REQUEST_TEMPLATE.md`).

The root `Cargo.toml` declares shared dependency requirements under `[workspace.dependencies]` and defines internal path dependencies between workspace crates. `inquire = "0.9"` is depended on only by `crates/taskmesh-cli`.

## Requirements

Building and testing the full workspace requires macOS with the Rust stable toolchain (`rustfmt` and `clippy` components installed). `scripts/build-macos.sh` and `taskmesh doctor` invoke `otool` and `codesign` on macOS. The cross-platform crates (`taskmesh-core` and `taskmesh-provider-google`) compile and pass tests on Linux.

## Configuration

TaskMesh resolves `config.toml` in the following order: `--config <PATH>`, `TASKMESH_CONFIG`, `~/.config/taskmesh/config.toml` when that file exists, and `<config_dir>/taskmesh/config.toml` (`~/Library/Application Support/taskmesh/config.toml` on macOS).

The example below matches the schema and defaults in `crates/taskmesh-core/src/config.rs` with optional multi-account overrides included:

```toml
[sync]
poll_interval_secs = 180
full_sync_interval_hours = 6
debounce_ms = 1500
conflict_policy = "newest_wins" # "newest_wins" | "google_wins" | "apple_wins"
delete_policy = "two_way" # "two_way" | "no_delete" | "google_to_apple" | "apple_to_google"
max_deletes_per_cycle = 20
max_delete_ratio = 0.30 # must be in (0.0, 1.0]
snooze_sync_mode = "reschedule" # "reschedule" | "local_only"

[security]
token_store = "keychain" # "keychain" | "file"

[providers.google]
endpoint = "https://tasksmcp.googleapis.com/mcp/v1"
# client_secret_path = "/path/to/client_secret.json"

# Optional per-account overrides (account names match ASCII [a-z0-9_-]{1,64}).
[providers.google.accounts.work]
# endpoint = "https://tasksmcp.googleapis.com/mcp/v1"
# client_secret_path = "/path/to/work_client_secret.json"

[providers.apple]
subtasks_sqlite = "auto" # "auto" | "off" | "required"

[[groups]]
id = "default"
only_scheduled = false
include_completed = true
endpoints = [
    { provider = "google", list = "~default" },
    { provider = "apple", list = "Google Tasks" },
]

# Optional second group binding a named Google account.
[[groups]]
id = "work"
only_scheduled = false
include_completed = true
endpoints = [
    { provider = "google", account = "work", list = "Work" },
    { provider = "apple", list = "Work" },
]
```

Omitting `account` on a Google endpoint defaults to `"default"`. Setting `account` on an Apple endpoint fails validation. Each group requires at least 2 endpoints, and each `(provider_instance, list)` pair may appear in at most one group. Groups may pair lists from the same provider (for example two Google accounts or two Apple Reminders lists) or link more than two endpoints in a single group.

## Command-line interface

Every subcommand accepts the global `--config <PATH>` option.

Running bare `taskmesh` adapts to whether standard input and output are terminals (TTY) and whether `config.toml` exists:

- In a TTY without `config.toml`, `taskmesh` launches the interactive onboarding wizard.
- In a TTY with `config.toml`, `taskmesh` prints the local status dashboard and opens the interactive dashboard menu.
- Outside a TTY with `config.toml`, `taskmesh` prints the local status output.
- Outside a TTY without `config.toml`, `taskmesh` exits with an error directing you to run `taskmesh setup` in a terminal or `taskmesh init --non-interactive`.

Subcommands:

- `taskmesh setup`: runs the interactive onboarding wizard and requires a TTY.
- `taskmesh init [--account <ACCOUNT>] [--client-secret <PATH>] [--force] [--non-interactive] [--empty]`: creates directories and `config.toml`, and optionally imports Google OAuth client credentials into the token store (default account `default`). Passing `--empty` writes a configuration with no default sync groups, and `--non-interactive` skips the interactive onboarding wizard. When run without flags in a TTY and `config.toml` does not exist yet, `taskmesh init` delegates to the interactive onboarding wizard.
- `taskmesh account list` (`accounts` aliases `account` across `list`, `add`, and `remove`): prints configured Google account profiles, group membership, credential status, and token status without printing secret values.
- `taskmesh account add <label> [--provider <PROVIDER>] [--client-secret <PATH>] [--per-account-secret | --shared-client-secret] [--no-login]`: adds a Google account profile (`--provider` accepts `google`, defaulting to `google`; passing `--provider apple` exits with a configuration error pointing to `taskmesh link add --endpoint apple:<list>`). Passing `--client-secret` imports credentials into the shared `default` slot when unset, or under `<label>` otherwise; `--per-account-secret` forces storage under `<label>`, and `--shared-client-secret` writes to `default` (overwriting if present). Interactive OAuth login runs automatically unless `--no-login` is passed.
- `taskmesh account remove <label> [--provider <PROVIDER>] [--purge-secrets]`: removes the Google account profile and its OAuth token without deleting remote tasks (`--provider` accepts `google`, defaulting to `google`; passing `--provider apple` exits with a configuration error pointing to `taskmesh link add --endpoint apple:<list>`). Passing `--purge-secrets` also deletes stored client credentials; it keeps shared `default` credentials when other Google accounts remain configured.
- `taskmesh link list` (`links`, `group`, and `groups` alias `link` across `list`, `add`, and `remove`): prints configured sync groups, endpoints, filter flags, and warnings for same-provider groups using `google_to_apple` or `apple_to_google` delete policies.
- `taskmesh link add [--id <ID>] --endpoint <SPEC> --endpoint <SPEC>... [--only-scheduled] [--no-completed]`: adds a sync group linking at least 2 endpoints. Each `<SPEC>` uses `apple:<list>` or `google:<account>:<list>`. When `--id` is omitted, TaskMesh derives a unique group ID from the first two endpoint list names. Passing `--only-scheduled` limits sync to tasks with a due date or scheduled time, and `--no-completed` excludes completed tasks.
- `taskmesh link remove <id>`: removes the sync group from `config.toml` and deletes its local state rows from SQLite without deleting remote tasks.
- `taskmesh auth login [--account <ACCOUNT>]`: runs interactive OAuth 2.0 PKCE login in the browser for the selected Google account profile (default `default`).
- `taskmesh auth status [--account <ACCOUNT>]`: prints client credential and token status without printing secret values (checks all configured accounts when `--account` is omitted).
- `taskmesh auth logout [--account <ACCOUNT>]`: deletes only the stored OAuth token for the selected Google account profile (default `default`), leaving stored client credentials intact.
- `taskmesh lists [--account <ACCOUNT>]`: lists accessible Google Tasks lists and Apple Reminders lists (queries all configured Google accounts when `--account` is omitted).
- `taskmesh sync [--once] [--full] [--dry-run] [--allow-mass-delete] [--group <ID>]`: runs a single synchronization cycle.
- `taskmesh daemon`: runs the reactive background synchronization daemon.
- `taskmesh service install|uninstall|start|stop|status`: manages the macOS LaunchAgent plist (`io.github.tashimotor.taskmesh`).
- `taskmesh service logs [--lines <LINES>]`: prints trailing lines per daemon log file (default `50`).
- `taskmesh status`: prints the local status dashboard without network calls or TCC prompts, opening existing SQLite state read-only.
- `taskmesh doctor`: checks configuration, state DB, macOS signing, embedded `__TEXT,__info_plist`, token store, Google MCP connectivity, EventKit access, and optional subtask SQLite availability.

Run `taskmesh sync --full` after replacing a synced list with a new list ID.

## Development commands

Run checks from the repository root with Cargo on `PATH`:

```bash
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
cargo metadata --no-deps
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

On Linux, CI runs the cross-platform checks:

```bash
cargo fmt --all --check
cargo clippy -p taskmesh-core -p taskmesh-provider-google --all-targets -- -D warnings
cargo test -p taskmesh-core -p taskmesh-provider-google
```

To build, inspect, sign, and optionally install the macOS binary:

```bash
./scripts/build-macos.sh
./scripts/build-macos.sh --install
```

Set `TASKMESH_SIGN_IDENTITY` to choose a code-signing identity; the script defaults to ad-hoc signing (`-`).

## Contributing and security

Read [CONTRIBUTING.md](CONTRIBUTING.md) before opening an Issue or Pull Request. Direct pushes to `main` are blocked, and Pull Requests require a linked Issue. Report security vulnerabilities privately following [SECURITY.md](SECURITY.md).

## License

TaskMesh is dual-licensed under the MIT License (`LICENSE-MIT`) or the Apache License, Version 2.0 (`LICENSE-APACHE`).
