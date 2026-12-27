//! Interactive menus, account workflows, and sync-link builder built with `inquire`.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::SecondsFormat;
use directories::BaseDirs;
use inquire::ui::RenderConfig;
use inquire::validator::Validation;
use inquire::{Confirm, InquireError, Select, Text};
use tasktwine_core::auth::{OAuthClientCredentials, TokenStore};
use tasktwine_core::config::{
    AppConfig, DEFAULT_GOOGLE_ACCOUNT, GoogleAccountConfig, GroupEndpoint, SyncGroupConfig,
    validate_account_name,
};
use tasktwine_core::error::{Result, TaskTwineError};
use tasktwine_core::model::RemoteList;
use tasktwine_core::provider::{ProviderKind, TaskProvider};
use tasktwine_core::store::StateStore;
use tasktwine_provider_apple::AppleRemindersProvider;
use tasktwine_provider_google::{DEFAULT_OAUTH_SCOPE, TokenManager, load_client_secret_file};

use crate::{AppPaths, OAUTH_LOGIN_TIMEOUT, ServiceCommand, daemon, dashboard, manage, onboarding};

const HELP_SELECT: &str = "Up/Down move, Enter select, Esc back, Ctrl-C exit";
const HELP_TEXT: &str = "Enter submit, Esc back, Ctrl-C exit";
const CREATE_APPLE_LIST_SENTINEL: &str = "+ Create new Apple Reminders list...";

pub(crate) const TOP_LEVEL_MENU_LABELS: &[&str] = &[
    "Add sync link",
    "Edit or remove sync link",
    "Add account",
    "Manage accounts",
    "Sync now",
    "Permissions & diagnostics (doctor)",
    "Background service",
    "Re-run onboarding",
    "Exit",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainMenuAction {
    AddSyncLink,
    EditOrRemoveSyncLink,
    AddAccount,
    ManageAccounts,
    SyncNow,
    Doctor,
    BackgroundService,
    RerunOnboarding,
    Exit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderChoice {
    Google,
    Apple,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ManageAccountChoice {
    Google(String),
    Apple,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoogleAccountAction {
    ReLogin,
    ShowLists,
    UpdateClientSecret,
    Logout,
    Remove,
    Back,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppleAccountAction {
    ShowLists,
    #[cfg(target_os = "macos")]
    OpenRemindersSettings,
    #[cfg(target_os = "macos")]
    OpenFullDiskAccessAndReveal,
    Back,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditLinkAction {
    AddEndpoint,
    RemoveEndpoint,
    ToggleOnlyScheduled,
    ToggleIncludeCompleted,
    RemoveEntireLink,
    Back,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncMenuAction {
    IncrementalAll,
    FullAll,
    DryRunAll,
    SingleGroup,
    Back,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncModeChoice {
    Incremental,
    Full,
    DryRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceMenuAction {
    Install,
    Restart,
    Stop,
    Uninstall,
    ViewLogs,
    Back,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConflictAction {
    PickDifferent,
    AttachToExisting,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EndpointSource {
    Google(String),
    Apple,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AppleListPick {
    Existing(RemoteList),
    CreateNew,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CredentialChoice {
    ReuseExisting,
    ImportNew,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SecretSlotChoice {
    PerAccount,
    SharedDefault,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryAction {
    #[cfg(target_os = "macos")]
    OpenSettings,
    Retry,
    Back,
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DoctorQuickAction {
    OpenFullDiskAccess,
    OpenReminders,
    RevealBinary,
    Back,
}

pub(crate) struct MenuOption<T> {
    value: T,
    label: String,
}

impl<T> MenuOption<T> {
    pub(crate) fn new(value: T, label: impl Into<String>) -> Self {
        Self {
            value,
            label: label.into(),
        }
    }
}

impl<T> fmt::Display for MenuOption<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

/// Outcome of an interactive prompt or subflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PromptOutcome<T> {
    Value(T),
    Back,
    Exit,
}

/// Maps `inquire` errors so `Esc` navigates back and `Ctrl-C` exits cleanly.
pub(crate) fn map_inquire_result<T>(
    result: std::result::Result<T, InquireError>,
) -> Result<PromptOutcome<T>> {
    match result {
        Ok(value) => Ok(PromptOutcome::Value(value)),
        Err(InquireError::OperationCanceled) => Ok(PromptOutcome::Back),
        Err(InquireError::OperationInterrupted) => Ok(PromptOutcome::Exit),
        Err(InquireError::NotTTY) => Err(TaskTwineError::Config(
            "interactive prompt requires a terminal (TTY)".to_string(),
        )),
        Err(err) => Err(TaskTwineError::Internal(format!("prompt failed: {err}"))),
    }
}

/// Builds an `inquire` render config with styling disabled when `no_color` is `true`.
pub(crate) fn build_render_config(no_color: bool) -> RenderConfig<'static> {
    if no_color {
        RenderConfig::empty()
    } else {
        RenderConfig::default_colored()
    }
}

/// Returns the active `inquire` render config respecting the `NO_COLOR` environment variable.
pub(crate) fn prompt_render_config() -> RenderConfig<'static> {
    build_render_config(std::env::var_os("NO_COLOR").is_some())
}

/// Installs the `NO_COLOR`-aware global render config for subsequent `inquire` prompts.
pub(crate) fn init_prompt_style() {
    inquire::set_global_render_config(prompt_render_config());
}

pub(crate) fn prompt_select<T>(
    message: &str,
    options: Vec<MenuOption<T>>,
) -> Result<PromptOutcome<T>> {
    let prompt = Select::new(message, options).with_help_message(HELP_SELECT);
    match map_inquire_result(prompt.prompt())? {
        PromptOutcome::Value(selected) => Ok(PromptOutcome::Value(selected.value)),
        PromptOutcome::Back => Ok(PromptOutcome::Back),
        PromptOutcome::Exit => Ok(PromptOutcome::Exit),
    }
}

pub(crate) fn prompt_confirm(message: &str, default: bool) -> Result<PromptOutcome<bool>> {
    let prompt = Confirm::new(message).with_default(default);
    map_inquire_result(prompt.prompt())
}

/// Runs the interactive dashboard menu until the user exits or presses `Ctrl-C`.
pub(crate) async fn run_dashboard_menu(
    paths: &AppPaths,
    explicit_config: Option<&Path>,
) -> Result<()> {
    init_prompt_style();

    loop {
        let snapshot = dashboard::collect_snapshot(paths, explicit_config);
        println!();
        print!("{}", dashboard::format_dashboard(&snapshot));
        println!();

        let options = vec![
            MenuOption::new(MainMenuAction::AddSyncLink, TOP_LEVEL_MENU_LABELS[0]),
            MenuOption::new(
                MainMenuAction::EditOrRemoveSyncLink,
                TOP_LEVEL_MENU_LABELS[1],
            ),
            MenuOption::new(MainMenuAction::AddAccount, TOP_LEVEL_MENU_LABELS[2]),
            MenuOption::new(MainMenuAction::ManageAccounts, TOP_LEVEL_MENU_LABELS[3]),
            MenuOption::new(MainMenuAction::SyncNow, TOP_LEVEL_MENU_LABELS[4]),
            MenuOption::new(MainMenuAction::Doctor, TOP_LEVEL_MENU_LABELS[5]),
            MenuOption::new(MainMenuAction::BackgroundService, TOP_LEVEL_MENU_LABELS[6]),
            MenuOption::new(MainMenuAction::RerunOnboarding, TOP_LEVEL_MENU_LABELS[7]),
            MenuOption::new(MainMenuAction::Exit, TOP_LEVEL_MENU_LABELS[8]),
        ];

        let action = match prompt_select("Choose an action:", options)? {
            PromptOutcome::Value(action) => action,
            PromptOutcome::Back | PromptOutcome::Exit => return Ok(()),
        };

        match action {
            MainMenuAction::AddSyncLink => {
                let mut config = match manage::load_or_init_empty(&paths.config_path) {
                    Ok(cfg) => cfg,
                    Err(err) => {
                        eprintln!("error: {err}");
                        continue;
                    }
                };
                match run_link_builder_outcome(paths, &mut config, explicit_config).await? {
                    PromptOutcome::Value(true) => {
                        if matches!(
                            maybe_prompt_service_reload(explicit_config)?,
                            PromptOutcome::Exit
                        ) {
                            return Ok(());
                        }
                    }
                    PromptOutcome::Value(false) | PromptOutcome::Back => {}
                    PromptOutcome::Exit => return Ok(()),
                }
            }
            MainMenuAction::EditOrRemoveSyncLink => match run_edit_or_remove_link(paths).await? {
                PromptOutcome::Value(true) => {
                    if matches!(
                        maybe_prompt_service_reload(explicit_config)?,
                        PromptOutcome::Exit
                    ) {
                        return Ok(());
                    }
                }
                PromptOutcome::Value(false) | PromptOutcome::Back => {}
                PromptOutcome::Exit => return Ok(()),
            },
            MainMenuAction::AddAccount => {
                let mut config = match manage::load_or_init_empty(&paths.config_path) {
                    Ok(cfg) => cfg,
                    Err(err) => {
                        eprintln!("error: {err}");
                        continue;
                    }
                };
                match run_add_account_outcome(paths, &mut config).await? {
                    PromptOutcome::Value(added) => {
                        if added != "apple"
                            && matches!(
                                maybe_prompt_service_reload(explicit_config)?,
                                PromptOutcome::Exit
                            )
                        {
                            return Ok(());
                        }
                    }
                    PromptOutcome::Back => {}
                    PromptOutcome::Exit => return Ok(()),
                }
            }
            MainMenuAction::ManageAccounts => match run_manage_accounts(paths).await? {
                PromptOutcome::Value(true) => {
                    if matches!(
                        maybe_prompt_service_reload(explicit_config)?,
                        PromptOutcome::Exit
                    ) {
                        return Ok(());
                    }
                }
                PromptOutcome::Value(false) | PromptOutcome::Back => {}
                PromptOutcome::Exit => return Ok(()),
            },
            MainMenuAction::SyncNow => {
                if matches!(run_sync_menu(paths).await?, PromptOutcome::Exit) {
                    return Ok(());
                }
            }
            MainMenuAction::Doctor => {
                if matches!(run_doctor_menu(paths).await?, PromptOutcome::Exit) {
                    return Ok(());
                }
            }
            MainMenuAction::BackgroundService => {
                if matches!(
                    run_service_menu(paths, explicit_config)?,
                    PromptOutcome::Exit
                ) {
                    return Ok(());
                }
            }
            MainMenuAction::RerunOnboarding => {
                if matches!(
                    onboarding::run_outcome(paths, explicit_config).await?,
                    PromptOutcome::Exit
                ) {
                    return Ok(());
                }
            }
            MainMenuAction::Exit => return Ok(()),
        }
    }
}

/// Runs the provider-agnostic `Add account` flow (`Google Tasks` or `Apple Reminders`).
///
/// Returns the added account label (`<label>` for Google, `"apple"` for Apple Reminders),
/// or `Ok(None)` when canceled or interrupted.
#[allow(dead_code)]
pub(crate) async fn run_add_account(
    paths: &AppPaths,
    config: &mut AppConfig,
) -> Result<Option<String>> {
    match run_add_account_outcome(paths, config).await? {
        PromptOutcome::Value(label) => Ok(Some(label)),
        PromptOutcome::Back | PromptOutcome::Exit => Ok(None),
    }
}

pub(crate) async fn run_add_account_outcome(
    paths: &AppPaths,
    config: &mut AppConfig,
) -> Result<PromptOutcome<String>> {
    init_prompt_style();

    let options = vec![
        MenuOption::new(ProviderChoice::Google, "Google Tasks"),
        MenuOption::new(ProviderChoice::Apple, "Apple Reminders"),
    ];

    match prompt_select("Select a provider to connect:", options)? {
        PromptOutcome::Value(ProviderChoice::Google) => run_add_google_account(paths, config).await,
        PromptOutcome::Value(ProviderChoice::Apple) => run_add_apple_account(config).await,
        PromptOutcome::Back => Ok(PromptOutcome::Back),
        PromptOutcome::Exit => Ok(PromptOutcome::Exit),
    }
}

async fn run_add_google_account(
    paths: &AppPaths,
    config: &mut AppConfig,
) -> Result<PromptOutcome<String>> {
    let existing_labels = config.providers.google.accounts.clone();
    let label_prompt = Text::new("Google account label (e.g. personal, work):")
        .with_help_message(HELP_TEXT)
        .with_validator(move |input: &str| {
            let trimmed = input.trim();
            if let Err(err) = validate_account_name(trimmed) {
                return Ok(Validation::Invalid(err.to_string().into()));
            }
            if existing_labels.contains_key(trimmed) {
                return Ok(Validation::Invalid(
                    format!("Google account '{trimmed}' is already configured").into(),
                ));
            }
            Ok(Validation::Valid)
        });

    let label = match map_inquire_result(label_prompt.prompt())? {
        PromptOutcome::Value(raw) => raw.trim().to_string(),
        PromptOutcome::Back => return Ok(PromptOutcome::Back),
        PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
    };

    let token_store = crate::select_token_store(config.security.token_store, &paths.data_dir)?;
    let (creds, pending_save_slot) = match choose_google_credentials(token_store.as_ref(), &label)?
    {
        PromptOutcome::Value(selection) => selection,
        PromptOutcome::Back => return Ok(PromptOutcome::Back),
        PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
    };

    let mut next_config = config.clone();
    next_config.add_google_account(&label, GoogleAccountConfig::default())?;

    let manager = TokenManager::new(&label, Arc::clone(&token_store), creds.clone())?;
    let auth_future = manager.authorize_interactive(
        |auth_url| {
            println!(
                "Open this URL in your browser to authorize Google Tasks for account '{label}':\n{auth_url}"
            );
            if let Err(err) = open::that(auth_url) {
                eprintln!("warning: could not launch browser automatically: {err}");
            }
            Ok(())
        },
        DEFAULT_OAUTH_SCOPE,
        OAUTH_LOGIN_TIMEOUT,
    );

    let token = tokio::select! {
        res = auth_future => match res {
            Ok(tok) => tok,
            Err(err) => {
                eprintln!("error: Google authorization failed for '{label}': {err}");
                return Ok(PromptOutcome::Back);
            }
        },
        _ = tokio::signal::ctrl_c() => return Ok(PromptOutcome::Exit),
    };

    if let Some(slot) = pending_save_slot {
        token_store.save_client_credentials(&slot, &creds)?;
        println!(
            "Saved OAuth client credentials into slot '{slot}' (client_id={})",
            creds.client_id
        );
    }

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
        "Authorized Google account '{label}' (expires_at={expires}, refresh_token={has_refresh})"
    );

    match daemon::build_google_provider(&next_config, &label, Arc::clone(&token_store)) {
        Ok(provider) => match provider.list_containers().await {
            Ok(lists) => {
                println!("Google Tasks lists for '{label}':");
                crate::print_container_list(&lists);
            }
            Err(err) => {
                eprintln!("warning: could not fetch Google Tasks lists for '{label}': {err}");
            }
        },
        Err(err) => {
            eprintln!("warning: could not initialize Google provider for '{label}': {err}");
        }
    }

    fs::create_dir_all(&paths.data_dir)?;
    next_config.save_to_path(&paths.config_path)?;
    *config = next_config;
    println!(
        "Saved Google account '{label}' to {}",
        paths.config_path.display()
    );
    Ok(PromptOutcome::Value(label))
}

fn choose_google_credentials(
    token_store: &dyn TokenStore,
    label: &str,
) -> Result<PromptOutcome<(OAuthClientCredentials, Option<String>)>> {
    let per_account_creds = token_store.load_client_credentials(label)?;
    let default_creds = token_store.load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)?;

    if let Some(existing) = per_account_creds {
        let options = vec![
            MenuOption::new(
                CredentialChoice::ReuseExisting,
                format!(
                    "Reuse existing '{label}' client credentials (client_id={})",
                    existing.client_id
                ),
            ),
            MenuOption::new(
                CredentialChoice::ImportNew,
                "Import a different client_secret.json",
            ),
        ];
        return match prompt_select("OAuth client credentials:", options)? {
            PromptOutcome::Value(CredentialChoice::ReuseExisting) => {
                Ok(PromptOutcome::Value((existing, None)))
            }
            PromptOutcome::Value(CredentialChoice::ImportNew) => {
                prompt_new_google_secret(label, default_creds.is_some(), true)
            }
            PromptOutcome::Back => Ok(PromptOutcome::Back),
            PromptOutcome::Exit => Ok(PromptOutcome::Exit),
        };
    }

    if let Some(shared) = default_creds {
        let options = vec![
            MenuOption::new(
                CredentialChoice::ReuseExisting,
                format!(
                    "Reuse shared '{DEFAULT_GOOGLE_ACCOUNT}' client credentials (client_id={})",
                    shared.client_id
                ),
            ),
            MenuOption::new(
                CredentialChoice::ImportNew,
                "Import a different client_secret.json",
            ),
        ];
        return match prompt_select("OAuth client credentials:", options)? {
            PromptOutcome::Value(CredentialChoice::ReuseExisting) => {
                Ok(PromptOutcome::Value((shared, None)))
            }
            PromptOutcome::Value(CredentialChoice::ImportNew) => {
                prompt_new_google_secret(label, true, false)
            }
            PromptOutcome::Back => Ok(PromptOutcome::Back),
            PromptOutcome::Exit => Ok(PromptOutcome::Exit),
        };
    }

    prompt_new_google_secret(label, false, false)
}

fn prompt_new_google_secret(
    label: &str,
    default_exists: bool,
    per_account_exists: bool,
) -> Result<PromptOutcome<(OAuthClientCredentials, Option<String>)>> {
    let (_, creds) = match prompt_client_secret_file()? {
        PromptOutcome::Value(pair) => pair,
        PromptOutcome::Back => return Ok(PromptOutcome::Back),
        PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
    };

    let slot = if default_exists {
        if label == DEFAULT_GOOGLE_ACCOUNT {
            println!(
                "Warning: '{DEFAULT_GOOGLE_ACCOUNT}' client credentials are shared by Google accounts without their own client credentials."
            );
            match prompt_confirm(
                &format!("Overwrite shared '{DEFAULT_GOOGLE_ACCOUNT}' client credentials?"),
                false,
            )? {
                PromptOutcome::Value(true) => DEFAULT_GOOGLE_ACCOUNT.to_string(),
                PromptOutcome::Value(false) | PromptOutcome::Back => {
                    return Ok(PromptOutcome::Back);
                }
                PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
            }
        } else {
            let options = vec![
                MenuOption::new(
                    SecretSlotChoice::PerAccount,
                    format!("Store for '{label}' only (keep shared '{DEFAULT_GOOGLE_ACCOUNT}')"),
                ),
                MenuOption::new(
                    SecretSlotChoice::SharedDefault,
                    format!("Overwrite shared '{DEFAULT_GOOGLE_ACCOUNT}' credentials"),
                ),
            ];
            match prompt_select("Where should these client credentials be stored?", options)? {
                PromptOutcome::Value(SecretSlotChoice::PerAccount) => label.to_string(),
                PromptOutcome::Value(SecretSlotChoice::SharedDefault) => {
                    DEFAULT_GOOGLE_ACCOUNT.to_string()
                }
                PromptOutcome::Back => return Ok(PromptOutcome::Back),
                PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
            }
        }
    } else if per_account_exists {
        label.to_string()
    } else {
        DEFAULT_GOOGLE_ACCOUNT.to_string()
    };

    Ok(PromptOutcome::Value((creds, Some(slot))))
}

fn prompt_client_secret_file() -> Result<PromptOutcome<(PathBuf, OAuthClientCredentials)>> {
    let home = BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf());
    loop {
        let prompt =
            Text::new("Path to Google OAuth client_secret.json (drag-and-drop supported):")
                .with_help_message(HELP_TEXT);
        let raw = match map_inquire_result(prompt.prompt())? {
            PromptOutcome::Value(value) => value,
            PromptOutcome::Back => return Ok(PromptOutcome::Back),
            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
        };
        let path = manage::sanitize_input_path(&raw, home.as_deref());
        if path.as_os_str().is_empty() {
            eprintln!("error: path must not be empty");
            continue;
        }
        match load_client_secret_file(&path) {
            Ok(creds) => return Ok(PromptOutcome::Value((path, creds))),
            Err(err) => {
                eprintln!("error: could not load '{}': {err}", path.display());
            }
        }
    }
}

async fn run_add_apple_account(config: &AppConfig) -> Result<PromptOutcome<String>> {
    match fetch_apple_lists_with_retry(config).await? {
        PromptOutcome::Value(lists) => {
            println!("Apple Reminders access granted.");
            crate::print_container_list(&lists);
            Ok(PromptOutcome::Value("apple".to_string()))
        }
        PromptOutcome::Back => Ok(PromptOutcome::Back),
        PromptOutcome::Exit => Ok(PromptOutcome::Exit),
    }
}

async fn run_manage_accounts(paths: &AppPaths) -> Result<PromptOutcome<bool>> {
    let mut mutated = false;

    loop {
        let mut config = match manage::load_or_init_empty(&paths.config_path) {
            Ok(cfg) => cfg,
            Err(err) => {
                eprintln!("error: {err}");
                return Ok(PromptOutcome::Value(mutated));
            }
        };

        let mut options = Vec::new();
        for account in config.configured_google_accounts() {
            options.push(MenuOption::new(
                ManageAccountChoice::Google(account.clone()),
                format!("google:{account}"),
            ));
        }

        let show_apple = crate::dashboard::should_show_apple_account(
            config.uses_provider(ProviderKind::Apple),
            tasktwine_provider_apple::reminders_authorization_status(),
        );
        if show_apple {
            options.push(MenuOption::new(
                ManageAccountChoice::Apple,
                "apple:reminders",
            ));
        }

        if options.is_empty() {
            println!("No accounts connected yet. Use 'Add account' first.");
            return Ok(PromptOutcome::Value(mutated));
        }

        let selected = match prompt_select("Select an account to manage:", options)? {
            PromptOutcome::Value(choice) => choice,
            PromptOutcome::Back => return Ok(PromptOutcome::Value(mutated)),
            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
        };

        match selected {
            ManageAccountChoice::Google(label) => {
                match run_manage_google_account(paths, &mut config, &label).await? {
                    PromptOutcome::Value(changed) => mutated |= changed,
                    PromptOutcome::Back => {}
                    PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                }
            }
            ManageAccountChoice::Apple => match run_manage_apple_account(&config).await? {
                PromptOutcome::Value(()) | PromptOutcome::Back => {}
                PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
            },
        }
    }
}

async fn run_manage_google_account(
    paths: &AppPaths,
    config: &mut AppConfig,
    label: &str,
) -> Result<PromptOutcome<bool>> {
    let mut mutated = false;

    loop {
        let options = vec![
            MenuOption::new(GoogleAccountAction::ReLogin, "Re-login in browser"),
            MenuOption::new(GoogleAccountAction::ShowLists, "Show task lists"),
            MenuOption::new(
                GoogleAccountAction::UpdateClientSecret,
                "Update client_secret.json",
            ),
            MenuOption::new(GoogleAccountAction::Logout, "Logout (delete token only)"),
            MenuOption::new(GoogleAccountAction::Remove, "Remove account"),
            MenuOption::new(GoogleAccountAction::Back, "Back"),
        ];

        let action = match prompt_select(&format!("Manage google:{label}:"), options)? {
            PromptOutcome::Value(action) => action,
            PromptOutcome::Back => return Ok(PromptOutcome::Value(mutated)),
            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
        };

        match action {
            GoogleAccountAction::ReLogin => {
                if let Err(err) = crate::cmd_auth_login(paths, label).await {
                    eprintln!("error: {err}");
                }
            }
            GoogleAccountAction::ShowLists => {
                let token_store =
                    crate::select_token_store(config.security.token_store, &paths.data_dir)?;
                match daemon::build_google_provider(config, label, token_store) {
                    Ok(provider) => match provider.list_containers().await {
                        Ok(lists) => {
                            println!("Google Tasks lists for '{label}':");
                            crate::print_container_list(&lists);
                        }
                        Err(err) => eprintln!("error: {err}"),
                    },
                    Err(err) => eprintln!("error: {err}"),
                }
            }
            GoogleAccountAction::UpdateClientSecret => {
                let token_store =
                    crate::select_token_store(config.security.token_store, &paths.data_dir)?;
                let (secret_path, _) = match prompt_client_secret_file()? {
                    PromptOutcome::Value(pair) => pair,
                    PromptOutcome::Back => continue,
                    PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                };

                let default_exists = token_store
                    .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)?
                    .is_some();
                let other_accounts_exist = config
                    .configured_google_accounts()
                    .iter()
                    .any(|acct| acct != label);
                let (per_account, force_shared) = if label == DEFAULT_GOOGLE_ACCOUNT {
                    if default_exists {
                        println!(
                            "Warning: '{DEFAULT_GOOGLE_ACCOUNT}' client credentials are shared by Google accounts without their own client credentials."
                        );
                        match prompt_confirm(
                            &format!(
                                "Overwrite shared '{DEFAULT_GOOGLE_ACCOUNT}' client credentials?"
                            ),
                            false,
                        )? {
                            PromptOutcome::Value(true) => (false, true),
                            PromptOutcome::Value(false) | PromptOutcome::Back => continue,
                            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                        }
                    } else {
                        (false, true)
                    }
                } else {
                    let shared_label = if default_exists && other_accounts_exist {
                        format!(
                            "Overwrite shared '{DEFAULT_GOOGLE_ACCOUNT}' credentials (affects accounts without per-account secrets)"
                        )
                    } else if default_exists {
                        format!("Overwrite shared '{DEFAULT_GOOGLE_ACCOUNT}' credentials")
                    } else {
                        format!("Store as shared '{DEFAULT_GOOGLE_ACCOUNT}' credentials")
                    };

                    let slot_options = vec![
                        MenuOption::new(
                            SecretSlotChoice::PerAccount,
                            format!("Store for '{label}' only"),
                        ),
                        MenuOption::new(SecretSlotChoice::SharedDefault, shared_label),
                    ];
                    match prompt_select(
                        "Where should the updated client_secret.json be stored?",
                        slot_options,
                    )? {
                        PromptOutcome::Value(SecretSlotChoice::PerAccount) => (true, false),
                        PromptOutcome::Value(SecretSlotChoice::SharedDefault) => (false, true),
                        PromptOutcome::Back => continue,
                        PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                    }
                };

                match manage::import_google_client_secret(
                    token_store.as_ref(),
                    label,
                    &secret_path,
                    per_account,
                    force_shared,
                ) {
                    Ok((slot, creds)) => {
                        println!(
                            "Updated OAuth client credentials in slot '{slot}' (client_id={})",
                            creds.client_id
                        );
                    }
                    Err(err) => eprintln!("error: {err}"),
                }
            }
            GoogleAccountAction::Logout => {
                match prompt_confirm(
                    &format!("Delete stored OAuth token for google:{label}?"),
                    false,
                )? {
                    PromptOutcome::Value(true) => {
                        let token_store = crate::select_token_store(
                            config.security.token_store,
                            &paths.data_dir,
                        )?;
                        token_store.delete_token(label)?;
                        println!("Removed stored OAuth token for google:{label}");
                    }
                    PromptOutcome::Value(false) | PromptOutcome::Back => {}
                    PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                }
            }
            GoogleAccountAction::Remove => {
                let blocking_groups: Vec<String> = config
                    .groups
                    .iter()
                    .filter(|group| {
                        group.endpoints.iter().any(|ep| {
                            ep.provider == ProviderKind::Google && ep.account_name() == label
                        })
                    })
                    .map(|group| group.id.clone())
                    .collect();
                if !blocking_groups.is_empty() {
                    eprintln!(
                        "Cannot remove google:{label}: still used by sync link(s): {}. Remove or edit those links first.",
                        blocking_groups.join(", ")
                    );
                    continue;
                }

                println!(
                    "Removing google:{label} deletes only local profile and token state; remote Google Tasks data is not deleted."
                );
                match prompt_confirm(&format!("Remove google:{label}?"), false)? {
                    PromptOutcome::Value(true) => {}
                    PromptOutcome::Value(false) | PromptOutcome::Back => continue,
                    PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                }

                let purge_secrets = match prompt_confirm(
                    "Also purge non-shared OAuth client credentials (shared 'default' is preserved if other Google accounts remain)?",
                    false,
                )? {
                    PromptOutcome::Value(val) => val,
                    PromptOutcome::Back => continue,
                    PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                };

                let token_store =
                    crate::select_token_store(config.security.token_store, &paths.data_dir)?;
                let mut next_config = config.clone();
                match manage::remove_google_account_with_cleanup(
                    &mut next_config,
                    token_store.as_ref(),
                    label,
                    purge_secrets,
                ) {
                    Ok(outcome) => {
                        next_config.save_to_path(&paths.config_path)?;
                        *config = next_config;
                        mutated = true;
                        println!(
                            "Removed google:{label} (token_removed={}, client_credentials_removed={}, preserved_shared_default={}; remote tasks were not deleted)",
                            outcome.removed_token,
                            outcome.removed_client_credentials,
                            outcome.preserved_shared_default
                        );
                        return Ok(PromptOutcome::Value(mutated));
                    }
                    Err(err) => eprintln!("error: {err}"),
                }
            }
            GoogleAccountAction::Back => return Ok(PromptOutcome::Value(mutated)),
        }
    }
}

async fn run_manage_apple_account(config: &AppConfig) -> Result<PromptOutcome<()>> {
    loop {
        let mut options = vec![MenuOption::new(
            AppleAccountAction::ShowLists,
            "Show reminders lists",
        )];
        #[cfg(target_os = "macos")]
        {
            options.push(MenuOption::new(
                AppleAccountAction::OpenRemindersSettings,
                "Open Reminders privacy settings",
            ));
            options.push(MenuOption::new(
                AppleAccountAction::OpenFullDiskAccessAndReveal,
                "Open Full Disk Access settings & reveal binary in Finder",
            ));
        }
        options.push(MenuOption::new(AppleAccountAction::Back, "Back"));

        let action = match prompt_select("Manage apple:reminders:", options)? {
            PromptOutcome::Value(action) => action,
            PromptOutcome::Back => return Ok(PromptOutcome::Back),
            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
        };

        match action {
            AppleAccountAction::ShowLists => {
                let apple = AppleRemindersProvider::new(
                    config.providers.apple.subtasks_sqlite,
                    config.sync.snooze_sync_mode,
                );
                match apple.list_containers().await {
                    Ok(lists) => {
                        println!("Apple Reminders lists:");
                        crate::print_container_list(&lists);
                    }
                    Err(err) => eprintln!("error: {err}"),
                }
            }
            #[cfg(target_os = "macos")]
            AppleAccountAction::OpenRemindersSettings => {
                if let Err(err) = tasktwine_macos::permissions::open_reminders_settings() {
                    eprintln!("error: {err}");
                }
            }
            #[cfg(target_os = "macos")]
            AppleAccountAction::OpenFullDiskAccessAndReveal => {
                open_fda_and_reveal_binary();
            }
            AppleAccountAction::Back => return Ok(PromptOutcome::Back),
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn open_fda_and_reveal_binary() {
    println!(
        "macOS TCC grants Full Disk Access to your terminal app during CLI runs, and to the tasktwine binary itself when running under LaunchAgent."
    );
    match std::env::current_exe() {
        Ok(exe) => {
            if let Err(err) = tasktwine_macos::permissions::reveal_in_finder(&exe) {
                eprintln!(
                    "error: could not reveal '{}' in Finder: {err}",
                    exe.display()
                );
            }
        }
        Err(err) => eprintln!("error: could not locate current executable: {err}"),
    }
    if let Err(err) = tasktwine_macos::permissions::open_full_disk_access_settings() {
        eprintln!("error: could not open Full Disk Access settings: {err}");
    }
}

/// Interactive sync-link builder shared by onboarding and the dashboard menu.
///
/// Returns `Ok(true)` when a sync link was created or updated, or `Ok(false)` when canceled.
#[allow(dead_code)]
pub(crate) async fn run_link_builder(
    paths: &AppPaths,
    config: &mut AppConfig,
    explicit_config: Option<&Path>,
) -> Result<bool> {
    match run_link_builder_outcome(paths, config, explicit_config).await? {
        PromptOutcome::Value(saved) => Ok(saved),
        PromptOutcome::Back | PromptOutcome::Exit => Ok(false),
    }
}

pub(crate) async fn run_link_builder_outcome(
    paths: &AppPaths,
    config: &mut AppConfig,
    _explicit_config: Option<&Path>,
) -> Result<PromptOutcome<bool>> {
    init_prompt_style();

    if config.configured_google_accounts().is_empty() {
        println!(
            "Note: no Google accounts are configured yet. You can still link Apple Reminders lists or press Esc and choose 'Add account' first."
        );
    }

    let mut endpoints: Vec<GroupEndpoint> = Vec::new();
    let next_config = config.clone();

    while endpoints.len() < 2 {
        let prompt_label = if endpoints.is_empty() {
            "Pick Endpoint A:"
        } else {
            "Pick Endpoint B:"
        };
        match pick_endpoint_for_new_link(paths, &next_config, &endpoints, prompt_label).await? {
            EndpointPickResult::Picked(ep) => endpoints.push(ep),
            EndpointPickResult::AttachedToExisting(updated_config) => {
                *config = updated_config;
                return Ok(PromptOutcome::Value(true));
            }
            EndpointPickResult::Back => return Ok(PromptOutcome::Back),
            EndpointPickResult::Exit => return Ok(PromptOutcome::Exit),
        }
    }

    loop {
        match prompt_confirm("Add another endpoint to this sync link?", false)? {
            PromptOutcome::Value(true) => {
                match pick_endpoint_for_new_link(
                    paths,
                    &next_config,
                    &endpoints,
                    "Pick additional endpoint:",
                )
                .await?
                {
                    EndpointPickResult::Picked(ep) => endpoints.push(ep),
                    EndpointPickResult::AttachedToExisting(updated_config) => {
                        *config = updated_config;
                        return Ok(PromptOutcome::Value(true));
                    }
                    EndpointPickResult::Back => break,
                    EndpointPickResult::Exit => return Ok(PromptOutcome::Exit),
                }
            }
            PromptOutcome::Value(false) => break,
            PromptOutcome::Back => return Ok(PromptOutcome::Back),
            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
        }
    }

    let hint = format!("{}-{}", endpoints[0].list, endpoints[1].list);
    let default_id = next_config.suggest_group_id(&hint);
    let existing_ids: Vec<String> = next_config.groups.iter().map(|g| g.id.clone()).collect();
    let id_prompt = Text::new("Sync link ID:")
        .with_default(&default_id)
        .with_help_message(HELP_TEXT)
        .with_validator(move |input: &str| {
            let trimmed = input.trim();
            if trimmed.is_empty() {
                return Ok(Validation::Invalid("Link ID must not be empty".into()));
            }
            if existing_ids.iter().any(|existing| existing == trimmed) {
                return Ok(Validation::Invalid(
                    format!("Sync link '{trimmed}' already exists").into(),
                ));
            }
            Ok(Validation::Valid)
        });

    let group_id = match map_inquire_result(id_prompt.prompt())? {
        PromptOutcome::Value(value) => value.trim().to_string(),
        PromptOutcome::Back => return Ok(PromptOutcome::Back),
        PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
    };

    let group = build_default_sync_group(group_id, endpoints);
    let warning =
        manage::is_same_kind_directional_delete_warning(&group, next_config.sync.delete_policy);

    let mut committed = next_config;
    committed.add_group(group.clone())?;
    fs::create_dir_all(&paths.data_dir)?;
    committed.save_to_path(&paths.config_path)?;
    *config = committed;

    let labels: Vec<String> = group
        .endpoints
        .iter()
        .map(manage::format_endpoint_label)
        .collect();
    println!("Saved sync link '{}' ({})", group.id, labels.join(" <-> "));
    println!(
        "Syncing all tasks by default (scheduled, undated, and completed). Adjust filters anytime in 'Edit or remove sync link'."
    );
    if let Some(warn) = warning {
        eprintln!("warning: {warn}");
    }
    Ok(PromptOutcome::Value(true))
}

fn build_default_sync_group(id: String, endpoints: Vec<GroupEndpoint>) -> SyncGroupConfig {
    SyncGroupConfig {
        id,
        only_scheduled: false,
        include_completed: true,
        endpoints,
    }
}

fn update_group_filters_and_persist(
    paths: &AppPaths,
    config: &mut AppConfig,
    group_id: &str,
    only_scheduled: bool,
    include_completed: bool,
) -> Result<bool> {
    let existing = config
        .groups
        .iter()
        .find(|group| group.id == group_id)
        .ok_or_else(|| TaskTwineError::NotFound(format!("sync group '{group_id}'")))?;
    let relaxed = (existing.only_scheduled && !only_scheduled)
        || (!existing.include_completed && include_completed);

    let mut updated_group = existing.clone();
    updated_group.only_scheduled = only_scheduled;
    updated_group.include_completed = include_completed;

    let mut next_config = config.clone();
    next_config.update_group(updated_group)?;
    next_config.save_to_path(&paths.config_path)?;
    *config = next_config;

    if relaxed && paths.state_db_path.exists() {
        StateStore::open(&paths.state_db_path)?.reset_group_full_sync(group_id)
    } else {
        Ok(false)
    }
}

enum EndpointPickResult {
    Picked(GroupEndpoint),
    AttachedToExisting(AppConfig),
    Back,
    Exit,
}

async fn pick_endpoint_for_new_link(
    paths: &AppPaths,
    config: &AppConfig,
    already_selected: &[GroupEndpoint],
    prompt_label: &str,
) -> Result<EndpointPickResult> {
    loop {
        let endpoint = match pick_endpoint(paths, config, prompt_label).await? {
            PromptOutcome::Value(ep) => ep,
            PromptOutcome::Back => return Ok(EndpointPickResult::Back),
            PromptOutcome::Exit => return Ok(EndpointPickResult::Exit),
        };

        let instance_id = endpoint.provider_instance_id();
        if already_selected.iter().any(|existing| {
            existing.provider_instance_id() == instance_id
                && existing.list.trim() == endpoint.list.trim()
        }) {
            eprintln!(
                "error: {} is already selected in this link draft; pick another list",
                manage::format_endpoint_label(&endpoint)
            );
            continue;
        }

        if let Some(conflict) = manage::find_conflicting_group(config, &endpoint, None) {
            let conflict_id = conflict.id.clone();
            println!(
                "{} is already linked in group '{conflict_id}'.",
                manage::format_endpoint_label(&endpoint)
            );
            let attach_label = format_conflict_attach_label(&conflict_id, already_selected);
            let options = vec![
                MenuOption::new(ConflictAction::PickDifferent, "Pick a different list"),
                MenuOption::new(ConflictAction::AttachToExisting, attach_label),
                MenuOption::new(ConflictAction::Cancel, "Cancel"),
            ];
            match prompt_select("How would you like to proceed?", options)? {
                PromptOutcome::Value(ConflictAction::PickDifferent) => continue,
                PromptOutcome::Value(ConflictAction::AttachToExisting) => {
                    let mut updated = config.clone();
                    if already_selected.is_empty() {
                        match attach_endpoint_to_existing_group(paths, &mut updated, &conflict_id)
                            .await?
                        {
                            PromptOutcome::Value(true) => {
                                return Ok(EndpointPickResult::AttachedToExisting(updated));
                            }
                            PromptOutcome::Value(false) | PromptOutcome::Back => continue,
                            PromptOutcome::Exit => return Ok(EndpointPickResult::Exit),
                        }
                    }

                    match attach_endpoints_to_group_and_persist(
                        paths,
                        &mut updated,
                        &conflict_id,
                        already_selected,
                    )? {
                        AttachOutcome::Attached { warning } => {
                            let added_labels = format_endpoint_list(already_selected);
                            println!(
                                "Added {added_labels} to sync link '{conflict_id}' (next sync will run a full reconcile)."
                            );
                            if let Some(warn) = warning {
                                eprintln!("warning: {warn}");
                            }
                            return Ok(EndpointPickResult::AttachedToExisting(updated));
                        }
                        AttachOutcome::Conflict(message) => {
                            eprintln!("error: {message}");
                            continue;
                        }
                    }
                }
                PromptOutcome::Value(ConflictAction::Cancel) | PromptOutcome::Back => {
                    return Ok(EndpointPickResult::Back);
                }
                PromptOutcome::Exit => return Ok(EndpointPickResult::Exit),
            }
        }

        return Ok(EndpointPickResult::Picked(endpoint));
    }
}

fn format_endpoint_list(endpoints: &[GroupEndpoint]) -> String {
    endpoints
        .iter()
        .map(manage::format_endpoint_label)
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_conflict_attach_label(conflict_id: &str, already_selected: &[GroupEndpoint]) -> String {
    if already_selected.is_empty() {
        format!("Attach another endpoint to '{conflict_id}'")
    } else {
        format!(
            "Attach {} to '{conflict_id}'",
            format_endpoint_list(already_selected)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AttachOutcome {
    Attached { warning: Option<String> },
    Conflict(String),
}

fn attach_endpoints_to_group_and_persist(
    paths: &AppPaths,
    config: &mut AppConfig,
    group_id: &str,
    new_endpoints: &[GroupEndpoint],
) -> Result<AttachOutcome> {
    let mut updated_group = config
        .groups
        .iter()
        .find(|group| group.id == group_id)
        .cloned()
        .ok_or_else(|| TaskTwineError::NotFound(format!("sync group '{group_id}'")))?;

    for ep in new_endpoints {
        if let Some(conflict) = manage::find_conflicting_group(config, ep, None) {
            return Ok(AttachOutcome::Conflict(format!(
                "{} is already linked in group '{}'",
                manage::format_endpoint_label(ep),
                conflict.id
            )));
        }
        updated_group.endpoints.push(ep.clone());
    }

    let warning =
        manage::is_same_kind_directional_delete_warning(&updated_group, config.sync.delete_policy);

    let mut next_config = config.clone();
    next_config.update_group(updated_group)?;
    next_config.save_to_path(&paths.config_path)?;
    *config = next_config;

    if paths.state_db_path.exists() {
        let _ = StateStore::open(&paths.state_db_path)?.reset_group_full_sync(group_id)?;
    }

    Ok(AttachOutcome::Attached { warning })
}

async fn attach_endpoint_to_existing_group(
    paths: &AppPaths,
    config: &mut AppConfig,
    group_id: &str,
) -> Result<PromptOutcome<bool>> {
    loop {
        let new_ep = match pick_endpoint(
            paths,
            config,
            &format!("Pick a new endpoint to add to '{group_id}':"),
        )
        .await?
        {
            PromptOutcome::Value(ep) => ep,
            PromptOutcome::Back => return Ok(PromptOutcome::Value(false)),
            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
        };

        match attach_endpoints_to_group_and_persist(
            paths,
            config,
            group_id,
            std::slice::from_ref(&new_ep),
        )? {
            AttachOutcome::Attached { warning } => {
                println!(
                    "Added {} to sync link '{group_id}' (next sync will run a full reconcile).",
                    manage::format_endpoint_label(&new_ep)
                );
                if let Some(warn) = warning {
                    eprintln!("warning: {warn}");
                }
                return Ok(PromptOutcome::Value(true));
            }
            AttachOutcome::Conflict(message) => {
                eprintln!("error: {message}");
            }
        }
    }
}

async fn pick_endpoint(
    paths: &AppPaths,
    config: &AppConfig,
    prompt_label: &str,
) -> Result<PromptOutcome<GroupEndpoint>> {
    loop {
        let mut sources = Vec::new();
        for account in config.configured_google_accounts() {
            sources.push(MenuOption::new(
                EndpointSource::Google(account.clone()),
                format!("google:{account}"),
            ));
        }
        sources.push(MenuOption::new(EndpointSource::Apple, "apple:reminders"));

        let source = match prompt_select(prompt_label, sources)? {
            PromptOutcome::Value(src) => src,
            PromptOutcome::Back => return Ok(PromptOutcome::Back),
            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
        };

        match source {
            EndpointSource::Google(account) => {
                let token_store =
                    crate::select_token_store(config.security.token_store, &paths.data_dir)?;
                let provider = match daemon::build_google_provider(config, &account, token_store) {
                    Ok(p) => p,
                    Err(err) => {
                        eprintln!("error: could not open google:{account}: {err}");
                        continue;
                    }
                };
                let lists = match provider.list_containers().await {
                    Ok(items) => items,
                    Err(err) => {
                        eprintln!("error: could not fetch lists for google:{account}: {err}");
                        continue;
                    }
                };
                if lists.is_empty() {
                    eprintln!("No task lists returned for google:{account}.");
                    continue;
                }
                let options: Vec<MenuOption<RemoteList>> = lists
                    .iter()
                    .map(|list| MenuOption::new(list.clone(), format_list_choice(list, &lists)))
                    .collect();
                let chosen = match prompt_select(
                    &format!("Select a Google Tasks list from google:{account}:"),
                    options,
                )? {
                    PromptOutcome::Value(list) => list,
                    PromptOutcome::Back => continue,
                    PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                };
                let list_ref = manage::choose_google_list_ref(&chosen, &lists);
                return Ok(PromptOutcome::Value(GroupEndpoint {
                    provider: ProviderKind::Google,
                    account: Some(account),
                    list: list_ref,
                }));
            }
            EndpointSource::Apple => {
                let lists = match fetch_apple_lists_with_retry(config).await? {
                    PromptOutcome::Value(items) => items,
                    PromptOutcome::Back => continue,
                    PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                };
                let mut options: Vec<MenuOption<AppleListPick>> = lists
                    .iter()
                    .map(|list| {
                        MenuOption::new(
                            AppleListPick::Existing(list.clone()),
                            format_list_choice(list, &lists),
                        )
                    })
                    .collect();
                options.push(MenuOption::new(
                    AppleListPick::CreateNew,
                    CREATE_APPLE_LIST_SENTINEL,
                ));

                match prompt_select("Select an Apple Reminders list:", options)? {
                    PromptOutcome::Value(AppleListPick::Existing(chosen)) => {
                        let list_ref = manage::choose_apple_list_ref(&chosen, &lists);
                        return Ok(PromptOutcome::Value(GroupEndpoint {
                            provider: ProviderKind::Apple,
                            account: None,
                            list: list_ref,
                        }));
                    }
                    PromptOutcome::Value(AppleListPick::CreateNew) => {
                        let name_prompt = Text::new("New Apple Reminders list name:")
                            .with_help_message(HELP_TEXT)
                            .with_validator(|input: &str| {
                                if input.trim().is_empty() {
                                    Ok(Validation::Invalid("List name must not be empty".into()))
                                } else {
                                    Ok(Validation::Valid)
                                }
                            });
                        match map_inquire_result(name_prompt.prompt())? {
                            PromptOutcome::Value(name) => {
                                return Ok(PromptOutcome::Value(GroupEndpoint {
                                    provider: ProviderKind::Apple,
                                    account: None,
                                    list: name.trim().to_string(),
                                }));
                            }
                            PromptOutcome::Back => continue,
                            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                        }
                    }
                    PromptOutcome::Back => continue,
                    PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                }
            }
        }
    }
}

async fn fetch_apple_lists_with_retry(
    config: &AppConfig,
) -> Result<PromptOutcome<Vec<RemoteList>>> {
    loop {
        let apple = AppleRemindersProvider::new(
            config.providers.apple.subtasks_sqlite,
            config.sync.snooze_sync_mode,
        );
        match apple.list_containers().await {
            Ok(lists) => return Ok(PromptOutcome::Value(lists)),
            Err(err) => {
                eprintln!("error: could not access Apple Reminders: {err}");
                let mut options = Vec::new();
                #[cfg(target_os = "macos")]
                options.push(MenuOption::new(
                    RetryAction::OpenSettings,
                    "Open Reminders privacy settings",
                ));
                options.push(MenuOption::new(RetryAction::Retry, "Retry"));
                options.push(MenuOption::new(RetryAction::Back, "Back"));

                match prompt_select("Apple Reminders access failed:", options)? {
                    #[cfg(target_os = "macos")]
                    PromptOutcome::Value(RetryAction::OpenSettings) => {
                        if let Err(open_err) =
                            tasktwine_macos::permissions::open_reminders_settings()
                        {
                            eprintln!("error: could not open Reminders settings: {open_err}");
                        }
                    }
                    PromptOutcome::Value(RetryAction::Retry) => continue,
                    PromptOutcome::Value(RetryAction::Back) | PromptOutcome::Back => {
                        return Ok(PromptOutcome::Back);
                    }
                    PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                }
            }
        }
    }
}

fn format_list_choice(list: &RemoteList, all_lists: &[RemoteList]) -> String {
    let duplicate_title = all_lists
        .iter()
        .any(|other| other.id != list.id && other.title == list.title);
    let mut label = if list.title.trim().is_empty() {
        list.id.clone()
    } else {
        list.title.clone()
    };
    if duplicate_title {
        label.push_str(&format!(" [id={}]", list.id));
    }
    if list.is_default {
        label.push_str(" (default)");
    }
    label
}

async fn run_edit_or_remove_link(paths: &AppPaths) -> Result<PromptOutcome<bool>> {
    let mut mutated = false;

    loop {
        let mut config = match manage::load_or_init_empty(&paths.config_path) {
            Ok(cfg) => cfg,
            Err(err) => {
                eprintln!("error: {err}");
                return Ok(PromptOutcome::Value(mutated));
            }
        };

        if config.groups.is_empty() {
            println!("No sync links configured.");
            return Ok(PromptOutcome::Value(mutated));
        }

        let options: Vec<MenuOption<String>> = config
            .groups
            .iter()
            .map(|group| {
                let endpoints: Vec<String> = group
                    .endpoints
                    .iter()
                    .map(manage::format_endpoint_label)
                    .collect();
                MenuOption::new(
                    group.id.clone(),
                    format!("[{}] {}", group.id, endpoints.join(" <-> ")),
                )
            })
            .collect();

        let group_id = match prompt_select("Select a sync link to edit:", options)? {
            PromptOutcome::Value(id) => id,
            PromptOutcome::Back => return Ok(PromptOutcome::Value(mutated)),
            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
        };

        match run_edit_single_link(paths, &mut config, &group_id).await? {
            PromptOutcome::Value(changed) => mutated |= changed,
            PromptOutcome::Back => {}
            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
        }
    }
}

async fn run_edit_single_link(
    paths: &AppPaths,
    config: &mut AppConfig,
    group_id: &str,
) -> Result<PromptOutcome<bool>> {
    let mut mutated = false;

    loop {
        let Some(group) = config.groups.iter().find(|g| g.id == group_id).cloned() else {
            return Ok(PromptOutcome::Value(mutated));
        };

        let options = vec![
            MenuOption::new(EditLinkAction::AddEndpoint, "Add endpoint"),
            MenuOption::new(EditLinkAction::RemoveEndpoint, "Remove endpoint"),
            MenuOption::new(
                EditLinkAction::ToggleOnlyScheduled,
                format!(
                    "Toggle only_scheduled (currently {}: {})",
                    group.only_scheduled,
                    if group.only_scheduled {
                        "scheduled tasks only"
                    } else {
                        "all tasks, including undated"
                    }
                ),
            ),
            MenuOption::new(
                EditLinkAction::ToggleIncludeCompleted,
                format!(
                    "Toggle include_completed (currently {}: {})",
                    group.include_completed,
                    if group.include_completed {
                        "including completed"
                    } else {
                        "open tasks only"
                    }
                ),
            ),
            MenuOption::new(EditLinkAction::RemoveEntireLink, "Remove entire link"),
            MenuOption::new(EditLinkAction::Back, "Back"),
        ];

        let action = match prompt_select(&format!("Edit sync link '{group_id}':"), options)? {
            PromptOutcome::Value(action) => action,
            PromptOutcome::Back => return Ok(PromptOutcome::Value(mutated)),
            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
        };

        match action {
            EditLinkAction::AddEndpoint => {
                match attach_endpoint_to_existing_group(paths, config, group_id).await? {
                    PromptOutcome::Value(changed) => mutated |= changed,
                    PromptOutcome::Back => {}
                    PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                }
            }
            EditLinkAction::RemoveEndpoint => {
                if group.endpoints.len() <= 2 {
                    eprintln!(
                        "A sync link must keep at least 2 endpoints. Use 'Remove entire link' to delete it."
                    );
                    continue;
                }
                let ep_options: Vec<MenuOption<usize>> = group
                    .endpoints
                    .iter()
                    .enumerate()
                    .map(|(idx, ep)| MenuOption::new(idx, manage::format_endpoint_label(ep)))
                    .collect();
                let idx = match prompt_select("Select an endpoint to remove:", ep_options)? {
                    PromptOutcome::Value(i) => i,
                    PromptOutcome::Back => continue,
                    PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                };
                let removed_ep = group.endpoints[idx].clone();
                let confirm_msg = format!(
                    "Remove {} from '{group_id}'? Local sync state for '{group_id}' will be cleared; remote tasks are not deleted.",
                    manage::format_endpoint_label(&removed_ep)
                );
                match prompt_confirm(&confirm_msg, false)? {
                    PromptOutcome::Value(true) => {}
                    PromptOutcome::Value(false) | PromptOutcome::Back => continue,
                    PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                }

                let mut updated_group = group;
                updated_group.endpoints.remove(idx);
                let warning = manage::is_same_kind_directional_delete_warning(
                    &updated_group,
                    config.sync.delete_policy,
                );
                let mut next_config = config.clone();
                next_config.update_group(updated_group)?;
                next_config.save_to_path(&paths.config_path)?;
                *config = next_config;
                mutated = true;

                if paths.state_db_path.exists() {
                    let _ = StateStore::open(&paths.state_db_path)?.delete_group(group_id)?;
                }
                println!(
                    "Removed {} from '{group_id}' (remote tasks were not deleted).",
                    manage::format_endpoint_label(&removed_ep)
                );
                if let Some(warn) = warning {
                    eprintln!("warning: {warn}");
                }
            }
            EditLinkAction::ToggleOnlyScheduled => {
                let next_val = !group.only_scheduled;
                let reset = update_group_filters_and_persist(
                    paths,
                    config,
                    group_id,
                    next_val,
                    group.include_completed,
                )?;
                mutated = true;
                let suffix = if reset {
                    " (next sync will run a full reconcile)"
                } else {
                    ""
                };
                println!("Set only_scheduled={next_val} on '{group_id}'{suffix}.");
            }
            EditLinkAction::ToggleIncludeCompleted => {
                let next_val = !group.include_completed;
                let reset = update_group_filters_and_persist(
                    paths,
                    config,
                    group_id,
                    group.only_scheduled,
                    next_val,
                )?;
                mutated = true;
                let suffix = if reset {
                    " (next sync will run a full reconcile)"
                } else {
                    ""
                };
                println!("Set include_completed={next_val} on '{group_id}'{suffix}.");
            }
            EditLinkAction::RemoveEntireLink => {
                let confirm_msg = format!(
                    "Remove sync link '{group_id}' from config and local state? Remote tasks are not deleted."
                );
                match prompt_confirm(&confirm_msg, false)? {
                    PromptOutcome::Value(true) => {}
                    PromptOutcome::Value(false) | PromptOutcome::Back => continue,
                    PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                }

                let mut next_config = config.clone();
                next_config.remove_group(group_id)?;
                next_config.save_to_path(&paths.config_path)?;
                *config = next_config;
                mutated = true;

                let removed_state = if paths.state_db_path.exists() {
                    StateStore::open(&paths.state_db_path)?.delete_group(group_id)?
                } else {
                    false
                };
                println!(
                    "Removed sync link '{group_id}' (local_state_deleted={removed_state}; remote tasks were not deleted)."
                );
                return Ok(PromptOutcome::Value(mutated));
            }
            EditLinkAction::Back => return Ok(PromptOutcome::Value(mutated)),
        }
    }
}

async fn run_sync_menu(paths: &AppPaths) -> Result<PromptOutcome<()>> {
    loop {
        let options = vec![
            MenuOption::new(
                SyncMenuAction::IncrementalAll,
                "Incremental sync (all links)",
            ),
            MenuOption::new(SyncMenuAction::FullAll, "Full sync (all links)"),
            MenuOption::new(SyncMenuAction::DryRunAll, "Dry-run preview (all links)"),
            MenuOption::new(SyncMenuAction::SingleGroup, "Sync single link"),
            MenuOption::new(SyncMenuAction::Back, "Back"),
        ];

        let action = match prompt_select("Sync now:", options)? {
            PromptOutcome::Value(action) => action,
            PromptOutcome::Back => return Ok(PromptOutcome::Back),
            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
        };

        match action {
            SyncMenuAction::IncrementalAll => {
                if let Err(err) = crate::cmd_sync(paths, false, false, false, None).await {
                    eprintln!("error: {err}");
                }
            }
            SyncMenuAction::FullAll => {
                if let Err(err) = crate::cmd_sync(paths, true, false, false, None).await {
                    eprintln!("error: {err}");
                }
            }
            SyncMenuAction::DryRunAll => {
                if let Err(err) = crate::cmd_sync(paths, false, true, false, None).await {
                    eprintln!("error: {err}");
                }
            }
            SyncMenuAction::SingleGroup => {
                let config = match AppConfig::load_from_path(&paths.config_path) {
                    Ok(cfg) => cfg,
                    Err(err) => {
                        eprintln!("error: {err}");
                        continue;
                    }
                };
                if config.groups.is_empty() {
                    println!("No sync links configured.");
                    continue;
                }
                let group_options: Vec<MenuOption<String>> = config
                    .groups
                    .iter()
                    .map(|group| MenuOption::new(group.id.clone(), group.id.clone()))
                    .collect();
                let group_id = match prompt_select("Select a link to sync:", group_options)? {
                    PromptOutcome::Value(id) => id,
                    PromptOutcome::Back => continue,
                    PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                };
                let mode_options = vec![
                    MenuOption::new(SyncModeChoice::Incremental, "Incremental sync"),
                    MenuOption::new(SyncModeChoice::Full, "Full sync"),
                    MenuOption::new(SyncModeChoice::DryRun, "Dry-run preview"),
                ];
                let (full, dry_run) = match prompt_select("Select sync mode:", mode_options)? {
                    PromptOutcome::Value(SyncModeChoice::Incremental) => (false, false),
                    PromptOutcome::Value(SyncModeChoice::Full) => (true, false),
                    PromptOutcome::Value(SyncModeChoice::DryRun) => (false, true),
                    PromptOutcome::Back => continue,
                    PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                };
                if let Err(err) = crate::cmd_sync(paths, full, dry_run, false, Some(group_id)).await
                {
                    eprintln!("error: {err}");
                }
            }
            SyncMenuAction::Back => return Ok(PromptOutcome::Back),
        }
    }
}

async fn run_doctor_menu(paths: &AppPaths) -> Result<PromptOutcome<()>> {
    if let Err(err) = crate::cmd_doctor(paths).await {
        eprintln!("{err}");
    }

    #[cfg(target_os = "macos")]
    {
        loop {
            let options = vec![
                MenuOption::new(
                    DoctorQuickAction::OpenFullDiskAccess,
                    "Open Full Disk Access settings",
                ),
                MenuOption::new(DoctorQuickAction::OpenReminders, "Open Reminders settings"),
                MenuOption::new(DoctorQuickAction::RevealBinary, "Reveal binary in Finder"),
                MenuOption::new(DoctorQuickAction::Back, "Back"),
            ];
            match prompt_select("Quick actions:", options)? {
                PromptOutcome::Value(DoctorQuickAction::OpenFullDiskAccess) => {
                    if let Err(err) = tasktwine_macos::permissions::open_full_disk_access_settings()
                    {
                        eprintln!("error: {err}");
                    }
                }
                PromptOutcome::Value(DoctorQuickAction::OpenReminders) => {
                    if let Err(err) = tasktwine_macos::permissions::open_reminders_settings() {
                        eprintln!("error: {err}");
                    }
                }
                PromptOutcome::Value(DoctorQuickAction::RevealBinary) => {
                    match std::env::current_exe() {
                        Ok(exe) => {
                            if let Err(err) = tasktwine_macos::permissions::reveal_in_finder(&exe) {
                                eprintln!("error: {err}");
                            }
                        }
                        Err(err) => eprintln!("error: {err}"),
                    }
                }
                PromptOutcome::Value(DoctorQuickAction::Back) | PromptOutcome::Back => {
                    return Ok(PromptOutcome::Back);
                }
                PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        Ok(PromptOutcome::Back)
    }
}

fn run_service_menu(paths: &AppPaths, explicit_config: Option<&Path>) -> Result<PromptOutcome<()>> {
    loop {
        if let Err(err) = crate::cmd_service(paths, explicit_config, ServiceCommand::Status) {
            eprintln!("error: {err}");
        }

        let options = vec![
            MenuOption::new(ServiceMenuAction::Install, "Install"),
            MenuOption::new(ServiceMenuAction::Restart, "Restart"),
            MenuOption::new(ServiceMenuAction::Stop, "Stop"),
            MenuOption::new(ServiceMenuAction::Uninstall, "Uninstall"),
            MenuOption::new(ServiceMenuAction::ViewLogs, "View logs"),
            MenuOption::new(ServiceMenuAction::Back, "Back"),
        ];

        let command = match prompt_select("Background service:", options)? {
            PromptOutcome::Value(ServiceMenuAction::Install) => ServiceCommand::Install,
            PromptOutcome::Value(ServiceMenuAction::Restart) => ServiceCommand::Start,
            PromptOutcome::Value(ServiceMenuAction::Stop) => ServiceCommand::Stop,
            PromptOutcome::Value(ServiceMenuAction::Uninstall) => ServiceCommand::Uninstall,
            PromptOutcome::Value(ServiceMenuAction::ViewLogs) => ServiceCommand::Logs { lines: 50 },
            PromptOutcome::Value(ServiceMenuAction::Back) | PromptOutcome::Back => {
                return Ok(PromptOutcome::Back);
            }
            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
        };

        if let Err(err) = crate::cmd_service(paths, explicit_config, command) {
            eprintln!("error: {err}");
        }
    }
}

/// Prompts to restart the background LaunchAgent when it is currently loaded.
pub(crate) fn maybe_prompt_service_reload(
    explicit_config: Option<&Path>,
) -> Result<PromptOutcome<()>> {
    #[cfg(target_os = "macos")]
    {
        let cfg = match crate::build_launch_agent_config(explicit_config) {
            Ok(cfg) => cfg,
            Err(err) => {
                eprintln!("warning: could not inspect LaunchAgent status: {err}");
                return Ok(PromptOutcome::Value(()));
            }
        };
        let status = match tasktwine_macos::launchd::status(&cfg) {
            Ok(status) => status,
            Err(err) => {
                eprintln!("warning: could not inspect LaunchAgent status: {err}");
                return Ok(PromptOutcome::Value(()));
            }
        };
        if !status.loaded {
            return Ok(PromptOutcome::Value(()));
        }

        match prompt_confirm("Restart background service to apply changes?", true)? {
            PromptOutcome::Value(true) => {
                match tasktwine_macos::launchd::start(&cfg) {
                    Ok(()) => println!("Restarted LaunchAgent '{}'", cfg.label),
                    Err(err) => eprintln!("error: could not restart LaunchAgent: {err}"),
                }
                Ok(PromptOutcome::Value(()))
            }
            PromptOutcome::Value(false) | PromptOutcome::Back => Ok(PromptOutcome::Value(())),
            PromptOutcome::Exit => Ok(PromptOutcome::Exit),
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = explicit_config;
        Ok(PromptOutcome::Value(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_cancel_vs_interrupt_maps_esc_and_ctrl_c() {
        assert_eq!(
            map_inquire_result(Ok("ok")).unwrap(),
            PromptOutcome::Value("ok")
        );
        assert_eq!(
            map_inquire_result::<()>(Err(InquireError::OperationCanceled)).unwrap(),
            PromptOutcome::Back
        );
        assert_eq!(
            map_inquire_result::<()>(Err(InquireError::OperationInterrupted)).unwrap(),
            PromptOutcome::Exit
        );
        assert!(map_inquire_result::<()>(Err(InquireError::NotTTY)).is_err());

        let plain = build_render_config(true);
        assert!(!plain.prompt_prefix.content.trim().is_empty());
        assert!(plain.prompt_prefix.style.fg.is_none());
        assert!(plain.prompt_prefix.style.bg.is_none());
        assert!(!plain.highlighted_option_prefix.content.trim().is_empty());
        assert!(plain.highlighted_option_prefix.style.fg.is_none());
        assert!(plain.highlighted_option_prefix.style.bg.is_none());
        assert!(plain.selected_option.is_none());

        let colored = build_render_config(false);
        assert!(colored.prompt_prefix.style.fg.is_some());
        assert!(colored.highlighted_option_prefix.style.fg.is_some());
        assert!(colored.selected_option.is_some());
    }

    #[test]
    fn conflict_attach_label_uses_drafted_endpoints_when_present() {
        let ep_a = GroupEndpoint {
            provider: ProviderKind::Google,
            account: Some("personal".to_string()),
            list: "Work".to_string(),
        };
        let ep_b = GroupEndpoint {
            provider: ProviderKind::Apple,
            account: None,
            list: "Work".to_string(),
        };

        assert_eq!(
            format_conflict_attach_label("work-sync", &[]),
            "Attach another endpoint to 'work-sync'"
        );
        assert_eq!(
            format_conflict_attach_label("work-sync", std::slice::from_ref(&ep_a)),
            "Attach google:personal [Work] to 'work-sync'"
        );
        assert_eq!(
            format_conflict_attach_label("work-sync", &[ep_a, ep_b]),
            "Attach google:personal [Work], apple [Work] to 'work-sync'"
        );
    }

    #[test]
    fn attach_endpoints_to_group_persists_drafted_endpoint_and_resets_state() {
        use chrono::{TimeZone, Utc};
        use tasktwine_core::config::DeletePolicy;
        use tasktwine_core::store::GroupState;

        let dir = std::env::temp_dir().join(format!(
            "tasktwine-interactive-attach-test-{}",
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

        let mut config = AppConfig::empty();
        config.sync.delete_policy = DeletePolicy::GoogleToApple;
        config
            .add_group(SyncGroupConfig {
                id: "existing".to_string(),
                only_scheduled: false,
                include_completed: true,
                endpoints: vec![
                    GroupEndpoint {
                        provider: ProviderKind::Google,
                        account: Some("personal".to_string()),
                        list: "~default".to_string(),
                    },
                    GroupEndpoint {
                        provider: ProviderKind::Google,
                        account: Some("work".to_string()),
                        list: "~default".to_string(),
                    },
                ],
            })
            .unwrap();
        config.save_to_path(&paths.config_path).unwrap();

        let sync_time = Utc.with_ymd_and_hms(2026, 12, 25, 11, 0, 0).unwrap();
        let store = StateStore::open(&paths.state_db_path).unwrap();
        store
            .update_group_state(&GroupState {
                id: "existing".to_string(),
                last_full_sync_at: Some(sync_time),
                last_incremental_sync_at: Some(sync_time),
                last_successful_sync_at: Some(sync_time),
                updated_at: sync_time,
            })
            .unwrap();
        drop(store);

        let drafted = GroupEndpoint {
            provider: ProviderKind::Google,
            account: Some("other".to_string()),
            list: "Tasks".to_string(),
        };
        let outcome = attach_endpoints_to_group_and_persist(
            &paths,
            &mut config,
            "existing",
            std::slice::from_ref(&drafted),
        )
        .unwrap();
        assert!(matches!(
            outcome,
            AttachOutcome::Attached { warning: Some(_) }
        ));
        assert_eq!(config.groups[0].endpoints.len(), 3);
        assert!(config.groups[0].endpoints.contains(&drafted));

        let reloaded = AppConfig::load_from_path(&paths.config_path).unwrap();
        assert_eq!(reloaded.groups[0].endpoints.len(), 3);
        assert!(reloaded.groups[0].endpoints.contains(&drafted));

        let state = StateStore::open(&paths.state_db_path)
            .unwrap()
            .get_group_state("existing")
            .unwrap()
            .unwrap();
        assert!(state.last_full_sync_at.is_none());
        assert_eq!(state.last_incremental_sync_at, Some(sync_time));

        let conflict = attach_endpoints_to_group_and_persist(
            &paths,
            &mut config,
            "existing",
            std::slice::from_ref(&drafted),
        )
        .unwrap();
        assert!(matches!(conflict, AttachOutcome::Conflict(_)));
        let unchanged = AppConfig::load_from_path(&paths.config_path).unwrap();
        assert_eq!(unchanged.groups[0].endpoints.len(), 3);

        // State-store errors must propagate as Err rather than AttachOutcome::Conflict.
        fs::write(&paths.state_db_path, b"not a sqlite database").unwrap();
        let another = GroupEndpoint {
            provider: ProviderKind::Google,
            account: Some("extra".to_string()),
            list: "Inbox".to_string(),
        };
        assert!(
            attach_endpoints_to_group_and_persist(
                &paths,
                &mut config,
                "existing",
                std::slice::from_ref(&another),
            )
            .is_err()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_sync_group_includes_all_schedules_and_completed() {
        let endpoints = vec![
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
        ];
        let group = build_default_sync_group("personal".to_string(), endpoints.clone());
        assert_eq!(group.id, "personal");
        assert!(!group.only_scheduled);
        assert!(group.include_completed);
        assert_eq!(group.endpoints, endpoints);
    }

    #[test]
    fn update_group_filters_resets_full_sync_only_when_relaxing_filters() {
        use chrono::{TimeZone, Utc};
        use tasktwine_core::store::GroupState;

        let dir = std::env::temp_dir().join(format!(
            "tasktwine-interactive-filters-test-{}",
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

        let mut config = AppConfig::empty();
        config
            .add_group(build_default_sync_group(
                "personal".to_string(),
                vec![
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
            ))
            .unwrap();
        config.save_to_path(&paths.config_path).unwrap();

        let sync_time = Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap();
        let store = StateStore::open(&paths.state_db_path).unwrap();
        store
            .update_group_state(&GroupState {
                id: "personal".to_string(),
                last_full_sync_at: Some(sync_time),
                last_incremental_sync_at: Some(sync_time),
                last_successful_sync_at: Some(sync_time),
                updated_at: sync_time,
            })
            .unwrap();

        let reset =
            update_group_filters_and_persist(&paths, &mut config, "personal", true, true).unwrap();
        assert!(!reset);
        assert!(
            AppConfig::load_from_path(&paths.config_path)
                .unwrap()
                .groups[0]
                .only_scheduled
        );
        assert_eq!(
            store
                .get_group_state("personal")
                .unwrap()
                .unwrap()
                .last_full_sync_at,
            Some(sync_time)
        );

        let reset =
            update_group_filters_and_persist(&paths, &mut config, "personal", false, true).unwrap();
        assert!(reset);
        assert!(
            !AppConfig::load_from_path(&paths.config_path)
                .unwrap()
                .groups[0]
                .only_scheduled
        );
        assert!(
            store
                .get_group_state("personal")
                .unwrap()
                .unwrap()
                .last_full_sync_at
                .is_none()
        );

        store
            .update_group_state(&GroupState {
                id: "personal".to_string(),
                last_full_sync_at: Some(sync_time),
                last_incremental_sync_at: Some(sync_time),
                last_successful_sync_at: Some(sync_time),
                updated_at: sync_time,
            })
            .unwrap();

        let reset = update_group_filters_and_persist(&paths, &mut config, "personal", false, false)
            .unwrap();
        assert!(!reset);
        assert!(
            !AppConfig::load_from_path(&paths.config_path)
                .unwrap()
                .groups[0]
                .include_completed
        );
        assert_eq!(
            store
                .get_group_state("personal")
                .unwrap()
                .unwrap()
                .last_full_sync_at,
            Some(sync_time)
        );

        let reset =
            update_group_filters_and_persist(&paths, &mut config, "personal", false, true).unwrap();
        assert!(reset);
        assert!(
            AppConfig::load_from_path(&paths.config_path)
                .unwrap()
                .groups[0]
                .include_completed
        );
        assert!(
            store
                .get_group_state("personal")
                .unwrap()
                .unwrap()
                .last_full_sync_at
                .is_none()
        );

        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn top_level_menu_labels_are_provider_agnostic() {
        assert!(TOP_LEVEL_MENU_LABELS.contains(&"Add account"));
        assert!(TOP_LEVEL_MENU_LABELS.contains(&"Manage accounts"));
        for label in TOP_LEVEL_MENU_LABELS {
            let lower = label.to_ascii_lowercase();
            assert!(
                !lower.contains("google"),
                "unexpected provider label: {label}"
            );
            assert!(
                !lower.contains("apple"),
                "unexpected provider label: {label}"
            );
        }
    }
}
