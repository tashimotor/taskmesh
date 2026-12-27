//! Command-line interface for TaskTwine.

mod interactive;
mod onboarding;

use std::collections::BTreeSet;
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use chrono::SecondsFormat;
use clap::{Parser, Subcommand};
use tasktwine_core::config::{DEFAULT_GOOGLE_ACCOUNT, validate_account_name};
use tasktwine_core::error::{Result, TaskTwineError};
use tasktwine_core::model::TriggerKind;
use tasktwine_core::provider::ProviderKind;
use tasktwine_core::store::StateStore;
use tasktwine_service::doctor::{self, DoctorRuntimeContext};
use tasktwine_service::manage::{self, AddSyncLinkRequest, OAUTH_LOGIN_TIMEOUT};
use tasktwine_service::paths::AppPaths;
use tasktwine_service::platform;
use tasktwine_service::service::{self, APP_LOG_PREFIX};
use tasktwine_service::sync::{self, SyncRequest};
use tasktwine_service::{daemon, dashboard};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

#[derive(Debug, Parser)]
#[command(
    name = "tasktwine",
    version,
    about = "Synchronize tasks between Google Tasks and Apple Reminders"
)]
struct Cli {
    /// Path to config.toml (defaults to TASKTWINE_CONFIG or standard config directories).
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryAction {
    Onboarding,
    DashboardMenu,
    PrintStatus,
    MissingConfigError,
}

pub(crate) fn decide_bare_entry(is_tty: bool, config_exists: bool) -> EntryAction {
    match (is_tty, config_exists) {
        (true, false) => EntryAction::Onboarding,
        (true, true) => EntryAction::DashboardMenu,
        (false, true) => EntryAction::PrintStatus,
        (false, false) => EntryAction::MissingConfigError,
    }
}

pub(crate) fn should_delegate_init_to_onboarding(
    is_tty: bool,
    config_exists: bool,
    has_flags: bool,
) -> bool {
    is_tty && !config_exists && !has_flags
}

fn init_has_explicit_flags(
    account: Option<&str>,
    client_secret: Option<&Path>,
    force: bool,
    non_interactive: bool,
    empty: bool,
) -> bool {
    account.is_some() || client_secret.is_some() || force || non_interactive || empty
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the interactive first-time setup wizard.
    Setup,

    /// Initialize configuration, directories, and optional Google OAuth client credentials.
    Init {
        /// Google account profile name to associate with --client-secret (defaults to 'default').
        #[arg(long)]
        account: Option<String>,

        /// Path to a Google OAuth client_secret.json file to import into the token store.
        #[arg(long, value_name = "PATH")]
        client_secret: Option<PathBuf>,

        /// Overwrite an existing configuration file with defaults.
        #[arg(long)]
        force: bool,

        /// Run without interactive prompts.
        #[arg(long)]
        non_interactive: bool,

        /// Create an empty configuration with no default sync groups.
        #[arg(long)]
        empty: bool,
    },

    /// Manage Google account profiles and OAuth credentials.
    #[command(alias = "accounts")]
    Account {
        #[command(subcommand)]
        command: AccountCommand,
    },

    /// Manage sync groups linking task lists across providers.
    #[command(aliases = ["links", "group", "groups"])]
    Link {
        #[command(subcommand)]
        command: LinkCommand,
    },

    /// Manage Google OAuth credentials and tokens.
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },

    /// List accessible Google Tasks lists and Apple Reminders lists.
    Lists {
        /// Limit Google output to a single account profile.
        #[arg(long)]
        account: Option<String>,
    },

    /// Run a single synchronization cycle.
    Sync {
        /// Explicitly run one cycle (default behavior).
        #[arg(long)]
        once: bool,

        /// Force a full reconciliation instead of incremental sync.
        #[arg(long)]
        full: bool,

        /// Compute and print planned actions without mutating providers or state.
        #[arg(long)]
        dry_run: bool,

        /// Override mass-deletion safety guards for this run.
        #[arg(long)]
        allow_mass_delete: bool,

        /// Restrict synchronization to a single configured group ID.
        #[arg(long, value_name = "ID")]
        group: Option<String>,
    },

    /// Run the reactive background synchronization daemon.
    Daemon,

    /// Manage the macOS LaunchAgent background service.
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },

    /// Show configuration paths, accounts, groups, recent sync runs, and service status.
    Status,

    /// Check configuration, state database, signing, Info.plist, credentials, MCP, and EventKit.
    Doctor,
}

#[derive(Debug, Subcommand)]
enum AccountCommand {
    /// List configured Google account profiles and sync usage.
    List,

    /// Add a Google account profile and optionally import client credentials and authorize.
    Add {
        /// Google account profile label (ASCII [a-z0-9_-]{1,64}).
        label: String,

        /// Provider family (only 'google' requires account profiles and login).
        #[arg(long, default_value = "google")]
        provider: String,

        /// Path to a Google OAuth client_secret.json file to import.
        #[arg(long, value_name = "PATH")]
        client_secret: Option<PathBuf>,

        /// Store the imported client secret under this account label instead of shared 'default'.
        #[arg(long, conflicts_with = "shared_client_secret")]
        per_account_secret: bool,

        /// Store the imported client secret in the shared 'default' slot, overwriting it if present.
        #[arg(long, conflicts_with = "per_account_secret")]
        shared_client_secret: bool,

        /// Skip interactive browser OAuth login after adding the account.
        #[arg(long)]
        no_login: bool,
    },

    /// Remove a Google account profile and its OAuth token without deleting remote tasks.
    Remove {
        /// Google account profile label to remove.
        label: String,

        /// Provider family (only 'google' supports named account profiles).
        #[arg(long, default_value = "google")]
        provider: String,

        /// Also delete stored OAuth client credentials (preserving shared 'default' if other accounts remain).
        #[arg(long)]
        purge_secrets: bool,
    },
}

#[derive(Debug, Subcommand)]
enum LinkCommand {
    /// List configured sync groups and their endpoints.
    List,

    /// Add a sync group linking two or more endpoints (syncs scheduled, undated, and completed tasks by default).
    Add {
        /// Explicit sync group ID (generated automatically from endpoints if omitted).
        #[arg(long, value_name = "ID")]
        id: Option<String>,

        /// Endpoint specification: 'apple:<list>' or 'google:<account>:<list>' (pass at least twice).
        #[arg(long = "endpoint", value_name = "SPEC", required = true)]
        endpoints: Vec<String>,

        /// Restrict sync to tasks with a due date or scheduled time (default syncs undated tasks too).
        #[arg(long)]
        only_scheduled: bool,

        /// Exclude completed tasks from synchronization (default includes completed tasks).
        #[arg(long)]
        no_completed: bool,
    },

    /// Remove a sync group from config and local state without deleting remote tasks.
    Remove {
        /// Sync group ID to remove.
        id: String,
    },
}

#[derive(Debug, Subcommand)]
enum AuthCommand {
    /// Run interactive OAuth 2.0 PKCE login in the browser.
    Login {
        /// Google account profile name.
        #[arg(long, default_value = DEFAULT_GOOGLE_ACCOUNT)]
        account: String,
    },

    /// Show credential and token status without printing secret values.
    Status {
        /// Check a single Google account profile (defaults to all configured accounts).
        #[arg(long)]
        account: Option<String>,
    },

    /// Delete the stored OAuth token for a Google account profile.
    Logout {
        /// Google account profile name.
        #[arg(long, default_value = DEFAULT_GOOGLE_ACCOUNT)]
        account: String,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ServiceCommand {
    /// Install and bootstrap the LaunchAgent plist.
    Install,
    /// Stop and remove the LaunchAgent plist.
    Uninstall,
    /// Start or restart the LaunchAgent.
    Start,
    /// Stop the running LaunchAgent.
    Stop,
    /// Show LaunchAgent installation and runtime status.
    Status,
    /// Print recent lines from daemon log files.
    Logs {
        /// Number of trailing lines to print per log file.
        #[arg(long, default_value_t = 50)]
        lines: usize,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let is_daemon = matches!(cli.command, Some(Commands::Daemon));

    if !is_daemon {
        init_cli_logging();
    }

    match run_cli(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn run_cli(cli: Cli) -> Result<()> {
    let paths = AppPaths::resolve(cli.config.as_deref())?;
    let is_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();

    let Some(command) = cli.command else {
        return match decide_bare_entry(is_tty, paths.config_path.exists()) {
            EntryAction::Onboarding => onboarding::run(&paths, cli.config.as_deref()).await,
            EntryAction::DashboardMenu => {
                interactive::run_dashboard_menu(&paths, cli.config.as_deref()).await
            }
            EntryAction::PrintStatus => cmd_status(&paths, cli.config.as_deref()),
            EntryAction::MissingConfigError => Err(TaskTwineError::Config(format!(
                "config file not found at '{}': run 'tasktwine setup' in a terminal or 'tasktwine init --non-interactive'",
                paths.config_path.display()
            ))),
        };
    };

    match command {
        Commands::Setup => {
            if !is_tty {
                return Err(TaskTwineError::Config(
                    "interactive setup requires a terminal (TTY); run 'tasktwine init --non-interactive'"
                        .to_string(),
                ));
            }
            onboarding::run(&paths, cli.config.as_deref()).await
        }
        Commands::Init {
            account,
            client_secret,
            force,
            non_interactive,
            empty,
        } => {
            let has_flags = init_has_explicit_flags(
                account.as_deref(),
                client_secret.as_deref(),
                force,
                non_interactive,
                empty,
            );
            if should_delegate_init_to_onboarding(is_tty, paths.config_path.exists(), has_flags) {
                onboarding::run(&paths, cli.config.as_deref()).await
            } else {
                let account = account.as_deref().unwrap_or(DEFAULT_GOOGLE_ACCOUNT);
                cmd_init(
                    &paths,
                    account,
                    client_secret.as_deref(),
                    force,
                    non_interactive,
                    empty,
                )
            }
        }
        Commands::Account { command } => match command {
            AccountCommand::List => cmd_account_list(&paths),
            AccountCommand::Add {
                label,
                provider,
                client_secret,
                per_account_secret,
                shared_client_secret,
                no_login,
            } => {
                cmd_account_add(
                    &paths,
                    &label,
                    &provider,
                    client_secret.as_deref(),
                    per_account_secret,
                    shared_client_secret,
                    no_login,
                )
                .await
            }
            AccountCommand::Remove {
                label,
                provider,
                purge_secrets,
            } => cmd_account_remove(&paths, &label, &provider, purge_secrets),
        },
        Commands::Link { command } => match command {
            LinkCommand::List => cmd_link_list(&paths),
            LinkCommand::Add {
                id,
                endpoints,
                only_scheduled,
                no_completed,
            } => cmd_link_add(&paths, id, &endpoints, only_scheduled, no_completed),
            LinkCommand::Remove { id } => cmd_link_remove(&paths, &id),
        },
        Commands::Auth { command } => match command {
            AuthCommand::Login { account } => cmd_auth_login(&paths, &account).await,
            AuthCommand::Status { account } => cmd_auth_status(&paths, account.as_deref()),
            AuthCommand::Logout { account } => cmd_auth_logout(&paths, &account),
        },
        Commands::Lists { account } => cmd_lists(&paths, account.as_deref()).await,
        Commands::Sync {
            once: _,
            full,
            dry_run,
            allow_mass_delete,
            group,
        } => cmd_sync(&paths, full, dry_run, allow_mass_delete, group).await,
        Commands::Daemon => cmd_daemon(&paths).await,
        Commands::Service { command } => cmd_service(&paths, cli.config.as_deref(), command),
        Commands::Status => cmd_status(&paths, cli.config.as_deref()),
        Commands::Doctor => cmd_doctor(&paths).await,
    }
}

fn init_cli_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .compact()
        .try_init();
}

fn init_daemon_logging(log_dir: &Path) -> Result<WorkerGuard> {
    fs::create_dir_all(log_dir)?;
    let file_appender = tracing_appender::rolling::daily(log_dir, APP_LOG_PREFIX);
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let file_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(non_blocking);

    if std::io::stderr().is_terminal() {
        let stderr_layer = tracing_subscriber::fmt::layer()
            .compact()
            .with_target(false)
            .with_writer(std::io::stderr);
        tracing_subscriber::registry()
            .with(filter)
            .with(file_layer)
            .with(stderr_layer)
            .try_init()
            .map_err(|err| {
                TaskTwineError::Internal(format!("failed to initialize logging: {err}"))
            })?;
    } else {
        tracing_subscriber::registry()
            .with(filter)
            .with(file_layer)
            .try_init()
            .map_err(|err| {
                TaskTwineError::Internal(format!("failed to initialize logging: {err}"))
            })?;
    }

    Ok(guard)
}

fn parse_google_only_provider(raw: &str, action: &str) -> Result<ProviderKind> {
    let kind: ProviderKind = raw.trim().parse()?;
    if kind == ProviderKind::Apple {
        return Err(TaskTwineError::Config(format!(
            "cannot {action} an Apple Reminders account: Reminders is a single local store and needs no account label or login (use 'tasktwine link add --endpoint apple:<list> ...' instead)"
        )));
    }
    Ok(kind)
}

fn cmd_init(
    paths: &AppPaths,
    account: &str,
    client_secret: Option<&Path>,
    force: bool,
    non_interactive: bool,
    empty: bool,
) -> Result<()> {
    let _ = non_interactive;
    let outcome = manage::init_workspace(paths, account, client_secret, force, empty)?;

    if outcome.config_created {
        if empty {
            println!("Wrote empty config: {}", outcome.config_path.display());
        } else {
            println!("Wrote default config: {}", outcome.config_path.display());
        }
    } else {
        println!("Using existing config: {}", outcome.config_path.display());
    }

    if let Some(client_id) = outcome.imported_client_id {
        println!(
            "Imported OAuth client credentials for account '{account}' (client_id={client_id})"
        );
    }

    println!("Data directory: {}", paths.data_dir.display());
    println!("Log directory: {}", paths.log_dir.display());
    println!("Token store: {:?}", outcome.token_store_kind);
    if empty {
        println!(
            "Next step: tasktwine account add <label> --client-secret <path> (or tasktwine link add ...)"
        );
    } else {
        println!("Next step: tasktwine auth login --account {account}");
    }
    Ok(())
}

fn cmd_account_list(paths: &AppPaths) -> Result<()> {
    let config = manage::load_config(&paths.config_path)?;
    let accounts = config.configured_google_accounts();
    if accounts.is_empty() {
        println!("No Google accounts configured.");
        return Ok(());
    }

    let active: BTreeSet<String> = config.active_google_accounts(None)?.into_iter().collect();
    let token_store = manage::select_token_store(config.security.token_store, &paths.data_dir)?;

    for account in accounts {
        let has_profile = config.providers.google.accounts.contains_key(&account);
        let in_groups = active.contains(&account);
        let creds_status =
            manage::describe_client_credentials_status(&config, token_store.as_ref(), &account)?;
        let token_status = if token_store.load_token(&account)?.is_some() {
            "present"
        } else {
            "missing"
        };
        println!(
            "account={account} provider=google profile={} active_in_groups={} client_credentials={creds_status} token={token_status}",
            if has_profile { "yes" } else { "implicit" },
            if in_groups { "yes" } else { "no" },
        );
    }
    Ok(())
}

async fn cmd_account_add(
    paths: &AppPaths,
    label: &str,
    provider: &str,
    client_secret: Option<&Path>,
    per_account_secret: bool,
    shared_client_secret: bool,
    no_login: bool,
) -> Result<()> {
    parse_google_only_provider(provider, "add")?;
    let outcome = manage::add_google_account(
        paths,
        label,
        client_secret,
        per_account_secret,
        shared_client_secret,
    )?;

    println!(
        "Added Google account '{label}' to {}",
        outcome.config_path.display()
    );
    if let Some(imported) = outcome.imported_secret {
        println!(
            "Imported OAuth client credentials into slot '{}' (client_id={})",
            imported.slot, imported.client_id
        );
    }

    if no_login {
        println!("Next step: tasktwine auth login --account {label}");
        return Ok(());
    }

    cmd_auth_login(paths, label).await
}

fn cmd_account_remove(
    paths: &AppPaths,
    label: &str,
    provider: &str,
    purge_secrets: bool,
) -> Result<()> {
    parse_google_only_provider(provider, "remove")?;
    let outcome = manage::remove_google_account(paths, label, purge_secrets)?;

    println!(
        "Removed Google account '{label}' from {} (remote Google Tasks data was not deleted)",
        paths.config_path.display()
    );
    println!(
        "OAuth token: {}",
        if outcome.removed_token {
            "removed"
        } else {
            "not present"
        }
    );
    if purge_secrets {
        match (
            outcome.removed_client_credentials,
            outcome.preserved_shared_default,
        ) {
            (true, true) => println!(
                "Client credentials: removed '{label}' credentials; preserved shared '{DEFAULT_GOOGLE_ACCOUNT}' credentials because other Google accounts remain configured"
            ),
            (false, true) => println!(
                "Client credentials: preserved shared '{DEFAULT_GOOGLE_ACCOUNT}' credentials because other Google accounts remain configured"
            ),
            (true, false) => println!("Client credentials: removed"),
            (false, false) => println!("Client credentials: not present"),
        }
    } else {
        println!("Client credentials: kept (pass --purge-secrets to delete them)");
    }
    Ok(())
}

fn cmd_link_list(paths: &AppPaths) -> Result<()> {
    let config = manage::load_config(&paths.config_path)?;
    if config.groups.is_empty() {
        println!("No sync groups configured.");
        return Ok(());
    }
    for group in &config.groups {
        let endpoints: Vec<String> = group
            .endpoints
            .iter()
            .map(manage::format_endpoint_label)
            .collect();
        println!(
            "  - {} (only_scheduled={}, include_completed={}): {}",
            group.id,
            group.only_scheduled,
            group.include_completed,
            endpoints.join(" <-> ")
        );
        if let Some(warning) =
            manage::is_same_kind_directional_delete_warning(group, config.sync.delete_policy)
        {
            println!("    warning: {warning}");
        }
    }
    Ok(())
}

fn cmd_link_add(
    paths: &AppPaths,
    id: Option<String>,
    endpoint_specs: &[String],
    only_scheduled: bool,
    no_completed: bool,
) -> Result<()> {
    let mut endpoints = Vec::with_capacity(endpoint_specs.len());
    for spec in endpoint_specs {
        endpoints.push(manage::parse_endpoint_spec(spec)?);
    }

    let outcome = manage::add_sync_link(
        paths,
        AddSyncLinkRequest {
            id,
            endpoints,
            only_scheduled,
            include_completed: !no_completed,
        },
    )?;

    let labels: Vec<String> = outcome
        .group
        .endpoints
        .iter()
        .map(manage::format_endpoint_label)
        .collect();
    println!(
        "Added sync group '{}' ({})",
        outcome.group.id,
        labels.join(" <-> ")
    );
    if let Some(warn) = outcome.warning {
        eprintln!("warning: {warn}");
    }
    Ok(())
}

fn cmd_link_remove(paths: &AppPaths, id: &str) -> Result<()> {
    let outcome = manage::remove_sync_link(paths, id)?;
    println!(
        "Removed sync group '{}' from {} (local_state_deleted={}; remote tasks were not deleted)",
        outcome.removed_group.id,
        paths.config_path.display(),
        outcome.local_state_deleted
    );
    Ok(())
}

pub(crate) async fn cmd_auth_login(paths: &AppPaths, account: &str) -> Result<()> {
    let summary =
        manage::authorize_google_account(paths, account, OAUTH_LOGIN_TIMEOUT, |auth_url| {
            println!(
                "Open this URL in your browser to authorize Google Tasks for account '{account}':\n{auth_url}"
            );
            if let Err(err) = open::that(auth_url) {
                eprintln!("warning: could not launch browser automatically: {err}");
            }
            Ok(())
        })
        .await?;

    let expires = summary
        .expires_at
        .map(|ts| ts.to_rfc3339_opts(SecondsFormat::Secs, true))
        .unwrap_or_else(|| "unknown".to_string());
    let has_refresh = if summary.has_refresh_token {
        "yes"
    } else {
        "no"
    };
    println!(
        "Authorized Google account '{account}' (expires_at={expires}, refresh_token={has_refresh})"
    );
    Ok(())
}

fn cmd_auth_status(paths: &AppPaths, account_filter: Option<&str>) -> Result<()> {
    let config = manage::load_config(&paths.config_path)?;
    let token_store = manage::select_token_store(config.security.token_store, &paths.data_dir)?;

    let accounts = match account_filter {
        Some(account) => {
            validate_account_name(account)?;
            vec![account.to_string()]
        }
        None => config.configured_google_accounts(),
    };

    if accounts.is_empty() {
        println!("No Google accounts configured.");
        return Ok(());
    }

    for account in accounts {
        let creds_status =
            manage::describe_client_credentials_status(&config, token_store.as_ref(), &account)?;

        let token = token_store.load_token(&account)?;
        match token {
            Some(tok) => {
                let expires = tok
                    .expires_at
                    .map(|ts| ts.to_rfc3339_opts(SecondsFormat::Secs, true))
                    .unwrap_or_else(|| "unknown".to_string());
                let refresh = if tok.refresh_token.is_some() {
                    "present"
                } else {
                    "missing"
                };
                println!(
                    "account={account} client_credentials={creds_status} token=present expires_at={expires} refresh_token={refresh}"
                );
            }
            None => {
                println!(
                    "account={account} client_credentials={creds_status} token=missing expires_at=n/a refresh_token=missing"
                );
            }
        }
    }

    Ok(())
}

fn cmd_auth_logout(paths: &AppPaths, account: &str) -> Result<()> {
    manage::logout_google_account(paths, account)?;
    println!("Removed stored OAuth token for Google account '{account}'");
    Ok(())
}

async fn cmd_lists(paths: &AppPaths, account_filter: Option<&str>) -> Result<()> {
    let config = manage::load_config(&paths.config_path)?;

    let accounts = match account_filter {
        Some(account) => {
            validate_account_name(account)?;
            vec![account.to_string()]
        }
        None => config.google_accounts(),
    };

    let mut had_error = false;

    for account in accounts {
        println!("Google ({account}):");
        match manage::list_google_containers(paths, &account).await {
            Ok(lists) => print_container_list(&lists),
            Err(err) => {
                eprintln!("  error: {err}");
                had_error = true;
            }
        }
    }

    println!("Apple Reminders:");
    if !config.uses_provider(ProviderKind::Apple) && !config.groups.is_empty() {
        println!("  (skipped: no configured sync group uses Apple Reminders)");
    } else {
        match manage::list_apple_containers(paths).await {
            Ok(lists) => print_container_list(&lists),
            Err(err) => {
                eprintln!("  error: {err}");
                had_error = true;
            }
        }
    }

    if had_error {
        return Err(TaskTwineError::Internal(
            "failed to list containers for one or more providers".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn print_container_list(lists: &[tasktwine_core::model::RemoteList]) {
    if lists.is_empty() {
        println!("  (none)");
        return;
    }
    for list in lists {
        let suffix = if list.is_default { " (default)" } else { "" };
        println!("  - {} [id={}]{suffix}", list.title, list.id);
    }
}

pub(crate) async fn cmd_sync(
    paths: &AppPaths,
    full: bool,
    dry_run: bool,
    allow_mass_delete: bool,
    group_filter: Option<String>,
) -> Result<()> {
    let report = sync::run_sync(
        paths,
        SyncRequest {
            full,
            dry_run,
            allow_mass_delete,
            group_filter,
            trigger: TriggerKind::Manual,
        },
        None,
    )
    .await?;

    let header = if report.dry_run {
        "Dry run complete:"
    } else {
        "Sync complete:"
    };
    println!("{header}");
    for group in &report.groups {
        println!(
            "  group={} created={} updated={} completed={} reopened={} deleted={} conflicts={} skipped={} warnings={} deletes_blocked={} elicitation_blocked={}",
            group.group_id,
            group.created,
            group.updated,
            group.completed,
            group.reopened,
            group.deleted,
            group.conflicts,
            group.skipped,
            group.warnings.len(),
            group.deletes_blocked,
            group.elicitation_blocked
        );
        for warning in &group.warnings {
            println!("    warning: {warning}");
        }
    }

    Ok(())
}

async fn cmd_daemon(paths: &AppPaths) -> Result<()> {
    let _log_guard = init_daemon_logging(&paths.log_dir)?;
    let config = manage::load_config(&paths.config_path)?;
    let token_store = manage::select_token_store(config.security.token_store, &paths.data_dir)?;
    let store = StateStore::open(&paths.state_db_path)?;
    daemon::run(config, store, token_store, paths.sync_lock_path.clone()).await
}

pub(crate) fn cmd_service(
    paths: &AppPaths,
    explicit_config: Option<&Path>,
    command: ServiceCommand,
) -> Result<()> {
    let manager = platform::capabilities().service_manager_name;
    match command {
        ServiceCommand::Install => {
            let exe = std::env::current_exe()?;
            let plist_path = service::service_install(explicit_config, Some(&exe))?;
            println!("Installed {manager} at {}", plist_path.display());
            Ok(())
        }
        ServiceCommand::Uninstall => {
            service::service_uninstall(explicit_config)?;
            println!("Uninstalled {manager}");
            Ok(())
        }
        ServiceCommand::Start => {
            service::service_start(explicit_config)?;
            println!("Started {manager}");
            Ok(())
        }
        ServiceCommand::Stop => {
            service::service_stop(explicit_config)?;
            println!("Stopped {manager}");
            Ok(())
        }
        ServiceCommand::Status => {
            let status = service::service_status(explicit_config)?;
            if !status.available {
                return Err(TaskTwineError::Config(
                    "background service management is not supported on this platform".to_string(),
                ));
            }
            println!("Label: {}", status.label);
            println!("Installed: {}", status.installed);
            println!("Loaded: {}", status.loaded);
            if let Some(detail) = status.detail {
                println!("{detail}");
            }
            Ok(())
        }
        ServiceCommand::Logs { lines } => cmd_service_logs(&paths.log_dir, lines),
    }
}

fn cmd_service_logs(log_dir: &Path, lines: usize) -> Result<()> {
    let snapshots = service::read_service_logs(log_dir, lines)?;
    if snapshots.is_empty() {
        println!("No log files found in {}", log_dir.display());
        return Ok(());
    }

    for (idx, snapshot) in snapshots.iter().enumerate() {
        if idx > 0 {
            println!();
        }
        println!("==> {} <==", snapshot.path.display());
        for line in &snapshot.lines {
            println!("{line}");
        }
    }

    Ok(())
}

pub(crate) fn cmd_status(paths: &AppPaths, explicit_config: Option<&Path>) -> Result<()> {
    let snapshot = dashboard::collect_snapshot(paths, explicit_config);
    print!("{}", dashboard::format_dashboard(&snapshot));
    println!();
    println!(
        "Config: {} ({})",
        snapshot.config_path.display(),
        if snapshot.config_exists {
            "exists"
        } else {
            "missing"
        }
    );
    println!(
        "State DB: {} ({})",
        snapshot.state_db_path.display(),
        if snapshot.state_db_exists {
            "exists"
        } else {
            "missing"
        }
    );

    if snapshot.state_db_exists {
        if snapshot.state_db_error.is_none() {
            if snapshot.recent_runs.is_empty() {
                println!("Recent sync runs: (none)");
            } else {
                println!("Recent sync runs:");
                for run in &snapshot.recent_runs {
                    let started = run.started_at.to_rfc3339_opts(SecondsFormat::Secs, true);
                    let outcome = if run.success { "ok" } else { "failed" };
                    let mode = if run.dry_run { " dry-run" } else { "" };
                    println!(
                        "  - {started} trigger={} status={outcome}{mode} created={} updated={} completed={} reopened={} deleted={} conflicts={} skipped={}",
                        run.trigger,
                        run.created,
                        run.updated,
                        run.completed,
                        run.reopened,
                        run.deleted,
                        run.conflicts,
                        run.skipped
                    );
                    if let Some(err) = &run.error_message {
                        println!("    error: {err}");
                    }
                }
            }
        }
    } else {
        println!("Recent sync runs: state database not initialized yet");
    }

    Ok(())
}

pub(crate) async fn cmd_doctor(paths: &AppPaths) -> Result<()> {
    let report = doctor::run_doctor(paths, DoctorRuntimeContext::Cli).await;
    print!("{}", doctor::format_doctor_report(&report));

    if report.failure_count > 0 {
        let noun = if report.failure_count == 1 {
            "failure"
        } else {
            "failures"
        };
        return Err(TaskTwineError::Internal(format!(
            "doctor found {} {noun}",
            report.failure_count
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tasktwine_core::config::{AppConfig, GroupEndpoint, SyncGroupConfig, TokenStoreKind};

    #[test]
    fn cli_parses_all_subcommands_and_flags() {
        let init = Cli::try_parse_from([
            "tasktwine",
            "--config",
            "/tmp/custom.toml",
            "init",
            "--account",
            "work",
            "--client-secret",
            "/tmp/cs.json",
            "--force",
            "--non-interactive",
            "--empty",
        ])
        .unwrap();
        assert_eq!(init.config, Some(PathBuf::from("/tmp/custom.toml")));
        assert!(matches!(
            init.command,
            Some(Commands::Init {
                account: Some(account),
                client_secret: Some(_),
                force: true,
                non_interactive: true,
                empty: true,
            }) if account == "work"
        ));

        for alias in ["account", "accounts"] {
            assert!(matches!(
                Cli::try_parse_from(["tasktwine", alias, "list"])
                    .unwrap()
                    .command,
                Some(Commands::Account {
                    command: AccountCommand::List
                })
            ));
        }
        let account_add = Cli::try_parse_from([
            "tasktwine",
            "account",
            "add",
            "work",
            "--provider",
            "google",
            "--client-secret",
            "/tmp/cs.json",
            "--per-account-secret",
            "--no-login",
        ])
        .unwrap();
        assert!(matches!(
            account_add.command,
            Some(Commands::Account {
                command: AccountCommand::Add {
                    label,
                    provider,
                    client_secret: Some(_),
                    per_account_secret: true,
                    shared_client_secret: false,
                    no_login: true,
                }
            }) if label == "work" && provider == "google"
        ));
        let account_add_shared = Cli::try_parse_from([
            "tasktwine",
            "account",
            "add",
            "personal",
            "--client-secret",
            "/tmp/cs.json",
            "--shared-client-secret",
        ])
        .unwrap();
        assert!(matches!(
            account_add_shared.command,
            Some(Commands::Account {
                command: AccountCommand::Add {
                    shared_client_secret: true,
                    per_account_secret: false,
                    no_login: false,
                    ..
                }
            })
        ));
        assert!(
            Cli::try_parse_from([
                "tasktwine",
                "account",
                "add",
                "personal",
                "--per-account-secret",
                "--shared-client-secret",
            ])
            .is_err()
        );
        let account_remove = Cli::try_parse_from([
            "tasktwine",
            "account",
            "remove",
            "work",
            "--provider",
            "google",
            "--purge-secrets",
        ])
        .unwrap();
        assert!(matches!(
            account_remove.command,
            Some(Commands::Account {
                command: AccountCommand::Remove {
                    label,
                    provider,
                    purge_secrets: true,
                }
            }) if label == "work" && provider == "google"
        ));

        for alias in ["link", "links", "group", "groups"] {
            assert!(matches!(
                Cli::try_parse_from(["tasktwine", alias, "list"])
                    .unwrap()
                    .command,
                Some(Commands::Link {
                    command: LinkCommand::List
                })
            ));
        }
        let link_add = Cli::try_parse_from([
            "tasktwine",
            "link",
            "add",
            "--id",
            "work-sync",
            "--endpoint",
            "google:work:Work",
            "--endpoint",
            "apple:Work",
            "--only-scheduled",
            "--no-completed",
        ])
        .unwrap();
        assert!(matches!(
            link_add.command,
            Some(Commands::Link {
                command: LinkCommand::Add {
                    id: Some(id),
                    endpoints,
                    only_scheduled: true,
                    no_completed: true,
                }
            }) if id == "work-sync" && endpoints == vec!["google:work:Work", "apple:Work"]
        ));
        let link_remove =
            Cli::try_parse_from(["tasktwine", "link", "remove", "work-sync"]).unwrap();
        assert!(matches!(
            link_remove.command,
            Some(Commands::Link {
                command: LinkCommand::Remove { id }
            }) if id == "work-sync"
        ));

        let login = Cli::try_parse_from(["tasktwine", "auth", "login", "--account", "p"]).unwrap();
        assert!(matches!(
            login.command,
            Some(Commands::Auth {
                command: AuthCommand::Login { account }
            }) if account == "p"
        ));

        let auth_status = Cli::try_parse_from(["tasktwine", "auth", "status"]).unwrap();
        assert!(matches!(
            auth_status.command,
            Some(Commands::Auth {
                command: AuthCommand::Status { account: None }
            })
        ));

        let logout = Cli::try_parse_from(["tasktwine", "auth", "logout"]).unwrap();
        assert!(matches!(
            logout.command,
            Some(Commands::Auth {
                command: AuthCommand::Logout { account }
            }) if account == "default"
        ));

        let lists = Cli::try_parse_from(["tasktwine", "lists", "--account", "work"]).unwrap();
        assert!(matches!(
            lists.command,
            Some(Commands::Lists { account: Some(a) }) if a == "work"
        ));

        let sync = Cli::try_parse_from([
            "tasktwine",
            "sync",
            "--once",
            "--full",
            "--dry-run",
            "--allow-mass-delete",
            "--group",
            "personal",
        ])
        .unwrap();
        assert!(matches!(
            sync.command,
            Some(Commands::Sync {
                once: true,
                full: true,
                dry_run: true,
                allow_mass_delete: true,
                group: Some(g)
            }) if g == "personal"
        ));

        assert!(matches!(
            Cli::try_parse_from(["tasktwine", "daemon"])
                .unwrap()
                .command,
            Some(Commands::Daemon)
        ));
        assert!(matches!(
            Cli::try_parse_from(["tasktwine", "status"])
                .unwrap()
                .command,
            Some(Commands::Status)
        ));
        assert!(matches!(
            Cli::try_parse_from(["tasktwine", "doctor"])
                .unwrap()
                .command,
            Some(Commands::Doctor)
        ));

        for sub in ["install", "uninstall", "start", "stop", "status"] {
            assert!(Cli::try_parse_from(["tasktwine", "service", sub]).is_ok());
        }
        let logs = Cli::try_parse_from(["tasktwine", "service", "logs", "--lines", "120"]).unwrap();
        assert!(matches!(
            logs.command,
            Some(Commands::Service {
                command: ServiceCommand::Logs { lines: 120 }
            })
        ));
    }

    #[test]
    fn google_accounts_for_sync_filters_by_group() {
        let config = AppConfig {
            groups: vec![
                SyncGroupConfig {
                    id: "personal".to_string(),
                    only_scheduled: false,
                    include_completed: true,
                    endpoints: vec![
                        GroupEndpoint {
                            provider: ProviderKind::Google,
                            account: Some("personal".to_string()),
                            list: "~default".to_string(),
                        },
                        GroupEndpoint {
                            provider: ProviderKind::Apple,
                            account: None,
                            list: "Personal".to_string(),
                        },
                    ],
                },
                SyncGroupConfig {
                    id: "work".to_string(),
                    only_scheduled: false,
                    include_completed: true,
                    endpoints: vec![
                        GroupEndpoint {
                            provider: ProviderKind::Google,
                            account: Some("work".to_string()),
                            list: "Work".to_string(),
                        },
                        GroupEndpoint {
                            provider: ProviderKind::Apple,
                            account: None,
                            list: "Work".to_string(),
                        },
                    ],
                },
            ],
            ..Default::default()
        };

        assert_eq!(
            config.active_google_accounts(None).unwrap(),
            vec!["personal".to_string(), "work".to_string()]
        );
        assert_eq!(
            config.active_google_accounts(Some("work")).unwrap(),
            vec!["work".to_string()]
        );
        assert!(config.active_google_accounts(Some("missing")).is_err());
    }

    #[test]
    fn select_token_store_file_backend_succeeds() {
        let dir = std::env::temp_dir().join("tasktwine-cli-store-test");
        let store = manage::select_token_store(TokenStoreKind::File, &dir).unwrap();
        assert!(
            store
                .load_token("missing-account-for-test")
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn dry_run_does_not_create_missing_state_db() {
        let dir = std::env::temp_dir().join(format!(
            "tasktwine-cli-dryrun-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = AppPaths {
            config_path: dir.join("config.toml"),
            data_dir: dir.join("data"),
            state_db_path: dir.join("data").join("state.sqlite3"),
            sync_lock_path: dir.join("data").join("sync.lock"),
            log_dir: dir.join("logs"),
        };
        fs::create_dir_all(&dir).unwrap();
        let mut cfg = AppConfig::empty();
        cfg.security.token_store = TokenStoreKind::File;
        cfg.save_to_path(&paths.config_path).unwrap();

        cmd_sync(&paths, false, true, false, None).await.unwrap();
        assert!(!paths.state_db_path.exists());
        assert!(!paths.data_dir.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn account_provider_guard_rejects_apple() {
        let err = parse_google_only_provider("apple", "add")
            .unwrap_err()
            .to_string();
        assert!(err.contains("Apple Reminders"));
        assert!(parse_google_only_provider("google", "add").is_ok());
        assert!(parse_google_only_provider("todoist", "add").is_err());
    }

    #[test]
    fn init_empty_auth_status_and_link_lifecycle_work_without_prompts() {
        let dir = std::env::temp_dir().join(format!(
            "tasktwine-cli-lifecycle-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = AppPaths {
            config_path: dir.join("config.toml"),
            data_dir: dir.join("data"),
            state_db_path: dir.join("data").join("state.sqlite3"),
            sync_lock_path: dir.join("data").join("sync.lock"),
            log_dir: dir.join("logs"),
        };

        cmd_init(&paths, DEFAULT_GOOGLE_ACCOUNT, None, false, true, true).unwrap();
        let mut cfg = AppConfig::load_from_path(&paths.config_path).unwrap();
        assert!(cfg.groups.is_empty());
        cfg.security.token_store = TokenStoreKind::File;
        cfg.save_to_path(&paths.config_path).unwrap();

        cmd_auth_status(&paths, None).unwrap();

        let endpoints = vec![
            "google:personal:~default".to_string(),
            "apple:Personal".to_string(),
        ];
        cmd_link_add(&paths, Some("p-sync".to_string()), &endpoints, true, true).unwrap();
        let after_add = AppConfig::load_from_path(&paths.config_path).unwrap();
        assert_eq!(after_add.groups.len(), 1);
        assert_eq!(after_add.groups[0].id, "p-sync");
        assert!(after_add.groups[0].only_scheduled);
        assert!(!after_add.groups[0].include_completed);

        let store = StateStore::open(&paths.state_db_path).unwrap();
        store.ensure_group("p-sync").unwrap();
        drop(store);

        cmd_link_remove(&paths, "p-sync").unwrap();
        let after_remove = AppConfig::load_from_path(&paths.config_path).unwrap();
        assert!(after_remove.groups.is_empty());
        let store = StateStore::open(&paths.state_db_path).unwrap();
        assert!(store.get_group_state("p-sync").unwrap().is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bare_entry_dispatch_respects_tty_and_config() {
        assert_eq!(decide_bare_entry(true, false), EntryAction::Onboarding);
        assert_eq!(decide_bare_entry(true, true), EntryAction::DashboardMenu);
        assert_eq!(decide_bare_entry(false, true), EntryAction::PrintStatus);
        assert_eq!(
            decide_bare_entry(false, false),
            EntryAction::MissingConfigError
        );
    }

    #[test]
    fn init_delegates_to_onboarding_only_when_bare_tty_and_missing_config() {
        assert!(should_delegate_init_to_onboarding(true, false, false));
        assert!(!should_delegate_init_to_onboarding(false, false, false));
        assert!(!should_delegate_init_to_onboarding(true, true, false));

        let bare = Cli::try_parse_from(["tasktwine", "init"]).unwrap();
        let Commands::Init {
            account,
            client_secret,
            force,
            non_interactive,
            empty,
        } = bare.command.unwrap()
        else {
            panic!("expected init subcommand");
        };
        assert!(!init_has_explicit_flags(
            account.as_deref(),
            client_secret.as_deref(),
            force,
            non_interactive,
            empty,
        ));

        for args in [
            vec!["tasktwine", "init", "--non-interactive"],
            vec!["tasktwine", "init", "--empty"],
            vec!["tasktwine", "init", "--client-secret", "/tmp/cs.json"],
            vec!["tasktwine", "init", "--force"],
            vec!["tasktwine", "init", "--account", "default"],
            vec!["tasktwine", "init", "--account", "work"],
        ] {
            let parsed = Cli::try_parse_from(&args).unwrap();
            let Commands::Init {
                account,
                client_secret,
                force,
                non_interactive,
                empty,
            } = parsed.command.unwrap()
            else {
                panic!("expected init subcommand for {args:?}");
            };
            let has_flags = init_has_explicit_flags(
                account.as_deref(),
                client_secret.as_deref(),
                force,
                non_interactive,
                empty,
            );
            assert!(has_flags, "expected has_flags=true for {args:?}");
            assert!(
                !should_delegate_init_to_onboarding(true, false, has_flags),
                "expected no onboarding delegation for {args:?}"
            );
        }
    }

    #[test]
    fn cli_parses_none_command_and_setup() {
        assert!(
            Cli::try_parse_from(["tasktwine"])
                .unwrap()
                .command
                .is_none()
        );
        assert!(matches!(
            Cli::try_parse_from(["tasktwine", "setup"]).unwrap().command,
            Some(Commands::Setup)
        ));
    }
}
