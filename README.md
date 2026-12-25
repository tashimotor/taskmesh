# TaskMesh

TaskMesh is a Cargo workspace in Rust (edition 2024) that synchronizes tasks bidirectionally across Google Tasks (`https://tasksmcp.googleapis.com/mcp/v1`) and Apple Reminders on macOS. Sync groups support any-to-any pairings, including same-provider lists and groups with more than two endpoints.

## Workspace layout

- **crates/taskmesh-core**: defines the core domain types, configuration schema, SQLite state store (schema v2, with automatic transactional upgrade from schema v1 on open), and three-way merge synchronization engine supporting any-to-any sync across Google Tasks and Apple Reminders.
- **crates/taskmesh-macos**: integrates with macOS Keychain (`io.github.tashimotor.taskmesh`), `CFRunLoop` change watchers, LaunchAgent management, and binary signing, embedded `Info.plist`, and System Settings helpers (`permissions.rs`).
- **crates/taskmesh-provider-google**: implements Google OAuth 2.0 PKCE (`S256`) and the Google Tasks MCP client.
- **crates/taskmesh-provider-apple**: implements the EventKit reminders provider (including non-prompting authorization status checks), alarm snooze handling, and optional read-only SQLite subtask discovery.
- **crates/taskmesh-cli**: builds the `taskmesh` command-line binary and reactive daemon. Its source modules are `main.rs` (CLI dispatch), `daemon.rs` (background sync loop), `dashboard.rs` (local status snapshot and plain-text rendering), `interactive.rs` (`inquire`-based menus and sync-link builder), `manage.rs` (account, endpoint, path, and credential helpers), and `onboarding.rs` (interactive setup wizard).
- **scripts/build-macos.sh**: builds the release binary, validates the embedded `__TEXT,__info_plist` section with `otool`, signs and verifies the executable with `codesign`, and installs it to `~/.local/bin/taskmesh` when `--install` is passed.
- **docs/**: holds the static GitHub Pages site (`index.html`, `privacy.html`, `terms.html`, `styles.css`, and `.nojekyll`) configured for GitHub Pages from `main` under `/docs`.

The root `Cargo.toml` declares shared dependency requirements under `[workspace.dependencies]` and defines internal path dependencies between workspace crates.

## Requirements

Building and testing the full workspace requires macOS with the Rust stable toolchain (`rustfmt` and `clippy` components installed). `scripts/build-macos.sh` and `taskmesh doctor` invoke `otool` and `codesign` on macOS. The cross-platform crates (`taskmesh-core` and `taskmesh-provider-google`) compile and pass tests on Linux as well.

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

The SQLite state store tracks bindings per `(canonical_id, provider_id, list_id)` under schema v2, which supports same-provider and multi-endpoint groups. Opening a schema v1 state database upgrades it automatically to schema v2 inside a transaction and keeps existing groups, canonical tasks, and bindings.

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
- `taskmesh status`: prints the local status dashboard without network calls or TCC prompts.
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
