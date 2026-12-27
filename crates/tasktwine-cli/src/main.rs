//! Command-line interface for TaskTwine.

mod daemon;
mod dashboard;
mod interactive;
mod manage;
mod onboarding;

use std::collections::BTreeSet;
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use clap::{Parser, Subcommand};
use directories::BaseDirs;
use tasktwine_core::auth::{FileTokenStore, TokenStore};
use tasktwine_core::config::{
    AppConfig, DEFAULT_GOOGLE_ACCOUNT, GoogleAccountConfig, SyncGroupConfig, TokenStoreKind,
    default_config_path, validate_account_name,
};
use tasktwine_core::error::{Result, TaskTwineError};
use tasktwine_core::provider::{ProviderKind, TaskProvider};
use tasktwine_core::store::StateStore;
use tasktwine_core::{SyncEngine, SyncOptions};
use tasktwine_macos::launchd::{self, LaunchAgentConfig};
use tasktwine_provider_apple::AppleRemindersProvider;
use tasktwine_provider_google::{
    DEFAULT_OAUTH_SCOPE, TokenManager, load_client_secret_file, resolve_client_credentials,
};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

const OAUTH_LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
const APP_LOG_PREFIX: &str = "tasktwine.log";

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

#[derive(Debug, Clone)]
pub(crate) struct AppPaths {
    pub(crate) config_path: PathBuf,
    pub(crate) data_dir: PathBuf,
    pub(crate) state_db_path: PathBuf,
    pub(crate) log_dir: PathBuf,
}

impl AppPaths {
    fn resolve(cli_config: Option<&Path>) -> Result<Self> {
        let base_dirs = BaseDirs::new().ok_or_else(|| {
            TaskTwineError::Config("could not resolve user home directories".to_string())
        })?;
        let config_path = default_config_path(cli_config);
        let data_dir = base_dirs.data_local_dir().join("tasktwine");
        let state_db_path = data_dir.join("state.sqlite3");
        let log_dir = if cfg!(target_os = "macos") {
            base_dirs
                .home_dir()
                .join("Library")
                .join("Logs")
                .join("tasktwine")
        } else {
            data_dir.join("logs")
        };
        Ok(Self {
            config_path,
            data_dir,
            state_db_path,
            log_dir,
        })
    }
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

pub(crate) fn select_token_store(
    kind: TokenStoreKind,
    data_dir: &Path,
) -> Result<Arc<dyn TokenStore>> {
    match kind {
        TokenStoreKind::Keychain => {
            #[cfg(target_os = "macos")]
            {
                Ok(Arc::new(tasktwine_macos::KeychainTokenStore::new()))
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = data_dir;
                Err(TaskTwineError::Config(
                    "security.token_store = 'keychain' requires macOS; configure 'file' on this platform"
                        .to_string(),
                ))
            }
        }
        TokenStoreKind::File => Ok(Arc::new(FileTokenStore::new(data_dir.join("secrets")))),
    }
}

fn load_config(path: &Path) -> Result<AppConfig> {
    if !path.exists() {
        return Err(TaskTwineError::Config(format!(
            "config file not found at '{}' (run 'tasktwine init' first)",
            path.display()
        )));
    }
    AppConfig::load_from_path(path)
}

fn resolve_secret_input_path(path: &Path) -> PathBuf {
    if path.exists() {
        return path.to_path_buf();
    }
    let home = BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf());
    manage::sanitize_input_path(&path.to_string_lossy(), home.as_deref())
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
    validate_account_name(account)?;
    fs::create_dir_all(&paths.data_dir)?;
    fs::create_dir_all(&paths.log_dir)?;

    if !paths.config_path.exists() || force {
        let initial = if empty {
            AppConfig::empty()
        } else {
            AppConfig::default()
        };
        initial.save_to_path(&paths.config_path)?;
        if empty {
            println!("Wrote empty config: {}", paths.config_path.display());
        } else {
            println!("Wrote default config: {}", paths.config_path.display());
        }
    } else {
        println!("Using existing config: {}", paths.config_path.display());
    }

    let config = AppConfig::load_from_path(&paths.config_path)?;

    if let Some(secret_path) = client_secret {
        let resolved_path = resolve_secret_input_path(secret_path);
        let creds = load_client_secret_file(&resolved_path)?;
        let token_store = select_token_store(config.security.token_store, &paths.data_dir)?;
        token_store.save_client_credentials(account, &creds)?;
        println!(
            "Imported OAuth client credentials for account '{account}' (client_id={})",
            creds.client_id
        );
    }

    println!("Data directory: {}", paths.data_dir.display());
    println!("Log directory: {}", paths.log_dir.display());
    println!("Token store: {:?}", config.security.token_store);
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
    let config = load_config(&paths.config_path)?;
    let accounts = config.configured_google_accounts();
    if accounts.is_empty() {
        println!("No Google accounts configured.");
        return Ok(());
    }

    let active: BTreeSet<String> = config.active_google_accounts(None)?.into_iter().collect();
    let token_store = select_token_store(config.security.token_store, &paths.data_dir)?;

    for account in accounts {
        let has_profile = config.providers.google.accounts.contains_key(&account);
        let in_groups = active.contains(&account);
        let creds_status =
            describe_client_credentials_status(&config, token_store.as_ref(), &account)?;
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
    validate_account_name(label)?;

    let mut config = manage::load_or_init_empty(&paths.config_path)?;
    config.add_google_account(label, GoogleAccountConfig::default())?;

    let token_store = select_token_store(config.security.token_store, &paths.data_dir)?;
    let imported = if let Some(secret_path) = client_secret {
        let resolved_path = resolve_secret_input_path(secret_path);
        Some(manage::import_google_client_secret(
            token_store.as_ref(),
            label,
            &resolved_path,
            per_account_secret,
            shared_client_secret,
        )?)
    } else {
        None
    };

    fs::create_dir_all(&paths.data_dir)?;
    config.save_to_path(&paths.config_path)?;
    println!(
        "Added Google account '{label}' to {}",
        paths.config_path.display()
    );
    if let Some((slot, creds)) = imported {
        println!(
            "Imported OAuth client credentials into slot '{slot}' (client_id={})",
            creds.client_id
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
    validate_account_name(label)?;

    let mut config = load_config(&paths.config_path)?;
    let token_store = select_token_store(config.security.token_store, &paths.data_dir)?;
    let outcome = manage::remove_google_account_with_cleanup(
        &mut config,
        token_store.as_ref(),
        label,
        purge_secrets,
    )?;
    config.save_to_path(&paths.config_path)?;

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
    let config = load_config(&paths.config_path)?;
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
    let mut config = manage::load_or_init_empty(&paths.config_path)?;
    let mut endpoints = Vec::with_capacity(endpoint_specs.len());
    for spec in endpoint_specs {
        let endpoint = manage::parse_endpoint_spec(spec)?;
        if let Some(conflict) = manage::find_conflicting_group(&config, &endpoint, None) {
            return Err(TaskTwineError::Config(format!(
                "endpoint {} is already linked in group '{}'",
                manage::format_endpoint_label(&endpoint),
                conflict.id
            )));
        }
        endpoints.push(endpoint);
    }

    if endpoints.len() < 2 {
        return Err(TaskTwineError::Config(
            "a sync group requires at least 2 --endpoint arguments".to_string(),
        ));
    }

    let group_id = match id {
        Some(explicit) => explicit.trim().to_string(),
        None => {
            let hint = format!("{}-{}", endpoints[0].list, endpoints[1].list);
            config.suggest_group_id(&hint)
        }
    };

    let group = SyncGroupConfig {
        id: group_id,
        only_scheduled,
        include_completed: !no_completed,
        endpoints,
    };
    let warning =
        manage::is_same_kind_directional_delete_warning(&group, config.sync.delete_policy);
    config.add_group(group.clone())?;
    config.save_to_path(&paths.config_path)?;

    let labels: Vec<String> = group
        .endpoints
        .iter()
        .map(manage::format_endpoint_label)
        .collect();
    println!("Added sync group '{}' ({})", group.id, labels.join(" <-> "));
    if let Some(warn) = warning {
        eprintln!("warning: {warn}");
    }
    Ok(())
}

fn cmd_link_remove(paths: &AppPaths, id: &str) -> Result<()> {
    let mut config = load_config(&paths.config_path)?;
    let removed = config.remove_group(id)?;
    config.save_to_path(&paths.config_path)?;

    let removed_state = if paths.state_db_path.exists() {
        StateStore::open(&paths.state_db_path)?.delete_group(&removed.id)?
    } else {
        false
    };

    println!(
        "Removed sync group '{}' from {} (local_state_deleted={removed_state}; remote tasks were not deleted)",
        removed.id,
        paths.config_path.display()
    );
    Ok(())
}

fn describe_client_credentials_status(
    config: &AppConfig,
    token_store: &dyn TokenStore,
    account: &str,
) -> Result<String> {
    let effective = config.providers.google.effective_account(account);
    let direct_creds = token_store.load_client_credentials(account)?;
    if direct_creds.is_some() {
        Ok("present (stored)".to_string())
    } else if resolve_client_credentials(account, token_store, &effective, |key| {
        std::env::var(key).ok()
    })
    .is_ok()
    {
        Ok("present (fallback)".to_string())
    } else {
        Ok("missing".to_string())
    }
}

pub(crate) async fn cmd_auth_login(paths: &AppPaths, account: &str) -> Result<()> {
    validate_account_name(account)?;
    let config = load_config(&paths.config_path)?;
    let token_store = select_token_store(config.security.token_store, &paths.data_dir)?;
    let effective = config.providers.google.effective_account(account);
    let creds = resolve_client_credentials(account, token_store.as_ref(), &effective, |key| {
        std::env::var(key).ok()
    })?;
    let manager = TokenManager::new(account, token_store, creds)?;

    let token = manager
        .authorize_interactive(
            |auth_url| {
                println!(
                    "Open this URL in your browser to authorize Google Tasks for account '{account}':\n{auth_url}"
                );
                if let Err(err) = open::that(auth_url) {
                    eprintln!("warning: could not launch browser automatically: {err}");
                }
                Ok(())
            },
            DEFAULT_OAUTH_SCOPE,
            OAUTH_LOGIN_TIMEOUT,
        )
        .await?;

    let expires = token
        .expires_at
        .map(|ts| ts.to_rfc3339_opts(SecondsFormat::Secs, true))
        .unwrap_or_else(|| "unknown".to_string());
    let has_refresh = if token.refresh_token.is_some() {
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
    let config = load_config(&paths.config_path)?;
    let token_store = select_token_store(config.security.token_store, &paths.data_dir)?;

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
            describe_client_credentials_status(&config, token_store.as_ref(), &account)?;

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
    validate_account_name(account)?;
    let config = load_config(&paths.config_path)?;
    let token_store = select_token_store(config.security.token_store, &paths.data_dir)?;
    token_store.delete_token(account)?;
    println!("Removed stored OAuth token for Google account '{account}'");
    Ok(())
}

async fn cmd_lists(paths: &AppPaths, account_filter: Option<&str>) -> Result<()> {
    let config = load_config(&paths.config_path)?;
    let token_store = select_token_store(config.security.token_store, &paths.data_dir)?;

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
        match daemon::build_google_provider(&config, &account, Arc::clone(&token_store)) {
            Ok(provider) => match provider.list_containers().await {
                Ok(lists) => print_container_list(&lists),
                Err(err) => {
                    eprintln!("  error: {err}");
                    had_error = true;
                }
            },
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
        let apple = AppleRemindersProvider::new(
            config.providers.apple.subtasks_sqlite,
            config.sync.snooze_sync_mode,
        );
        match apple.list_containers().await {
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

fn open_state_store_for_sync(path: &Path, dry_run: bool) -> Result<StateStore> {
    if dry_run && !path.exists() {
        StateStore::open_in_memory()
    } else {
        StateStore::open(path)
    }
}

pub(crate) async fn cmd_sync(
    paths: &AppPaths,
    full: bool,
    dry_run: bool,
    allow_mass_delete: bool,
    group_filter: Option<String>,
) -> Result<()> {
    let config = load_config(&paths.config_path)?;
    let accounts = config.active_google_accounts(group_filter.as_deref())?;
    let token_store = select_token_store(config.security.token_store, &paths.data_dir)?;
    let store = open_state_store_for_sync(&paths.state_db_path, dry_run)?;
    let bundle = daemon::build_providers_for_accounts(&config, &accounts, token_store)?;

    let engine = SyncEngine::new(config, store, bundle.providers);
    let report = engine
        .sync(SyncOptions {
            force_full: full,
            dry_run,
            allow_mass_delete,
            trigger: tasktwine_core::model::TriggerKind::Manual,
            group_filter,
        })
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
    let config = load_config(&paths.config_path)?;
    let token_store = select_token_store(config.security.token_store, &paths.data_dir)?;
    let store = StateStore::open(&paths.state_db_path)?;
    daemon::run(config, store, token_store).await
}

fn make_absolute_path(path: &Path) -> Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(fs::canonicalize(&joined).unwrap_or(joined))
}

pub(crate) fn build_launch_agent_config(
    explicit_config: Option<&Path>,
) -> Result<LaunchAgentConfig> {
    let program_path = std::env::current_exe()?;
    let config_path = explicit_config.map(make_absolute_path).transpose()?;
    LaunchAgentConfig::default_for_user(program_path, config_path)
}

pub(crate) fn cmd_service(
    paths: &AppPaths,
    explicit_config: Option<&Path>,
    command: ServiceCommand,
) -> Result<()> {
    match command {
        ServiceCommand::Install => {
            let cfg = build_launch_agent_config(explicit_config)?;
            launchd::install(&cfg)?;
            println!(
                "Installed LaunchAgent '{}' at {}",
                cfg.label,
                cfg.plist_path.display()
            );
            Ok(())
        }
        ServiceCommand::Uninstall => {
            let cfg = build_launch_agent_config(explicit_config)?;
            launchd::uninstall(&cfg)?;
            println!("Uninstalled LaunchAgent '{}'", cfg.label);
            Ok(())
        }
        ServiceCommand::Start => {
            let cfg = build_launch_agent_config(explicit_config)?;
            launchd::start(&cfg)?;
            println!("Started LaunchAgent '{}'", cfg.label);
            Ok(())
        }
        ServiceCommand::Stop => {
            let cfg = build_launch_agent_config(explicit_config)?;
            launchd::stop(&cfg)?;
            println!("Stopped LaunchAgent '{}'", cfg.label);
            Ok(())
        }
        ServiceCommand::Status => {
            let cfg = build_launch_agent_config(explicit_config)?;
            let status = launchd::status(&cfg)?;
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
    let mut targets = Vec::new();
    if let Some(daily) = latest_daily_log_file(log_dir) {
        targets.push(daily);
    }
    let stderr_log = log_dir.join("launchd.err.log");
    if stderr_log.exists() && fs::metadata(&stderr_log).is_ok_and(|m| m.len() > 0) {
        targets.push(stderr_log);
    }
    let stdout_log = log_dir.join("launchd.out.log");
    if stdout_log.exists() && fs::metadata(&stdout_log).is_ok_and(|m| m.len() > 0) {
        targets.push(stdout_log);
    }

    if targets.is_empty() {
        println!("No log files found in {}", log_dir.display());
        return Ok(());
    }

    for (idx, path) in targets.iter().enumerate() {
        if idx > 0 {
            println!();
        }
        println!("==> {} <==", path.display());
        let content = fs::read_to_string(path)?;
        for line in tail_lines(&content, lines) {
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
    let mut failures = 0usize;

    let config = match load_config(&paths.config_path) {
        Ok(cfg) => {
            println!("[OK] Config valid: {}", paths.config_path.display());
            cfg
        }
        Err(err) => {
            println!("[FAIL] Config invalid: {err}");
            return Err(TaskTwineError::Internal(
                "doctor found 1 failure".to_string(),
            ));
        }
    };

    if paths.state_db_path.exists() {
        match StateStore::open(&paths.state_db_path).and_then(|store| store.schema_version()) {
            Ok(version) => {
                println!(
                    "[OK] State DB readable (schema v{version}): {}",
                    paths.state_db_path.display()
                );
            }
            Err(err) => {
                println!("[FAIL] State DB check failed: {err}");
                failures += 1;
            }
        }
    } else {
        println!(
            "[WARN] State DB not created yet: {}",
            paths.state_db_path.display()
        );
    }

    #[cfg(target_os = "macos")]
    {
        check_macos_binary(&mut failures);
    }

    let token_store = match select_token_store(config.security.token_store, &paths.data_dir) {
        Ok(store) => {
            match config.security.token_store {
                TokenStoreKind::File => {
                    let secrets_dir = paths.data_dir.join("secrets");
                    if secrets_dir.exists() {
                        match fs::read_dir(&secrets_dir) {
                            Ok(_) => println!(
                                "[OK] File token store readable: {}",
                                secrets_dir.display()
                            ),
                            Err(err) => {
                                println!("[FAIL] File token store unreadable: {err}");
                                failures += 1;
                            }
                        }
                    } else {
                        println!(
                            "[WARN] File token store directory not created yet: {}",
                            secrets_dir.display()
                        );
                    }
                }
                TokenStoreKind::Keychain => {
                    println!(
                        "[OK] Token store backend selected: macOS Keychain ({}) (checked per account below)",
                        tasktwine_macos::KEYCHAIN_SERVICE
                    );
                }
            }
            store
        }
        Err(err) => {
            println!("[FAIL] Token store unavailable: {err}");
            failures += 1;
            return Err(TaskTwineError::Internal(format!(
                "doctor found {failures} failure(s)"
            )));
        }
    };

    for group in &config.groups {
        if let Some(warning) =
            manage::is_same_kind_directional_delete_warning(group, config.sync.delete_policy)
        {
            println!("[WARN] {warning}");
        }
    }

    let configured_accounts = config.configured_google_accounts();
    let active_accounts: BTreeSet<String> =
        config.active_google_accounts(None)?.into_iter().collect();
    if configured_accounts.is_empty() {
        println!("[WARN] No Google accounts configured");
    }

    for account in configured_accounts {
        let is_active = active_accounts.contains(&account);
        let missing_tag = if is_active { "[FAIL]" } else { "[WARN]" };
        let inactive_note = if is_active {
            ""
        } else {
            " (not referenced by any group)"
        };
        let effective = config.providers.google.effective_account(&account);
        let creds_ok =
            match resolve_client_credentials(&account, token_store.as_ref(), &effective, |key| {
                std::env::var(key).ok()
            }) {
                Ok(creds) => {
                    println!(
                        "[OK] Google ({account}) client credentials available (client_id={})",
                        creds.client_id
                    );
                    true
                }
                Err(err) => {
                    println!(
                        "{missing_tag} Google ({account}) client credentials{inactive_note}: {err}"
                    );
                    if is_active {
                        failures += 1;
                    }
                    false
                }
            };

        let token_ok = match token_store.load_token(&account) {
            Ok(Some(token)) => {
                let expired = token.expires_at.is_some_and(|exp| exp <= Utc::now());
                let expires_text = token
                    .expires_at
                    .map(|ts| ts.to_rfc3339_opts(SecondsFormat::Secs, true))
                    .unwrap_or_else(|| "unknown".to_string());
                let has_refresh = token.refresh_token.is_some();
                if expired && !has_refresh {
                    println!(
                        "[WARN] Google ({account}) token expired at {expires_text} with no refresh token"
                    );
                } else {
                    let refresh_label = if has_refresh { "present" } else { "missing" };
                    println!(
                        "[OK] Google ({account}) token present (expires_at={expires_text}, refresh_token={refresh_label})"
                    );
                }
                true
            }
            Ok(None) => {
                println!(
                    "{missing_tag} Google ({account}) token missing{inactive_note} (run 'tasktwine auth login --account {account}')"
                );
                if is_active {
                    failures += 1;
                }
                false
            }
            Err(err) => {
                println!("[FAIL] Google ({account}) token store read error: {err}");
                failures += 1;
                false
            }
        };

        if creds_ok && token_ok {
            match daemon::build_google_provider(&config, &account, Arc::clone(&token_store)) {
                Ok(provider) => match provider.list_containers().await {
                    Ok(lists) => {
                        println!(
                            "[OK] Google ({account}) MCP reachable ({} task lists)",
                            lists.len()
                        );
                    }
                    Err(err) => {
                        println!("[FAIL] Google ({account}) MCP check failed: {err}");
                        failures += 1;
                    }
                },
                Err(err) => {
                    println!("[FAIL] Google ({account}) provider setup failed: {err}");
                    failures += 1;
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        use tasktwine_core::config::SubtasksSqliteMode;
        use tasktwine_provider_apple::{SubtasksProbeStatus, probe_subtasks_status};

        if !config.uses_provider(ProviderKind::Apple) {
            println!("[OK] Apple Reminders not used by any configured group (skipped)");
        } else {
            let apple = AppleRemindersProvider::new(
                config.providers.apple.subtasks_sqlite,
                config.sync.snooze_sync_mode,
            );
            match apple.list_containers().await {
                Ok(lists) => {
                    println!("[OK] Apple Reminders accessible ({} lists)", lists.len());
                }
                Err(err) => {
                    println!("[FAIL] Apple Reminders access failed: {err}");
                    failures += 1;
                }
            }

            match config.providers.apple.subtasks_sqlite {
                SubtasksSqliteMode::Off => {
                    println!("[OK] Apple subtasks SQLite disabled by config");
                }
                mode @ (SubtasksSqliteMode::Auto | SubtasksSqliteMode::Required) => {
                    let is_required = mode == SubtasksSqliteMode::Required;
                    match probe_subtasks_status(None) {
                        SubtasksProbeStatus::Available { readable_dbs } => {
                            println!(
                                "[OK] Apple subtasks SQLite store readable ({readable_dbs} database(s))"
                            );
                        }
                        SubtasksProbeStatus::PermissionDenied { path, detail } => {
                            let level = if is_required { "[FAIL]" } else { "[WARN]" };
                            println!(
                                "{level} Apple subtasks SQLite permission denied for '{}': {detail}. macOS TCC checks Full Disk Access for your terminal app when running the CLI, and for the tasktwine binary when running under LaunchAgent.",
                                path.display()
                            );
                            if is_required {
                                failures += 1;
                            }
                        }
                        SubtasksProbeStatus::Unavailable { detail } => {
                            let level = if is_required { "[FAIL]" } else { "[WARN]" };
                            let suffix = if is_required {
                                " (mode=required)"
                            } else {
                                " (falling back to flat mode)"
                            };
                            println!(
                                "{level} Apple subtasks SQLite store unavailable{suffix}: {detail}"
                            );
                            if is_required {
                                failures += 1;
                            }
                        }
                    }
                }
            }
        }
    }

    if failures > 0 {
        return Err(TaskTwineError::Internal(format!(
            "doctor found {failures} failure(s)"
        )));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn check_macos_binary(failures: &mut usize) {
    use tasktwine_macos::permissions::{
        BinarySigningStatus, has_embedded_info_plist, inspect_binary_signing,
    };

    let Ok(exe) = std::env::current_exe() else {
        println!("[WARN] Could not determine current executable path");
        return;
    };

    match inspect_binary_signing(&exe) {
        BinarySigningStatus::Signed { summary } => {
            println!("[OK] Binary is code-signed ({summary}): {}", exe.display());
        }
        BinarySigningStatus::AdHoc => {
            println!("[WARN] Binary is ad-hoc signed: {}", exe.display());
        }
        BinarySigningStatus::Unsigned => {
            println!("[WARN] Binary is not code-signed: {}", exe.display());
        }
        BinarySigningStatus::Unknown(detail) => {
            println!("[WARN] Could not verify code signature ({detail})");
        }
    }

    match has_embedded_info_plist(&exe) {
        Ok(true) => {
            println!("[OK] Embedded __TEXT,__info_plist section present");
        }
        Ok(false) => {
            println!("[FAIL] Missing embedded __TEXT,__info_plist section");
            *failures += 1;
        }
        Err(err) => {
            println!("[WARN] Could not inspect embedded __TEXT,__info_plist: {err}");
        }
    }
}

fn latest_daily_log_file(log_dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(log_dir).ok()?;
    let mut matches: Vec<(String, PathBuf)> = entries
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file() {
                return None;
            }
            let name = entry.file_name().into_string().ok()?;
            if name == APP_LOG_PREFIX || name.starts_with("tasktwine.log.") {
                Some((name, path))
            } else {
                None
            }
        })
        .collect();
    matches.sort_by(|a, b| a.0.cmp(&b.0));
    matches.pop().map(|(_, path)| path)
}

fn tail_lines(content: &str, max_lines: usize) -> Vec<&str> {
    if max_lines == 0 {
        return Vec::new();
    }
    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tasktwine_core::config::{GroupEndpoint, SyncGroupConfig};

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
    fn tail_lines_returns_expected_slice() {
        let sample = "line1\nline2\nline3\nline4\n";
        assert_eq!(tail_lines(sample, 0), Vec::<&str>::new());
        assert_eq!(tail_lines(sample, 2), vec!["line3", "line4"]);
        assert_eq!(
            tail_lines(sample, 10),
            vec!["line1", "line2", "line3", "line4"]
        );
        assert_eq!(tail_lines("", 5), Vec::<&str>::new());
    }

    #[test]
    fn latest_daily_log_file_selects_newest_matching_name() {
        let dir = std::env::temp_dir().join(format!(
            "tasktwine-cli-log-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("tasktwine.log.2026-12-20"), "old").unwrap();
        fs::write(dir.join("tasktwine.log.2026-12-25"), "new").unwrap();
        fs::write(dir.join("other.log"), "ignore").unwrap();

        let latest = latest_daily_log_file(&dir).unwrap();
        assert_eq!(
            latest.file_name().and_then(|s| s.to_str()),
            Some("tasktwine.log.2026-12-25")
        );
        let _ = fs::remove_dir_all(&dir);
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
        let store = select_token_store(TokenStoreKind::File, &dir).unwrap();
        assert!(
            store
                .load_token("missing-account-for-test")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn dry_run_does_not_create_missing_state_db() {
        let dir = std::env::temp_dir().join(format!(
            "tasktwine-cli-dryrun-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db_path = dir.join("nested").join("state.sqlite3");
        let store = open_state_store_for_sync(&db_path, true).unwrap();
        assert_eq!(store.schema_version().unwrap(), 2);
        assert!(!db_path.exists());
        assert!(!dir.exists());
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
