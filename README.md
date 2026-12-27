<div align="center">

<h1>TaskMesh</h1>

<p>
  Bidirectional sync between Google Tasks and Apple Reminders on macOS.<br>
  Keep due times, native alerts, snoozes, repeating schedules, and multiple Google accounts aligned directly from your Mac.
</p>

<p>
  <a href="#macos-permissions"><img src="https://img.shields.io/badge/macOS-EventKit%20%2B%20Keychain-111827?style=flat-square&logo=apple&logoColor=white" alt="macOS"></a>
  <a href="AGENTS.md"><img src="https://img.shields.io/badge/Rust-2024%20Edition-b7410e?style=flat-square&logo=rust&logoColor=white" alt="Rust 2024 Edition"></a>
  <a href="https://github.com/tashimotor/taskmesh/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/tashimotor/taskmesh/ci.yml?branch=main&style=flat-square&label=CI" alt="CI status"></a>
  <a href="LICENSE-MIT"><img src="https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-6d28d9?style=flat-square" alt="License: MIT or Apache-2.0"></a>
</p>

<p>
  <a href="#quick-start">Quick start</a> &middot;
  <a href="#what-stays-in-sync">What stays in sync</a> &middot;
  <a href="#daily-use">Daily use</a> &middot;
  <a href="#configuration">Configuration</a> &middot;
  <a href="#privacy-and-security">Privacy</a> &middot;
  <a href="https://tashimotor.github.io/taskmesh/">Website</a>
</p>

<p>
  <img src="assets/dashboard.png" alt="TaskMesh live status dashboard and interactive menu in a macOS terminal" width="840">
</p>

</div>

## Why TaskMesh

Google Tasks fits inside Gmail and Google Calendar, while Apple Reminders powers Siri, macOS notifications, iPhone widgets, and Apple Watch alerts. TaskMesh connects both apps directly from your Mac without a cloud relay or subscription.

- **Any-to-any sync links**: Connect Google Tasks to Apple Reminders, link multiple Google accounts on the same Mac, mirror lists inside the same provider, or combine more than two lists in one sync link.
- **Exact due times, native alerts, and snooze**: Timed Google Tasks create dated Apple Reminders with native EventKit alarms across macOS, iPhone, and Apple Watch. Snoozing a reminder past its due time reschedules the Google Task, or stays local when you set `snooze_sync_mode = "local_only"`.
- **Fast local reactions and background sync**: Changes in Apple Reminders trigger a sync after a 1.5-second debounce window. A macOS LaunchAgent polls Google Tasks every 3 minutes and runs a full reconciliation every 6 hours.
- **Mass-delete safety and dry runs**: Built-in delete limits pause unexpected deletion spikes before an accidental wipe spreads across lists. Dry-run previews print planned changes without modifying tasks, and removing an account or sync link leaves remote tasks intact.
- **Quota-aware Google sync**: TaskMesh caches Google task lists for 1 hour, skips redundant reads for unchanged completed tasks, and backs off automatically if your Google Cloud project hits the 5,000 free daily requests limit.
- **Local storage and privacy**: OAuth tokens and client credentials live in the macOS Keychain, sync state lives in a local SQLite database, and TaskMesh never contacts developer-hosted servers.

## What stays in sync

TaskMesh keeps task data aligned across every list in a sync link:

- **Full sync by default**: New sync links synchronize timed tasks, all-day tasks, undated tasks, and completed history in every direction. Optional link filters (`only_scheduled` and `include_completed`) narrow scope only when enabled.
- **Task details and state**: Titles, notes, completion status, and completed history sync bidirectionally across Google Tasks and Apple Reminders. Google-specific fields (starred state, deadlines for non-recurring tasks, and recurrence rules) sync across linked Google lists and remain untouched when tasks are edited in Apple Reminders.
- **Schedules and alerts**: Due dates, exact due times with timezones, undated tasks, and snoozed alerts stay aligned across linked lists.
- **Apple Reminders subtasks**: When you grant optional Full Disk Access, TaskMesh reads parent-child relationships from the local Reminders database in read-only mode. Without Full Disk Access, TaskMesh syncs lists in flat mode.
- **Non-destructive removal**: Removing a Google account or sync link deletes local configuration and sync state while leaving your Google Tasks and Apple Reminders untouched.

## Quick start

### Prerequisites

You need macOS, the Rust stable toolchain (`rustup` with `cargo`), and a Google Cloud Desktop OAuth client file (`client_secret.json`) for any Google Tasks accounts you connect.

<details>
<summary>How to get a Google Cloud client_secret.json</summary>

1. Create or open a project in Google Cloud Console.
2. Enable the Google Tasks API so your project can reach the official Google Tasks MCP endpoint (`https://tasksmcp.googleapis.com/mcp/v1`).
3. Configure the OAuth consent screen (External in Testing mode works for personal use), add your Google account addresses as test users, and include the `https://www.googleapis.com/auth/tasks` scope.
4. Under Credentials, create an OAuth client ID with application type Desktop app. TaskMesh binds an ephemeral loopback callback on `http://127.0.0.1:<port>/callback`.
5. Download the JSON file. You can drag and drop it directly into the setup wizard when prompted.

</details>

### Build and install

Clone the repository and run the macOS build script:

```bash
git clone https://github.com/tashimotor/taskmesh.git
cd taskmesh
./scripts/build-macos.sh --install
```

The script compiles the release binary, embeds the Reminders `Info.plist`, signs the executable, and installs it at `~/.local/bin/taskmesh`. Add `~/.local/bin` to your `PATH` if your shell does not find `taskmesh`.

<details>
<summary>Recommended: sign with a local certificate so macOS remembers permissions across rebuilds</summary>

Ad-hoc signatures change on every rebuild, which can cause macOS to re-prompt for Keychain or Full Disk Access. Create a self-signed Code Signing certificate in Keychain Access (for example `TaskMesh Local Dev`), then pass its name when building:

```bash
TASKMESH_SIGN_IDENTITY="TaskMesh Local Dev" ./scripts/build-macos.sh --install
```

</details>

### Run the interactive setup

Launch TaskMesh in a terminal:

```bash
taskmesh
```

When no `config.toml` exists yet, `taskmesh` opens the guided setup wizard (also available as `taskmesh setup`). The wizard checks binary signing, connects your Google Tasks and Apple Reminders accounts, builds your initial sync link (syncing timed, all-day, undated, and completed tasks by default), walks through optional Full Disk Access for subtasks, previews or runs an initial sync, and installs the background macOS LaunchAgent. You can adjust optional link filters anytime under `Edit or remove sync link`.

<div align="center">
  <img src="assets/setup.png" alt="TaskMesh interactive setup wizard configuring accounts, a sync link, and the initial sync" width="840">
</div>

## Daily use

After setup, running `taskmesh` in a terminal prints the local status dashboard and opens the interactive menu: `Add sync link`, `Edit or remove sync link`, `Add account`, `Manage accounts`, `Sync now`, `Permissions & diagnostics (doctor)`, `Background service`, `Re-run onboarding`, and `Exit`. Pressing `Esc` goes back, and pressing `Ctrl-C` exits cleanly.

Every subcommand also works directly for scripting and accepts `--config <PATH>`. You can use `accounts` as an alias for `account`, and `links`, `group`, or `groups` as aliases for `link`.

```bash
# Status and diagnostics
taskmesh status
taskmesh doctor

# Manual sync
taskmesh sync
taskmesh sync --dry-run
taskmesh sync --full
taskmesh sync --group personal
taskmesh sync --allow-mass-delete

# Accounts and OAuth
taskmesh account list
taskmesh account add work --client-secret ~/Downloads/client_secret.json
taskmesh account remove work --purge-secrets
taskmesh auth login --account personal
taskmesh auth status
taskmesh auth logout --account personal

# Lists and sync links
taskmesh lists
taskmesh link list
taskmesh link add --endpoint google:personal:~default --endpoint "apple:Personal"
taskmesh link add --endpoint google:work:Work --endpoint "apple:Work" --only-scheduled --no-completed
taskmesh link remove work

# Background service (macOS LaunchAgent)
taskmesh service install
taskmesh service start
taskmesh service stop
taskmesh service status
taskmesh service uninstall
taskmesh service logs --lines 100

# Headless initialization
taskmesh init --non-interactive --empty
```

## Common setups

- **Personal and work Google accounts**: Add named accounts (`personal`, `work`) and bind each account to its own Apple Reminders list. Additional accounts reuse the shared `default` OAuth client credentials automatically, or you can store isolated credentials per account with `--per-account-secret`.
- **Same-provider and multi-list sync**: Pair two Google accounts (for example `google:personal [Shared]` and `google:work [Shared]`), pair two Apple Reminders lists, or attach extra lists to an existing sync link.
- **Optional filters**: Sync links include timed, all-day, undated, and completed tasks by default. Pass `--only-scheduled` when creating a link (or toggle `only_scheduled = true` in `Edit or remove sync link` or `config.toml`) to exclude undated tasks, and pass `--no-completed` (or set `include_completed = false`) to exclude completed tasks. Relaxing either filter triggers a full reconciliation on the next sync so previously excluded tasks backfill.

## macOS permissions

- **Reminders access**: macOS requests Reminders permission when you connect Apple Reminders or run a sync. Running `taskmesh status` or opening the interactive dashboard checks permission state without triggering system dialogs.
- **Full Disk Access (optional)**: Grant Full Disk Access only if you want Apple Reminders subtask hierarchy to sync; without it, TaskMesh syncs lists in flat mode. macOS checks Full Disk Access separately for your terminal app during manual CLI commands and for `~/.local/bin/taskmesh` when `launchd` runs the background service. In `taskmesh`, select `Manage accounts`, then `apple:reminders`, and choose `Open Full Disk Access settings & reveal binary in Finder` to locate and add the binary.

## Configuration

TaskMesh resolves `config.toml` in this order: `--config <PATH>`, the `TASKMESH_CONFIG` environment variable, `~/.config/taskmesh/config.toml` when that file exists, and `~/Library/Application Support/taskmesh/config.toml` on macOS.

The example below reflects the default settings with named `personal` and `work` Google accounts:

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

[providers.google.accounts.personal]
# endpoint = "https://tasksmcp.googleapis.com/mcp/v1"
# client_secret_path = "/path/to/personal_client_secret.json"

[providers.google.accounts.work]
# endpoint = "https://tasksmcp.googleapis.com/mcp/v1"
# client_secret_path = "/path/to/work_client_secret.json"

[providers.apple]
subtasks_sqlite = "auto" # "auto" | "off" | "required"

[[groups]]
id = "personal"
only_scheduled = false # optional filter; default syncs undated tasks too
include_completed = true # optional filter; default includes completed tasks
endpoints = [
    { provider = "google", account = "personal", list = "~default" },
    { provider = "apple", list = "Personal" },
]

[[groups]]
id = "work"
only_scheduled = false # optional filter; default syncs undated tasks too
include_completed = true # optional filter; default includes completed tasks
endpoints = [
    { provider = "google", account = "work", list = "Work" },
    { provider = "apple", list = "Work" },
]
```

Common tuning options:

- **`conflict_policy`**: Choose `newest_wins` (default), `google_wins`, or `apple_wins` to decide which edit wins when the same task changes on multiple endpoints.
- **`delete_policy`**: Choose `two_way` (default), `no_delete`, `google_to_apple`, or `apple_to_google` to control how deletions propagate.
- **`max_deletes_per_cycle` and `max_delete_ratio`**: Default limits of `20` tasks and `0.30` (30%) pause mass deletions until you preview with `taskmesh sync --dry-run` or override once with `taskmesh sync --allow-mass-delete`.
- **`snooze_sync_mode`**: Choose `reschedule` (default) to push Apple Reminders snoozes back to Google Tasks, or `local_only` to keep snoozes local to Apple devices.
- **`providers.apple.subtasks_sqlite`**: Choose `auto` (default, falls back to flat mode when Full Disk Access is unavailable), `off`, or `required`.
- **`only_scheduled`**: Defaults to `false` so timed, all-day, and undated tasks sync. Set `true` on a group to sync only tasks with a due date or scheduled time.
- **`include_completed`**: Defaults to `true` so completed tasks and history sync. Set `false` on a group to skip unlinked completed tasks.
- **`security.token_store`**: Choose `keychain` (default on macOS) or `file` (writes `0600` files under `~/Library/Application Support/taskmesh/secrets`).

## Privacy and security

TaskMesh runs locally on your Mac with no developer-hosted servers, analytics, or telemetry. It communicates directly with Apple Reminders via EventKit, with Google OAuth (`S256` PKCE), and with the official Google Tasks MCP endpoint (`https://tasksmcp.googleapis.com/mcp/v1`).

OAuth tokens and imported client credentials live in the macOS Keychain under service `io.github.tashimotor.taskmesh`, or in `0600` files when you configure `security.token_store = "file"`. TaskMesh redacts tokens, authorization codes, and client secrets from logs and error output.

You can revoke access at any time with `taskmesh auth logout --account <label>`, remove stored credentials with `taskmesh account remove <label> --purge-secrets`, or revoke TaskMesh under Google Account third-party connections. Read the [Privacy Policy](https://tashimotor.github.io/taskmesh/privacy.html) and [Terms of Service](https://tashimotor.github.io/taskmesh/terms.html) for full details.

## Troubleshooting

- **Run full diagnostics**: Execute `taskmesh doctor` to check configuration validity, code signing, Keychain credentials, Google Tasks reachability, Reminders access, and subtask database permissions in one pass.
- **Inspect background logs**: Run `taskmesh service logs --lines 100` to view recent output from the LaunchAgent daemon (default is `50` lines).
- **After recreating a synced list**: Run `taskmesh sync --full` so TaskMesh refreshes list bindings after a list ID changes.
- **Repeated permission prompts after rebuilding**: Sign the binary with a stable local certificate via `TASKMESH_SIGN_IDENTITY` when running `./scripts/build-macos.sh --install`.

## Development, contributing, and license

Read [AGENTS.md](AGENTS.md) for the Rust workspace layout, architecture invariants, and build verification commands. Read [CONTRIBUTING.md](CONTRIBUTING.md) for the Issue-first Pull Request workflow, and report vulnerabilities privately according to [SECURITY.md](SECURITY.md).

TaskMesh is dual-licensed under the [MIT License](LICENSE-MIT) or the [Apache License, Version 2.0](LICENSE-APACHE).
