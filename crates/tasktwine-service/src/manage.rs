//! Account, credential, sync-link, workspace initialization, and settings operations.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use directories::BaseDirs;
use tasktwine_core::auth::{FileTokenStore, OAuthClientCredentials, TokenStore};
use tasktwine_core::config::{
    AppConfig, AppleConfig, DEFAULT_GOOGLE_ACCOUNT, DeletePolicy, GoogleAccountConfig,
    GroupEndpoint, SecurityConfig, SyncConfig, SyncGroupConfig, TokenStoreKind,
    validate_account_name,
};
use tasktwine_core::error::{Result, TaskTwineError};
use tasktwine_core::model::RemoteList;
use tasktwine_core::provider::{ProviderKind, TaskProvider};
use tasktwine_core::store::StateStore;
use tasktwine_provider_google::{
    DEFAULT_OAUTH_SCOPE, GoogleTasksMcpProvider, McpClientBuilder, TokenManager,
    load_client_secret_file, resolve_client_credentials,
};

use crate::paths::AppPaths;
use crate::platform;

/// Default timeout for interactive OAuth 2.0 loopback authorization.
pub const OAUTH_LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// Outcome of removing a Google account profile and cleaning up its stored credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountRemovalOutcome {
    pub removed_token: bool,
    pub removed_client_credentials: bool,
    pub preserved_shared_default: bool,
}

/// Non-secret summary of an imported Google OAuth client credential file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedClientSecretInfo {
    pub slot: String,
    pub client_id: String,
}

/// Result of initializing a TaskTwine workspace on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitWorkspaceOutcome {
    pub config_created: bool,
    pub config_path: PathBuf,
    pub token_store_kind: TokenStoreKind,
    pub imported_client_id: Option<String>,
}

/// Result of adding a Google account profile to configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddAccountOutcome {
    pub account: String,
    pub config_path: PathBuf,
    pub imported_secret: Option<ImportedClientSecretInfo>,
}

/// Non-secret summary returned after Google OAuth authorization succeeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedAccountSummary {
    pub account: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub has_refresh_token: bool,
}

/// Request payload for creating a new sync group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddSyncLinkRequest {
    pub id: Option<String>,
    pub endpoints: Vec<GroupEndpoint>,
    pub only_scheduled: bool,
    pub include_completed: bool,
}

/// Result of creating or updating a sync group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncLinkMutationOutcome {
    pub group: SyncGroupConfig,
    pub warning: Option<String>,
    pub full_sync_reset: bool,
}

/// Result of removing a sync group from configuration and local state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveSyncLinkOutcome {
    pub removed_group: SyncGroupConfig,
    pub local_state_deleted: bool,
}

/// Opens the configured token store backend for `kind` and `data_dir`.
pub fn select_token_store(kind: TokenStoreKind, data_dir: &Path) -> Result<Arc<dyn TokenStore>> {
    match kind {
        TokenStoreKind::Keychain => platform::create_system_token_store(),
        TokenStoreKind::File => Ok(Arc::new(FileTokenStore::new(data_dir.join("secrets")))),
    }
}

/// Loads and validates an existing configuration file from `path`.
pub fn load_config(path: &Path) -> Result<AppConfig> {
    if !path.exists() {
        return Err(TaskTwineError::Config(format!(
            "config file not found at '{}' (run 'tasktwine init' first)",
            path.display()
        )));
    }
    AppConfig::load_from_path(path)
}

/// Resolves a user-supplied or drag-and-dropped client secret file path.
pub fn resolve_secret_input_path(path: &Path) -> PathBuf {
    if path.exists() {
        return path.to_path_buf();
    }
    let home = BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf());
    sanitize_input_path(&path.to_string_lossy(), home.as_deref())
}

/// Normalizes a user-supplied or drag-and-dropped filesystem path string.
///
/// Trims surrounding whitespace, strips one pair of matching outer quotes, unescapes
/// POSIX shell backslash escapes, and expands a leading `~` or `~/` using `home_dir`.
pub fn sanitize_input_path(raw: &str, home_dir: Option<&Path>) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return PathBuf::new();
    }

    let unquoted = strip_matching_quotes(trimmed);
    let unescaped = unescape_shell_chars(unquoted);

    if let Some(home) = home_dir {
        if unescaped == "~" {
            return home.to_path_buf();
        }
        if let Some(rest) = unescaped.strip_prefix("~/") {
            return home.join(rest);
        }
    }

    PathBuf::from(unescaped)
}

fn strip_matching_quotes(input: &str) -> &str {
    if input.len() >= 2
        && ((input.starts_with('\'') && input.ends_with('\''))
            || (input.starts_with('"') && input.ends_with('"')))
    {
        &input[1..input.len() - 1]
    } else {
        input
    }
}

fn unescape_shell_chars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(&next) = chars.peek()
            && matches!(
                next,
                ' ' | '\\'
                    | '\''
                    | '"'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '&'
                    | ';'
                    | '!'
                    | '$'
                    | '#'
                    | '*'
                    | '?'
                    | '<'
                    | '>'
                    | '|'
                    | '`'
                    | '~'
            )
        {
            out.push(next);
            chars.next();
            continue;
        }
        out.push(ch);
    }
    out
}

/// Parses an endpoint specification in `apple:<list>` or `google:<account>:<list>` format.
pub fn parse_endpoint_spec(spec: &str) -> Result<GroupEndpoint> {
    let trimmed = spec.trim();
    let Some((provider_raw, rest)) = trimmed.split_once(':') else {
        return Err(TaskTwineError::Validation(format!(
            "invalid endpoint spec '{spec}': expected 'apple:<list>' or 'google:<account>:<list>'"
        )));
    };

    match provider_raw {
        "apple" => {
            let list = rest.trim();
            if list.is_empty() {
                return Err(TaskTwineError::Validation(format!(
                    "invalid endpoint spec '{spec}': Apple Reminders list name must not be empty"
                )));
            }
            Ok(GroupEndpoint {
                provider: ProviderKind::Apple,
                account: None,
                list: list.to_string(),
            })
        }
        "google" => {
            let Some((account, list_raw)) = rest.split_once(':') else {
                return Err(TaskTwineError::Validation(format!(
                    "invalid endpoint spec '{spec}': expected 'google:<account>:<list>'"
                )));
            };
            validate_account_name(account)?;
            let list = list_raw.trim();
            if list.is_empty() {
                return Err(TaskTwineError::Validation(format!(
                    "invalid endpoint spec '{spec}': Google Tasks list name must not be empty"
                )));
            }
            Ok(GroupEndpoint {
                provider: ProviderKind::Google,
                account: Some(account.to_string()),
                list: list.to_string(),
            })
        }
        other => Err(TaskTwineError::Validation(format!(
            "unknown provider '{other}' in endpoint spec '{spec}': expected 'apple:<list>' or 'google:<account>:<list>'"
        ))),
    }
}

/// Formats a group endpoint for display (for example `google:personal [My Tasks]`).
pub fn format_endpoint_label(ep: &GroupEndpoint) -> String {
    format!("{} [{}]", ep.provider_instance_id(), ep.list)
}

/// Selects the config reference for a Google task list (`~default`, unique title, or ID).
pub fn choose_google_list_ref(list: &RemoteList, all_lists: &[RemoteList]) -> String {
    if list.is_default {
        return tasktwine_core::config::DEFAULT_GOOGLE_LIST.to_string();
    }
    choose_unique_title_or_id(list, all_lists)
}

/// Selects the config reference for an Apple Reminders list (unique title or ID).
pub fn choose_apple_list_ref(list: &RemoteList, all_lists: &[RemoteList]) -> String {
    choose_unique_title_or_id(list, all_lists)
}

fn choose_unique_title_or_id(list: &RemoteList, all_lists: &[RemoteList]) -> String {
    if !list.title.trim().is_empty()
        && !all_lists
            .iter()
            .any(|other| other.id != list.id && other.title == list.title)
    {
        list.title.clone()
    } else {
        list.id.clone()
    }
}

/// Imports a Google OAuth `client_secret.json` file into the token store without overwriting
/// an existing shared `"default"` slot unless `force_shared` is set.
///
/// Returns the storage slot key used alongside the parsed credentials.
pub fn import_google_client_secret(
    token_store: &dyn TokenStore,
    account: &str,
    secret_path: &Path,
    per_account: bool,
    force_shared: bool,
) -> Result<(String, OAuthClientCredentials)> {
    validate_account_name(account)?;
    if per_account && force_shared {
        return Err(TaskTwineError::Config(
            "cannot combine --per-account-secret and --shared-client-secret".to_string(),
        ));
    }

    let creds = load_client_secret_file(secret_path)?;
    let slot = if force_shared {
        DEFAULT_GOOGLE_ACCOUNT
    } else if per_account {
        account
    } else if token_store
        .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)?
        .is_none()
    {
        DEFAULT_GOOGLE_ACCOUNT
    } else {
        account
    };

    token_store.save_client_credentials(slot, &creds)?;
    Ok((slot.to_string(), creds))
}

fn secret_slot_present<T>(result: Result<Option<T>>) -> Result<bool> {
    match result {
        Ok(Some(_)) | Err(TaskTwineError::Auth(_)) => Ok(true),
        Ok(None) => Ok(false),
        Err(err) => Err(err),
    }
}

/// Removes a Google account profile from `config` and cleans up its stored token.
///
/// Client credentials are deleted only when `purge_secrets` is `true`. Shared `"default"` client
/// credentials are preserved whenever other configured Google accounts remain; when removing the
/// final remaining account, orphaned `"default"` client credentials are deleted as well.
/// Unreadable auth payloads (`TaskTwineError::Auth`) are treated as present so corrupt files or
/// entries can be removed without leaving config out of sync.
pub fn remove_google_account_with_cleanup(
    config: &mut AppConfig,
    token_store: &dyn TokenStore,
    label: &str,
    purge_secrets: bool,
) -> Result<AccountRemovalOutcome> {
    let mut next_config = config.clone();
    next_config.remove_google_account(label)?;

    let remaining_google = next_config.configured_google_accounts();
    let removed_token = secret_slot_present(token_store.load_token(label))?;

    let mut delete_label_credentials = false;
    let mut delete_default_credentials = false;
    let mut label_credentials_present = false;
    let mut default_credentials_present = false;
    let mut preserved_shared_default = false;

    if purge_secrets {
        if label == DEFAULT_GOOGLE_ACCOUNT && !remaining_google.is_empty() {
            preserved_shared_default =
                secret_slot_present(token_store.load_client_credentials(DEFAULT_GOOGLE_ACCOUNT))?;
        } else {
            delete_label_credentials = true;
            label_credentials_present =
                secret_slot_present(token_store.load_client_credentials(label))?;

            if label != DEFAULT_GOOGLE_ACCOUNT {
                let default_present = secret_slot_present(
                    token_store.load_client_credentials(DEFAULT_GOOGLE_ACCOUNT),
                )?;
                if remaining_google.is_empty() {
                    delete_default_credentials = true;
                    default_credentials_present = default_present;
                } else {
                    preserved_shared_default = default_present;
                }
            }
        }
    }

    token_store.delete_token(label)?;

    if delete_label_credentials {
        token_store.delete_client_credentials(label)?;
    }
    if delete_default_credentials {
        token_store.delete_client_credentials(DEFAULT_GOOGLE_ACCOUNT)?;
    }

    *config = next_config;
    Ok(AccountRemovalOutcome {
        removed_token,
        removed_client_credentials: label_credentials_present || default_credentials_present,
        preserved_shared_default,
    })
}

/// Loads `config_path` when it exists, or returns `AppConfig::empty()` without writing to disk.
pub fn load_or_init_empty(config_path: &Path) -> Result<AppConfig> {
    if config_path.exists() {
        AppConfig::load_from_path(config_path)
    } else {
        Ok(AppConfig::empty())
    }
}

/// Returns a warning when `group` contains endpoints of only one provider kind while
/// `delete_policy` is directional (`google_to_apple` or `apple_to_google`).
pub fn is_same_kind_directional_delete_warning(
    group: &SyncGroupConfig,
    delete_policy: DeletePolicy,
) -> Option<String> {
    let policy_label = match delete_policy {
        DeletePolicy::GoogleToApple => "google_to_apple",
        DeletePolicy::AppleToGoogle => "apple_to_google",
        DeletePolicy::TwoWay | DeletePolicy::NoDelete => return None,
    };

    let has_google = group
        .endpoints
        .iter()
        .any(|ep| ep.provider == ProviderKind::Google);
    let has_apple = group
        .endpoints
        .iter()
        .any(|ep| ep.provider == ProviderKind::Apple);

    let kind_label = match (has_google, has_apple) {
        (true, false) => "Google",
        (false, true) => "Apple",
        _ => return None,
    };

    Some(format!(
        "group '{}' links only {kind_label} endpoints while sync.delete_policy = '{policy_label}'; directional delete policies apply across Google and Apple providers (consider 'two_way' or 'no_delete')",
        group.id
    ))
}

/// Finds an existing sync group that already binds the same provider instance and list name.
pub fn find_conflicting_group<'a>(
    config: &'a AppConfig,
    candidate: &GroupEndpoint,
    ignore_group_id: Option<&str>,
) -> Option<&'a SyncGroupConfig> {
    let candidate_instance = candidate.provider_instance_id();
    let candidate_list = candidate.list.trim();
    config.groups.iter().find(|group| {
        if ignore_group_id.is_some_and(|ignore| group.id == ignore) {
            return false;
        }
        group.endpoints.iter().any(|ep| {
            ep.provider_instance_id() == candidate_instance && ep.list.trim() == candidate_list
        })
    })
}

/// Describes whether Google OAuth client credentials are stored directly, resolved via fallback, or missing.
pub fn describe_client_credentials_status(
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

/// Initializes TaskTwine directories, configuration (using the platform default token store),
/// and optional Google OAuth client credentials.
pub fn init_workspace(
    paths: &AppPaths,
    account: &str,
    client_secret: Option<&Path>,
    force: bool,
    empty: bool,
) -> Result<InitWorkspaceOutcome> {
    validate_account_name(account)?;
    let loaded_creds = client_secret
        .map(|secret_path| load_client_secret_file(&resolve_secret_input_path(secret_path)))
        .transpose()?;

    let (config, config_created) = if !paths.config_path.exists() || force {
        let mut initial = if empty {
            AppConfig::empty()
        } else {
            AppConfig::default()
        };
        initial.security.token_store = platform::default_token_store_kind();
        fs::create_dir_all(&paths.data_dir)?;
        fs::create_dir_all(&paths.log_dir)?;
        initial.save_to_path(&paths.config_path)?;
        (initial, true)
    } else {
        let existing = AppConfig::load_from_path(&paths.config_path)?;
        fs::create_dir_all(&paths.data_dir)?;
        fs::create_dir_all(&paths.log_dir)?;
        (existing, false)
    };

    let imported_client_id = if let Some(creds) = loaded_creds {
        let token_store = select_token_store(config.security.token_store, &paths.data_dir)?;
        token_store.save_client_credentials(account, &creds)?;
        Some(creds.client_id)
    } else {
        None
    };

    Ok(InitWorkspaceOutcome {
        config_created,
        config_path: paths.config_path.clone(),
        token_store_kind: config.security.token_store,
        imported_client_id,
    })
}

/// Adds a Google account profile and optionally imports its client secret file.
pub fn add_google_account(
    paths: &AppPaths,
    label: &str,
    client_secret: Option<&Path>,
    per_account_secret: bool,
    shared_client_secret: bool,
) -> Result<AddAccountOutcome> {
    validate_account_name(label)?;
    let existed = paths.config_path.exists();
    let mut config = load_or_init_empty(&paths.config_path)?;
    if !existed {
        config.security.token_store = platform::default_token_store_kind();
    }
    config.add_google_account(label, GoogleAccountConfig::default())?;

    let imported_secret = if let Some(secret_path) = client_secret {
        let token_store = select_token_store(config.security.token_store, &paths.data_dir)?;
        let resolved_path = resolve_secret_input_path(secret_path);
        let (slot, creds) = import_google_client_secret(
            token_store.as_ref(),
            label,
            &resolved_path,
            per_account_secret,
            shared_client_secret,
        )?;
        Some(ImportedClientSecretInfo {
            slot,
            client_id: creds.client_id,
        })
    } else {
        None
    };

    fs::create_dir_all(&paths.data_dir)?;
    config.save_to_path(&paths.config_path)?;

    Ok(AddAccountOutcome {
        account: label.to_string(),
        config_path: paths.config_path.clone(),
        imported_secret,
    })
}

/// Imports or updates Google OAuth client credentials for an account.
pub fn update_google_client_secret(
    paths: &AppPaths,
    account: &str,
    secret_path: &Path,
    per_account: bool,
    force_shared: bool,
) -> Result<ImportedClientSecretInfo> {
    validate_account_name(account)?;
    let config = load_config(&paths.config_path)?;
    let token_store = select_token_store(config.security.token_store, &paths.data_dir)?;
    let resolved_path = resolve_secret_input_path(secret_path);
    let (slot, creds) = import_google_client_secret(
        token_store.as_ref(),
        account,
        &resolved_path,
        per_account,
        force_shared,
    )?;
    Ok(ImportedClientSecretInfo {
        slot,
        client_id: creds.client_id,
    })
}

/// Runs Google OAuth 2.0 PKCE login and invokes `on_url` with the browser authorization URL.
pub async fn authorize_google_account<F>(
    paths: &AppPaths,
    account: &str,
    timeout: Duration,
    on_url: F,
) -> Result<AuthorizedAccountSummary>
where
    F: FnOnce(&str) -> Result<()>,
{
    validate_account_name(account)?;
    let config = load_config(&paths.config_path)?;
    let token_store = select_token_store(config.security.token_store, &paths.data_dir)?;
    let effective = config.providers.google.effective_account(account);
    let creds = resolve_client_credentials(account, token_store.as_ref(), &effective, |key| {
        std::env::var(key).ok()
    })?;
    let manager = TokenManager::new(account, token_store, creds)?;
    let token = manager
        .authorize_interactive(on_url, DEFAULT_OAUTH_SCOPE, timeout)
        .await?;
    Ok(AuthorizedAccountSummary {
        account: account.to_string(),
        expires_at: token.expires_at,
        has_refresh_token: token.refresh_token.is_some(),
    })
}

/// Deletes the stored OAuth token for a Google account profile.
pub fn logout_google_account(paths: &AppPaths, account: &str) -> Result<()> {
    validate_account_name(account)?;
    let config = load_config(&paths.config_path)?;
    let token_store = select_token_store(config.security.token_store, &paths.data_dir)?;
    token_store.delete_token(account)
}

/// Removes a Google account profile from config and cleans up stored credentials without deleting remote tasks.
pub fn remove_google_account(
    paths: &AppPaths,
    label: &str,
    purge_secrets: bool,
) -> Result<AccountRemovalOutcome> {
    validate_account_name(label)?;
    let mut config = load_config(&paths.config_path)?;
    let token_store = select_token_store(config.security.token_store, &paths.data_dir)?;
    let outcome = remove_google_account_with_cleanup(
        &mut config,
        token_store.as_ref(),
        label,
        purge_secrets,
    )?;
    config.save_to_path(&paths.config_path)?;
    Ok(outcome)
}

/// Lists accessible Google Tasks lists for `account`.
pub async fn list_google_containers(paths: &AppPaths, account: &str) -> Result<Vec<RemoteList>> {
    validate_account_name(account)?;
    let config = load_config(&paths.config_path)?;
    let token_store = select_token_store(config.security.token_store, &paths.data_dir)?;
    let effective = config.providers.google.effective_account(account);
    let creds = resolve_client_credentials(account, token_store.as_ref(), &effective, |key| {
        std::env::var(key).ok()
    })?;
    let token_manager = Arc::new(TokenManager::new(account, token_store, creds)?);
    let client = McpClientBuilder::new(effective.endpoint, token_manager).build()?;
    let provider = GoogleTasksMcpProvider::new(account, client)?;
    provider.list_containers().await
}

/// Lists accessible Apple Reminders lists via the platform local provider.
pub async fn list_apple_containers(paths: &AppPaths) -> Result<Vec<RemoteList>> {
    let config = load_config(&paths.config_path)?;
    let local = platform::build_local_provider(
        config.providers.apple.subtasks_sqlite,
        config.sync.snooze_sync_mode,
    )
    .ok_or_else(|| {
        TaskTwineError::Internal("Apple Reminders is unavailable on this platform".to_string())
    })?;
    local.as_task_provider().list_containers().await
}

/// Creates a new sync group and saves `config.toml`.
pub fn add_sync_link(
    paths: &AppPaths,
    request: AddSyncLinkRequest,
) -> Result<SyncLinkMutationOutcome> {
    let existed = paths.config_path.exists();
    let mut config = load_or_init_empty(&paths.config_path)?;
    if !existed {
        config.security.token_store = platform::default_token_store_kind();
    }
    for endpoint in &request.endpoints {
        if let Some(conflict) = find_conflicting_group(&config, endpoint, None) {
            return Err(TaskTwineError::Config(format!(
                "endpoint {} is already linked in group '{}'",
                format_endpoint_label(endpoint),
                conflict.id
            )));
        }
    }
    if request.endpoints.len() < 2 {
        return Err(TaskTwineError::Config(
            "a sync group requires at least 2 endpoints".to_string(),
        ));
    }

    let group_id = match request.id {
        Some(explicit) => explicit.trim().to_string(),
        None => {
            let hint = format!(
                "{}-{}",
                request.endpoints[0].list, request.endpoints[1].list
            );
            config.suggest_group_id(&hint)
        }
    };

    let group = SyncGroupConfig {
        id: group_id,
        only_scheduled: request.only_scheduled,
        include_completed: request.include_completed,
        endpoints: request.endpoints,
    };
    let warning = is_same_kind_directional_delete_warning(&group, config.sync.delete_policy);
    config.add_group(group.clone())?;
    config.save_to_path(&paths.config_path)?;

    Ok(SyncLinkMutationOutcome {
        group,
        warning,
        full_sync_reset: false,
    })
}

/// Updates an existing sync group and resets `last_full_sync_at` when filters are relaxed.
pub fn update_sync_link(
    paths: &AppPaths,
    group: SyncGroupConfig,
) -> Result<SyncLinkMutationOutcome> {
    let mut config = load_config(&paths.config_path)?;
    let existing = config
        .groups
        .iter()
        .find(|existing| existing.id == group.id)
        .ok_or_else(|| TaskTwineError::NotFound(format!("sync group '{}'", group.id)))?;
    let relaxed = (existing.only_scheduled && !group.only_scheduled)
        || (!existing.include_completed && group.include_completed);

    for endpoint in &group.endpoints {
        if let Some(conflict) = find_conflicting_group(&config, endpoint, Some(&group.id)) {
            return Err(TaskTwineError::Config(format!(
                "endpoint {} is already linked in group '{}'",
                format_endpoint_label(endpoint),
                conflict.id
            )));
        }
    }

    let warning = is_same_kind_directional_delete_warning(&group, config.sync.delete_policy);
    config.update_group(group.clone())?;
    config.save_to_path(&paths.config_path)?;

    let full_sync_reset = if relaxed && paths.state_db_path.exists() {
        StateStore::open(&paths.state_db_path)?.reset_group_full_sync(&group.id)?
    } else {
        false
    };

    Ok(SyncLinkMutationOutcome {
        group,
        warning,
        full_sync_reset,
    })
}

/// Removes a sync group from `config.toml` and deletes its local state without deleting remote tasks.
pub fn remove_sync_link(paths: &AppPaths, group_id: &str) -> Result<RemoveSyncLinkOutcome> {
    let mut config = load_config(&paths.config_path)?;
    let removed_group = config.remove_group(group_id)?;
    config.save_to_path(&paths.config_path)?;

    let local_state_deleted = if paths.state_db_path.exists() {
        StateStore::open(&paths.state_db_path)?.delete_group(&removed_group.id)?
    } else {
        false
    };

    Ok(RemoveSyncLinkOutcome {
        removed_group,
        local_state_deleted,
    })
}

/// Validates and atomically persists `[sync]`, `[security]`, and optional `[providers.apple]` settings.
pub fn save_settings(
    paths: &AppPaths,
    sync: SyncConfig,
    security: SecurityConfig,
    apple: Option<AppleConfig>,
) -> Result<AppConfig> {
    let mut config = load_config(&paths.config_path)?;
    config.sync = sync;
    config.security = security;
    if let Some(apple_config) = apple {
        config.providers.apple = apple_config;
    }
    config.validate()?;
    config.save_to_path(&paths.config_path)?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use chrono::{TimeZone, Utc};
    use tasktwine_core::auth::{
        FileTokenStore, MemoryTokenStore, OAuthClientCredentials, OAuthToken, TokenStore,
    };
    use tasktwine_core::config::{
        AppConfig, AppleConfig, ConflictPolicy, DEFAULT_GOOGLE_ACCOUNT, DeletePolicy,
        GoogleAccountConfig, GroupEndpoint, SecurityConfig, SnoozeSyncMode, SubtasksSqliteMode,
        SyncConfig, SyncGroupConfig, TokenStoreKind,
    };
    use tasktwine_core::error::TaskTwineError;
    use tasktwine_core::model::RemoteList;
    use tasktwine_core::provider::ProviderKind;
    use tasktwine_core::store::{GroupState, StateStore};

    use super::*;
    use crate::paths::AppPaths;
    use crate::platform;

    struct TempWorkspace {
        root: PathBuf,
        paths: AppPaths,
    }

    impl TempWorkspace {
        fn new(label: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "tasktwine-service-manage-{label}-{}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&root).unwrap();
            let data_dir = root.join("data");
            let paths = AppPaths {
                config_path: root.join("config.toml"),
                state_db_path: data_dir.join("state.sqlite3"),
                sync_lock_path: data_dir.join("sync.lock"),
                data_dir,
                log_dir: root.join("logs"),
            };
            Self { root, paths }
        }
    }

    impl Drop for TempWorkspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn sample_creds(tag: &str) -> OAuthClientCredentials {
        OAuthClientCredentials {
            client_id: format!("client-id-{tag}"),
            client_secret: format!("client-secret-{tag}"),
            auth_uri: Some("https://accounts.google.com/o/oauth2/auth".to_string()),
            token_uri: Some("https://oauth2.googleapis.com/token".to_string()),
            redirect_uris: vec!["http://127.0.0.1".to_string()],
        }
    }

    fn sample_token(tag: &str) -> OAuthToken {
        OAuthToken {
            access_token: format!("access-{tag}"),
            refresh_token: Some(format!("refresh-{tag}")),
            token_type: Some("Bearer".to_string()),
            scope: Some("https://www.googleapis.com/auth/tasks".to_string()),
            expires_at: None,
        }
    }

    fn write_secret_fixture(dir: &Path, name: &str, tag: &str) -> PathBuf {
        let path = dir.join(format!("{name}.json"));
        let payload = format!(
            r#"{{"installed":{{"client_id":"client-id-{tag}","client_secret":"client-secret-{tag}","auth_uri":"https://accounts.google.com/o/oauth2/auth","token_uri":"https://oauth2.googleapis.com/token","redirect_uris":["http://127.0.0.1"]}}}}"#
        );
        fs::write(&path, payload).unwrap();
        path
    }

    fn file_config_with_group(group: SyncGroupConfig) -> AppConfig {
        let mut config = AppConfig::empty();
        config.security.token_store = TokenStoreKind::File;
        config.add_group(group).unwrap();
        config
    }

    #[test]
    fn sanitize_input_path_handles_drag_drop_quotes_escapes_and_tilde() {
        let home = Some(Path::new("/Users/alice"));

        assert_eq!(
            sanitize_input_path("'~/Downloads/client\\ secret.json'\n", home),
            PathBuf::from("/Users/alice/Downloads/client secret.json")
        );
        assert_eq!(
            sanitize_input_path("\"/tmp/my dir/secret.json\"  \r\n", home),
            PathBuf::from("/tmp/my dir/secret.json")
        );
        assert_eq!(
            sanitize_input_path("~/secret.json", home),
            PathBuf::from("/Users/alice/secret.json")
        );
        assert_eq!(
            sanitize_input_path("~/secret.json", None),
            PathBuf::from("~/secret.json")
        );
        assert_eq!(
            sanitize_input_path("  /tmp/drag\\ and\\ drop.json \n", home),
            PathBuf::from("/tmp/drag and drop.json")
        );
        assert_eq!(
            sanitize_input_path("~", home),
            PathBuf::from("/Users/alice")
        );
        assert_eq!(sanitize_input_path("   \n", home), PathBuf::new());
    }

    #[test]
    fn parse_endpoint_spec_supports_colons_spaces_and_cyrillic() {
        assert_eq!(
            parse_endpoint_spec("apple:Покупки: Дом").unwrap(),
            GroupEndpoint {
                provider: ProviderKind::Apple,
                account: None,
                list: "Покупки: Дом".to_string(),
            }
        );
        assert_eq!(
            parse_endpoint_spec("google:work:Project: Q4").unwrap(),
            GroupEndpoint {
                provider: ProviderKind::Google,
                account: Some("work".to_string()),
                list: "Project: Q4".to_string(),
            }
        );
        assert_eq!(
            parse_endpoint_spec("google:personal:~default").unwrap(),
            GroupEndpoint {
                provider: ProviderKind::Google,
                account: Some("personal".to_string()),
                list: "~default".to_string(),
            }
        );

        for invalid in [
            "",
            "apple",
            "apple:",
            "apple:   ",
            "google",
            "google:work",
            "google:work:",
            "google:work:   ",
            "google::Tasks",
            "google:Work:Tasks",
            "google:bad/name:Tasks",
            "todoist:Inbox",
        ] {
            assert!(
                parse_endpoint_spec(invalid).is_err(),
                "expected error for endpoint spec '{invalid}'"
            );
        }
    }

    #[test]
    fn choose_list_ref_handles_default_unique_and_duplicate_titles() {
        let google_lists = vec![
            RemoteList {
                id: "g-default".to_string(),
                title: "My Tasks".to_string(),
                is_default: true,
            },
            RemoteList {
                id: "g-unique".to_string(),
                title: "Unique List".to_string(),
                is_default: false,
            },
            RemoteList {
                id: "g-dup-1".to_string(),
                title: "Dup".to_string(),
                is_default: false,
            },
            RemoteList {
                id: "g-dup-2".to_string(),
                title: "Dup".to_string(),
                is_default: false,
            },
        ];

        assert_eq!(
            choose_google_list_ref(&google_lists[0], &google_lists),
            "~default"
        );
        assert_eq!(
            choose_google_list_ref(&google_lists[1], &google_lists),
            "Unique List"
        );
        assert_eq!(
            choose_google_list_ref(&google_lists[2], &google_lists),
            "g-dup-1"
        );

        let apple_lists = vec![
            RemoteList {
                id: "cal-unique".to_string(),
                title: "Reminders".to_string(),
                is_default: true,
            },
            RemoteList {
                id: "cal-dup-1".to_string(),
                title: "Shared".to_string(),
                is_default: false,
            },
            RemoteList {
                id: "cal-dup-2".to_string(),
                title: "Shared".to_string(),
                is_default: false,
            },
        ];

        assert_eq!(
            choose_apple_list_ref(&apple_lists[0], &apple_lists),
            "Reminders"
        );
        assert_eq!(
            choose_apple_list_ref(&apple_lists[1], &apple_lists),
            "cal-dup-1"
        );
    }

    #[test]
    fn import_google_client_secret_protects_shared_default() {
        let ws = TempWorkspace::new("import-secret");
        let store = MemoryTokenStore::new();
        let secret_a = write_secret_fixture(&ws.root, "a", "a");
        let secret_b = write_secret_fixture(&ws.root, "b", "b");
        let secret_c = write_secret_fixture(&ws.root, "c", "c");

        let (slot1, creds1) =
            import_google_client_secret(&store, "personal", &secret_a, false, false).unwrap();
        assert_eq!(slot1, DEFAULT_GOOGLE_ACCOUNT);
        assert_eq!(creds1.client_id, "client-id-a");
        assert_eq!(
            store
                .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)
                .unwrap()
                .unwrap()
                .client_id,
            "client-id-a"
        );
        assert!(store.load_client_credentials("personal").unwrap().is_none());

        let (slot2, creds2) =
            import_google_client_secret(&store, "work", &secret_b, false, false).unwrap();
        assert_eq!(slot2, "work");
        assert_eq!(creds2.client_id, "client-id-b");
        assert_eq!(
            store
                .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)
                .unwrap()
                .unwrap()
                .client_id,
            "client-id-a"
        );
        assert_eq!(
            store
                .load_client_credentials("work")
                .unwrap()
                .unwrap()
                .client_id,
            "client-id-b"
        );

        let (slot3, _) =
            import_google_client_secret(&store, "work", &secret_c, false, true).unwrap();
        assert_eq!(slot3, DEFAULT_GOOGLE_ACCOUNT);
        assert_eq!(
            store
                .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)
                .unwrap()
                .unwrap()
                .client_id,
            "client-id-c"
        );

        let fresh_store = MemoryTokenStore::new();
        let (slot4, _) =
            import_google_client_secret(&fresh_store, "personal", &secret_a, true, false).unwrap();
        assert_eq!(slot4, "personal");
        assert!(
            fresh_store
                .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            fresh_store
                .load_client_credentials("personal")
                .unwrap()
                .unwrap()
                .client_id,
            "client-id-a"
        );

        assert!(
            import_google_client_secret(&fresh_store, "personal", &secret_a, true, true).is_err()
        );
    }

    #[test]
    fn remove_google_account_with_cleanup_preserves_shared_default() {
        let mut config = AppConfig::empty();
        config
            .add_google_account(DEFAULT_GOOGLE_ACCOUNT, GoogleAccountConfig::default())
            .unwrap();
        config
            .add_google_account("work", GoogleAccountConfig::default())
            .unwrap();

        let store = MemoryTokenStore::new();
        store
            .save_client_credentials(DEFAULT_GOOGLE_ACCOUNT, &sample_creds("shared"))
            .unwrap();
        store
            .save_token(DEFAULT_GOOGLE_ACCOUNT, &sample_token("default"))
            .unwrap();
        store.save_token("work", &sample_token("work")).unwrap();

        let outcome =
            remove_google_account_with_cleanup(&mut config, &store, DEFAULT_GOOGLE_ACCOUNT, true)
                .unwrap();
        assert_eq!(
            outcome,
            AccountRemovalOutcome {
                removed_token: true,
                removed_client_credentials: false,
                preserved_shared_default: true,
            }
        );
        assert!(
            !config
                .providers
                .google
                .accounts
                .contains_key(DEFAULT_GOOGLE_ACCOUNT)
        );
        assert!(store.load_token(DEFAULT_GOOGLE_ACCOUNT).unwrap().is_none());
        assert!(
            store
                .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)
                .unwrap()
                .is_some()
        );

        let last_outcome =
            remove_google_account_with_cleanup(&mut config, &store, "work", true).unwrap();
        assert_eq!(
            last_outcome,
            AccountRemovalOutcome {
                removed_token: true,
                removed_client_credentials: true,
                preserved_shared_default: false,
            }
        );
        assert!(store.load_token("work").unwrap().is_none());
        assert!(
            store
                .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn remove_google_account_with_cleanup_non_default_purge_preserves_shared_default() {
        let mut config = AppConfig::empty();
        config
            .add_google_account("personal", GoogleAccountConfig::default())
            .unwrap();
        config
            .add_google_account("work", GoogleAccountConfig::default())
            .unwrap();
        config
            .add_google_account("other", GoogleAccountConfig::default())
            .unwrap();

        let store = MemoryTokenStore::new();
        store
            .save_client_credentials(DEFAULT_GOOGLE_ACCOUNT, &sample_creds("shared"))
            .unwrap();
        store
            .save_client_credentials("work", &sample_creds("work"))
            .unwrap();
        store
            .save_token("personal", &sample_token("personal"))
            .unwrap();
        store.save_token("work", &sample_token("work")).unwrap();

        let personal_outcome =
            remove_google_account_with_cleanup(&mut config, &store, "personal", true).unwrap();
        assert_eq!(
            personal_outcome,
            AccountRemovalOutcome {
                removed_token: true,
                removed_client_credentials: false,
                preserved_shared_default: true,
            }
        );
        assert!(
            store
                .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)
                .unwrap()
                .is_some()
        );

        let work_outcome =
            remove_google_account_with_cleanup(&mut config, &store, "work", true).unwrap();
        assert_eq!(
            work_outcome,
            AccountRemovalOutcome {
                removed_token: true,
                removed_client_credentials: true,
                preserved_shared_default: true,
            }
        );
        assert!(store.load_client_credentials("work").unwrap().is_none());
        assert!(
            store
                .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn remove_google_account_with_cleanup_deletes_corrupt_json_secrets() {
        let ws = TempWorkspace::new("corrupt-secrets");
        fs::create_dir_all(&ws.paths.data_dir).unwrap();
        let store = FileTokenStore::new(ws.paths.data_dir.clone());

        let token_work = ws.paths.data_dir.join("token-work.json");
        let client_work = ws.paths.data_dir.join("client-work.json");
        let client_default = ws.paths.data_dir.join("client-default.json");
        let token_last = ws.paths.data_dir.join("token-last.json");

        fs::write(&token_work, "{invalid json").unwrap();
        fs::write(&client_work, "{invalid json").unwrap();
        fs::write(&client_default, "{invalid json").unwrap();
        fs::write(&token_last, "{invalid json").unwrap();

        let mut config = AppConfig::empty();
        config
            .add_google_account("work", GoogleAccountConfig::default())
            .unwrap();
        config
            .add_google_account("last", GoogleAccountConfig::default())
            .unwrap();

        let outcome =
            remove_google_account_with_cleanup(&mut config, &store, "work", true).unwrap();
        assert_eq!(
            outcome,
            AccountRemovalOutcome {
                removed_token: true,
                removed_client_credentials: true,
                preserved_shared_default: true,
            }
        );
        assert!(!token_work.exists());
        assert!(!client_work.exists());
        assert!(client_default.exists());

        let last_outcome =
            remove_google_account_with_cleanup(&mut config, &store, "last", true).unwrap();
        assert_eq!(
            last_outcome,
            AccountRemovalOutcome {
                removed_token: true,
                removed_client_credentials: true,
                preserved_shared_default: false,
            }
        );
        assert!(!token_last.exists());
        assert!(!client_default.exists());
    }

    #[test]
    fn remove_google_account_with_cleanup_aborts_before_delete_on_probe_io_error() {
        struct FailingProbeStore {
            deleted_token: AtomicBool,
        }

        impl TokenStore for FailingProbeStore {
            fn load_token(&self, _account: &str) -> Result<Option<OAuthToken>> {
                Ok(Some(sample_token("work")))
            }
            fn save_token(&self, _account: &str, _token: &OAuthToken) -> Result<()> {
                Ok(())
            }
            fn delete_token(&self, _account: &str) -> Result<()> {
                self.deleted_token.store(true, Ordering::SeqCst);
                Ok(())
            }
            fn load_client_credentials(
                &self,
                _account: &str,
            ) -> Result<Option<OAuthClientCredentials>> {
                Err(TaskTwineError::Io(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "permission denied",
                )))
            }
            fn save_client_credentials(
                &self,
                _account: &str,
                _creds: &OAuthClientCredentials,
            ) -> Result<()> {
                Ok(())
            }
            fn delete_client_credentials(&self, _account: &str) -> Result<()> {
                Ok(())
            }
        }

        let mut config = AppConfig::empty();
        config
            .add_google_account("work", GoogleAccountConfig::default())
            .unwrap();
        let store = FailingProbeStore {
            deleted_token: AtomicBool::new(false),
        };

        let err = remove_google_account_with_cleanup(&mut config, &store, "work", true)
            .expect_err("expected I/O error from client credential probe");
        assert!(matches!(err, TaskTwineError::Io(_)));
        assert!(!store.deleted_token.load(Ordering::SeqCst));
        assert!(config.providers.google.accounts.contains_key("work"));
    }

    #[test]
    fn remove_google_account_blocks_referenced_account_and_keeps_secrets_without_purge() {
        let mut config = AppConfig::empty();
        config
            .add_google_account("personal", GoogleAccountConfig::default())
            .unwrap();
        config
            .add_group(SyncGroupConfig {
                id: "p-link".to_string(),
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
            })
            .unwrap();

        let store = MemoryTokenStore::new();
        store
            .save_token("personal", &sample_token("personal"))
            .unwrap();
        store
            .save_client_credentials("personal", &sample_creds("personal"))
            .unwrap();

        assert!(remove_google_account_with_cleanup(&mut config, &store, "personal", true).is_err());
        assert!(store.load_token("personal").unwrap().is_some());
        assert!(store.load_client_credentials("personal").unwrap().is_some());

        config.remove_group("p-link").unwrap();
        let outcome =
            remove_google_account_with_cleanup(&mut config, &store, "personal", false).unwrap();
        assert_eq!(
            outcome,
            AccountRemovalOutcome {
                removed_token: true,
                removed_client_credentials: false,
                preserved_shared_default: false,
            }
        );
        assert!(store.load_token("personal").unwrap().is_none());
        assert!(store.load_client_credentials("personal").unwrap().is_some());
    }

    #[test]
    fn same_kind_directional_delete_warning_flags_google_and_apple_pairs() {
        let google_pair = SyncGroupConfig {
            id: "g-pair".to_string(),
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
        };
        let apple_pair = SyncGroupConfig {
            id: "a-pair".to_string(),
            only_scheduled: false,
            include_completed: true,
            endpoints: vec![
                GroupEndpoint {
                    provider: ProviderKind::Apple,
                    account: None,
                    list: "A".to_string(),
                },
                GroupEndpoint {
                    provider: ProviderKind::Apple,
                    account: None,
                    list: "B".to_string(),
                },
            ],
        };
        let mixed = SyncGroupConfig {
            id: "mixed".to_string(),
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
        };

        for policy in [DeletePolicy::GoogleToApple, DeletePolicy::AppleToGoogle] {
            assert!(is_same_kind_directional_delete_warning(&google_pair, policy).is_some());
            assert!(is_same_kind_directional_delete_warning(&apple_pair, policy).is_some());
            assert!(is_same_kind_directional_delete_warning(&mixed, policy).is_none());
        }
        for policy in [DeletePolicy::TwoWay, DeletePolicy::NoDelete] {
            assert!(is_same_kind_directional_delete_warning(&google_pair, policy).is_none());
            assert!(is_same_kind_directional_delete_warning(&apple_pair, policy).is_none());
            assert!(is_same_kind_directional_delete_warning(&mixed, policy).is_none());
        }
    }

    #[test]
    fn find_conflicting_group_and_format_endpoint_label() {
        let ep_google = GroupEndpoint {
            provider: ProviderKind::Google,
            account: Some("personal".to_string()),
            list: "My Tasks".to_string(),
        };
        let ep_apple = GroupEndpoint {
            provider: ProviderKind::Apple,
            account: None,
            list: "Personal".to_string(),
        };
        assert_eq!(
            format_endpoint_label(&ep_google),
            "google:personal [My Tasks]"
        );
        assert_eq!(format_endpoint_label(&ep_apple), "apple [Personal]");

        let mut config = AppConfig::empty();
        config
            .add_group(SyncGroupConfig {
                id: "personal".to_string(),
                only_scheduled: false,
                include_completed: true,
                endpoints: vec![ep_google.clone(), ep_apple],
            })
            .unwrap();

        assert_eq!(
            find_conflicting_group(&config, &ep_google, None).map(|g| g.id.as_str()),
            Some("personal")
        );
        assert!(find_conflicting_group(&config, &ep_google, Some("personal")).is_none());
    }

    #[test]
    fn load_or_init_empty_returns_empty_without_creating_missing_file() {
        let ws = TempWorkspace::new("load-or-init");
        let empty = load_or_init_empty(&ws.paths.config_path).unwrap();
        assert!(empty.groups.is_empty());
        assert!(!ws.paths.config_path.exists());

        empty.save_to_path(&ws.paths.config_path).unwrap();
        let loaded = load_or_init_empty(&ws.paths.config_path).unwrap();
        assert_eq!(loaded, empty);
    }

    #[test]
    fn init_workspace_uses_platform_default_token_store_and_imports_secret() {
        let ws = TempWorkspace::new("init-workspace");
        let bad_secret = ws.root.join("missing-secret.json");
        assert!(
            init_workspace(&ws.paths, "default", Some(&bad_secret), false, true).is_err(),
            "invalid secret should fail before creating config"
        );
        assert!(!ws.paths.config_path.exists());

        let outcome = init_workspace(&ws.paths, "default", None, false, true).unwrap();
        assert!(outcome.config_created);
        assert_eq!(outcome.config_path, ws.paths.config_path);
        assert_eq!(
            outcome.token_store_kind,
            platform::default_token_store_kind()
        );
        assert!(outcome.imported_client_id.is_none());
        assert!(ws.paths.data_dir.exists());
        assert!(ws.paths.log_dir.exists());

        let mut cfg = load_config(&ws.paths.config_path).unwrap();
        assert!(cfg.groups.is_empty());
        assert_eq!(
            cfg.security.token_store,
            platform::default_token_store_kind()
        );

        cfg.security.token_store = TokenStoreKind::File;
        cfg.save_to_path(&ws.paths.config_path).unwrap();

        let secret = write_secret_fixture(&ws.root, "init-secret", "init");
        let second = init_workspace(&ws.paths, "personal", Some(&secret), false, true).unwrap();
        assert!(!second.config_created);
        assert_eq!(second.token_store_kind, TokenStoreKind::File);
        assert_eq!(second.imported_client_id.as_deref(), Some("client-id-init"));
        let store = select_token_store(TokenStoreKind::File, &ws.paths.data_dir).unwrap();
        assert_eq!(
            store
                .load_client_credentials("personal")
                .unwrap()
                .unwrap()
                .client_id,
            "client-id-init"
        );
        assert!(!format!("{second:?}").contains("client-secret-init"));
    }

    #[test]
    fn add_update_logout_remove_google_account_lifecycle() {
        let ws = TempWorkspace::new("account-lifecycle");
        let mut config = AppConfig::empty();
        config.security.token_store = TokenStoreKind::File;
        config.save_to_path(&ws.paths.config_path).unwrap();

        let secret_shared = write_secret_fixture(&ws.root, "shared", "shared");
        let added_personal =
            add_google_account(&ws.paths, "personal", Some(&secret_shared), false, false).unwrap();
        assert_eq!(added_personal.account, "personal");
        let imported = added_personal.imported_secret.unwrap();
        assert_eq!(imported.slot, DEFAULT_GOOGLE_ACCOUNT);
        assert_eq!(imported.client_id, "client-id-shared");
        assert!(!format!("{imported:?}").contains("client-secret-shared"));

        let cfg = load_config(&ws.paths.config_path).unwrap();
        let store = select_token_store(TokenStoreKind::File, &ws.paths.data_dir).unwrap();
        assert_eq!(
            describe_client_credentials_status(&cfg, store.as_ref(), "personal").unwrap(),
            "present (fallback)"
        );
        assert_eq!(
            describe_client_credentials_status(&cfg, store.as_ref(), DEFAULT_GOOGLE_ACCOUNT)
                .unwrap(),
            "present (stored)"
        );

        let secret_work = write_secret_fixture(&ws.root, "work", "work");
        let added_work = add_google_account(&ws.paths, "work", None, false, false).unwrap();
        assert!(added_work.imported_secret.is_none());
        let updated =
            update_google_client_secret(&ws.paths, "work", &secret_work, true, false).unwrap();
        assert_eq!(updated.slot, "work");
        assert_eq!(updated.client_id, "client-id-work");
        assert!(!format!("{updated:?}").contains("client-secret-work"));

        let cfg = load_config(&ws.paths.config_path).unwrap();
        assert_eq!(
            describe_client_credentials_status(&cfg, store.as_ref(), "work").unwrap(),
            "present (stored)"
        );

        store
            .save_token("work", &sample_token("work-secret"))
            .unwrap();
        assert!(store.load_token("work").unwrap().is_some());
        logout_google_account(&ws.paths, "work").unwrap();
        assert!(store.load_token("work").unwrap().is_none());

        store
            .save_token("work", &sample_token("work-secret-2"))
            .unwrap();
        let removed = remove_google_account(&ws.paths, "work", true).unwrap();
        assert_eq!(
            removed,
            AccountRemovalOutcome {
                removed_token: true,
                removed_client_credentials: true,
                preserved_shared_default: true,
            }
        );
        assert!(
            store
                .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)
                .unwrap()
                .is_some()
        );
        assert!(store.load_client_credentials("work").unwrap().is_none());
        assert!(
            !load_config(&ws.paths.config_path)
                .unwrap()
                .providers
                .google
                .accounts
                .contains_key("work")
        );
    }

    #[test]
    fn update_sync_link_resets_full_sync_when_relaxing_filters() {
        let ws = TempWorkspace::new("update-link");
        let mut config = AppConfig::empty();
        config.security.token_store = TokenStoreKind::File;
        config.sync.delete_policy = DeletePolicy::GoogleToApple;
        config.save_to_path(&ws.paths.config_path).unwrap();

        let created = add_sync_link(
            &ws.paths,
            AddSyncLinkRequest {
                id: Some("shared".to_string()),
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
                only_scheduled: true,
                include_completed: false,
            },
        )
        .unwrap();
        assert_eq!(created.group.id, "shared");
        assert!(created.warning.is_some());
        assert!(!created.full_sync_reset);

        // Missing state.sqlite3 must stay uncreated when relaxing filters.
        let mut relaxed_no_db = created.group.clone();
        relaxed_no_db.only_scheduled = false;
        let outcome_no_db = update_sync_link(&ws.paths, relaxed_no_db).unwrap();
        assert!(!outcome_no_db.full_sync_reset);
        assert!(!ws.paths.state_db_path.exists());

        // Restore restrictive filters and populate state.sqlite3 watermark.
        let mut restrictive = outcome_no_db.group;
        restrictive.only_scheduled = true;
        restrictive.include_completed = false;
        update_sync_link(&ws.paths, restrictive.clone()).unwrap();

        let sync_time = Utc.with_ymd_and_hms(2026, 12, 26, 10, 0, 0).unwrap();
        let seed_state = |paths: &AppPaths| {
            let store = StateStore::open(&paths.state_db_path).unwrap();
            store
                .update_group_state(&GroupState {
                    id: "shared".to_string(),
                    last_full_sync_at: Some(sync_time),
                    last_incremental_sync_at: Some(sync_time),
                    last_successful_sync_at: Some(sync_time),
                    updated_at: sync_time,
                })
                .unwrap();
        };
        seed_state(&ws.paths);

        // Unchanged filters keep last_full_sync_at.
        let unchanged = update_sync_link(&ws.paths, restrictive.clone()).unwrap();
        assert!(!unchanged.full_sync_reset);
        let store = StateStore::open(&ws.paths.state_db_path).unwrap();
        assert_eq!(
            store
                .get_group_state("shared")
                .unwrap()
                .unwrap()
                .last_full_sync_at,
            Some(sync_time)
        );
        drop(store);

        // Relaxing only_scheduled: true -> false resets last_full_sync_at.
        let mut relax_scheduled = restrictive.clone();
        relax_scheduled.only_scheduled = false;
        let relaxed_1 = update_sync_link(&ws.paths, relax_scheduled.clone()).unwrap();
        assert!(relaxed_1.full_sync_reset);
        let store = StateStore::open(&ws.paths.state_db_path).unwrap();
        assert!(
            store
                .get_group_state("shared")
                .unwrap()
                .unwrap()
                .last_full_sync_at
                .is_none()
        );
        drop(store);

        // Tightening only_scheduled: false -> true does not reset last_full_sync_at.
        seed_state(&ws.paths);
        let tightened = update_sync_link(&ws.paths, restrictive.clone()).unwrap();
        assert!(!tightened.full_sync_reset);
        let store = StateStore::open(&ws.paths.state_db_path).unwrap();
        assert_eq!(
            store
                .get_group_state("shared")
                .unwrap()
                .unwrap()
                .last_full_sync_at,
            Some(sync_time)
        );
        drop(store);

        // Relaxing include_completed: false -> true resets last_full_sync_at.
        let mut relax_completed = restrictive;
        relax_completed.include_completed = true;
        let relaxed_2 = update_sync_link(&ws.paths, relax_completed).unwrap();
        assert!(relaxed_2.full_sync_reset);
        let store = StateStore::open(&ws.paths.state_db_path).unwrap();
        assert!(
            store
                .get_group_state("shared")
                .unwrap()
                .unwrap()
                .last_full_sync_at
                .is_none()
        );

        // Rejects conflicting endpoints from another link.
        let conflict_err = add_sync_link(
            &ws.paths,
            AddSyncLinkRequest {
                id: Some("dup".to_string()),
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
                only_scheduled: false,
                include_completed: true,
            },
        )
        .unwrap_err();
        assert!(conflict_err.to_string().contains("shared"));
    }

    #[test]
    fn remove_sync_link_deletes_local_state_and_handles_missing_db() {
        let ws = TempWorkspace::new("remove-link");
        let group = SyncGroupConfig {
            id: "p-link".to_string(),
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
        };
        file_config_with_group(group.clone())
            .save_to_path(&ws.paths.config_path)
            .unwrap();

        // Missing state.sqlite3 must stay uncreated.
        let outcome_no_db = remove_sync_link(&ws.paths, "p-link").unwrap();
        assert_eq!(outcome_no_db.removed_group.id, "p-link");
        assert!(!outcome_no_db.local_state_deleted);
        assert!(!ws.paths.state_db_path.exists());
        assert!(
            load_config(&ws.paths.config_path)
                .unwrap()
                .groups
                .is_empty()
        );

        // Existing state.sqlite3 deletes the local group row.
        file_config_with_group(group)
            .save_to_path(&ws.paths.config_path)
            .unwrap();
        let store = StateStore::open(&ws.paths.state_db_path).unwrap();
        store.ensure_group("p-link").unwrap();
        drop(store);

        let outcome_with_db = remove_sync_link(&ws.paths, "p-link").unwrap();
        assert_eq!(outcome_with_db.removed_group.id, "p-link");
        assert!(outcome_with_db.local_state_deleted);
        assert!(
            load_config(&ws.paths.config_path)
                .unwrap()
                .groups
                .is_empty()
        );
        let store = StateStore::open(&ws.paths.state_db_path).unwrap();
        assert!(store.get_group_state("p-link").unwrap().is_none());

        assert!(matches!(
            remove_sync_link(&ws.paths, "missing"),
            Err(TaskTwineError::NotFound(_))
        ));
    }

    #[test]
    fn save_settings_rejects_invalid_values_without_modifying_config() {
        let ws = TempWorkspace::new("save-settings");
        let mut initial = AppConfig::empty();
        initial.security.token_store = TokenStoreKind::File;
        initial.providers.apple.subtasks_sqlite = SubtasksSqliteMode::Required;
        initial.save_to_path(&ws.paths.config_path).unwrap();
        let original_bytes = fs::read(&ws.paths.config_path).unwrap();

        for invalid_ratio in [0.0, -0.25, 1.5, f64::NAN, f64::INFINITY] {
            let sync = SyncConfig {
                max_delete_ratio: invalid_ratio,
                ..SyncConfig::default()
            };
            let err = save_settings(
                &ws.paths,
                sync,
                SecurityConfig {
                    token_store: TokenStoreKind::File,
                },
                Some(AppleConfig {
                    subtasks_sqlite: SubtasksSqliteMode::Off,
                }),
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("max_delete_ratio"),
                "expected max_delete_ratio error for {invalid_ratio}, got {err}"
            );
            assert_eq!(
                fs::read(&ws.paths.config_path).unwrap(),
                original_bytes,
                "config.toml must remain unchanged after invalid ratio {invalid_ratio}"
            );
        }

        // Valid save with apple = None preserves providers.apple.
        let valid_sync = SyncConfig {
            poll_interval_secs: 90,
            full_sync_interval_hours: 12,
            debounce_ms: 800,
            conflict_policy: ConflictPolicy::AppleWins,
            delete_policy: DeletePolicy::NoDelete,
            max_deletes_per_cycle: 10,
            max_delete_ratio: 0.45,
            snooze_sync_mode: SnoozeSyncMode::LocalOnly,
        };
        let saved = save_settings(
            &ws.paths,
            valid_sync.clone(),
            SecurityConfig {
                token_store: TokenStoreKind::File,
            },
            None,
        )
        .unwrap();
        assert_eq!(saved.sync, valid_sync);
        assert_eq!(
            saved.providers.apple.subtasks_sqlite,
            SubtasksSqliteMode::Required
        );

        let reloaded = load_config(&ws.paths.config_path).unwrap();
        assert_eq!(reloaded.sync, valid_sync);
        assert_eq!(
            reloaded.providers.apple.subtasks_sqlite,
            SubtasksSqliteMode::Required
        );

        // Corrupt config.toml must not be overwritten.
        let corrupt = "not valid = [ toml";
        fs::write(&ws.paths.config_path, corrupt).unwrap();
        assert!(
            save_settings(
                &ws.paths,
                SyncConfig::default(),
                SecurityConfig {
                    token_store: TokenStoreKind::File,
                },
                Some(AppleConfig::default()),
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(&ws.paths.config_path).unwrap(), corrupt);
    }

    #[test]
    fn select_token_store_load_config_and_resolve_secret_input_path() {
        let ws = TempWorkspace::new("helpers");
        assert!(matches!(
            load_config(&ws.paths.config_path),
            Err(TaskTwineError::Config(_))
        ));

        let store = select_token_store(TokenStoreKind::File, &ws.paths.data_dir).unwrap();
        assert!(store.load_token("missing-account").unwrap().is_none());

        let existing = ws.root.join("actual.json");
        fs::write(&existing, "{}").unwrap();
        assert_eq!(resolve_secret_input_path(&existing), existing);
        assert_eq!(
            resolve_secret_input_path(Path::new("'/tmp/escaped\\ file.json'")),
            PathBuf::from("/tmp/escaped file.json")
        );
    }

    #[tokio::test]
    async fn authorize_google_account_emits_auth_url_and_times_out_cleanly() {
        let ws = TempWorkspace::new("oauth-url");
        let mut config = AppConfig::empty();
        config.security.token_store = TokenStoreKind::File;
        config.save_to_path(&ws.paths.config_path).unwrap();

        let store = select_token_store(TokenStoreKind::File, &ws.paths.data_dir).unwrap();
        store
            .save_client_credentials("personal", &sample_creds("oauth"))
            .unwrap();

        let (url_tx, url_rx) = tokio::sync::oneshot::channel::<String>();
        let paths = ws.paths.clone();
        let handle = tokio::spawn(async move {
            authorize_google_account(&paths, "personal", Duration::from_secs(30), move |url| {
                let _ = url_tx.send(url.to_string());
                Ok(())
            })
            .await
        });

        let auth_url = tokio::time::timeout(Duration::from_secs(5), url_rx)
            .await
            .expect("on_url should fire promptly")
            .expect("url channel should receive auth URL");
        assert!(auth_url.contains("code_challenge_method=S256"));
        assert!(auth_url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A"));
        assert!(!auth_url.contains("client-secret-oauth"));

        handle.abort();
        let join_err = handle.await.unwrap_err();
        assert!(join_err.is_cancelled());

        let timeout_err =
            authorize_google_account(&ws.paths, "personal", Duration::from_millis(50), |_| Ok(()))
                .await
                .unwrap_err();
        assert!(matches!(timeout_err, TaskTwineError::Auth(_)));
        assert!(!timeout_err.to_string().contains("client-secret-oauth"));
    }

    #[tokio::test]
    async fn list_containers_validate_inputs_without_network_or_prompts() {
        let ws = TempWorkspace::new("list-containers");
        assert!(list_google_containers(&ws.paths, "BadName").await.is_err());
        assert!(list_google_containers(&ws.paths, "personal").await.is_err());
        assert!(list_apple_containers(&ws.paths).await.is_err());
    }
}
