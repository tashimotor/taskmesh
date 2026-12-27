//! Application configuration schema, defaults, account validation, and path resolution.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use directories::BaseDirs;
use serde::{Deserialize, Serialize};

use crate::error::{Result, TaskTwineError};
use crate::provider::ProviderKind;

pub const DEFAULT_GOOGLE_ACCOUNT: &str = "default";
pub const DEFAULT_GOOGLE_ENDPOINT: &str = "https://tasksmcp.googleapis.com/mcp/v1";
pub const DEFAULT_GOOGLE_LIST: &str = "~default";
pub const DEFAULT_APPLE_LIST: &str = "Google Tasks";
pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 180;
pub const DEFAULT_FULL_SYNC_INTERVAL_HOURS: u64 = 6;
pub const DEFAULT_DEBOUNCE_MS: u64 = 1500;
pub const DEFAULT_MAX_DELETES_PER_CYCLE: usize = 20;
pub const DEFAULT_MAX_DELETE_RATIO: f64 = 0.30;

/// Root configuration loaded from `config.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub sync: SyncConfig,
    pub security: SecurityConfig,
    pub providers: ProvidersConfig,
    #[serde(default = "default_groups")]
    pub groups: Vec<SyncGroupConfig>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            sync: SyncConfig::default(),
            security: SecurityConfig::default(),
            providers: ProvidersConfig::default(),
            groups: default_groups(),
        }
    }
}

impl AppConfig {
    /// Creates an empty configuration with default settings and no sync groups.
    pub fn empty() -> Self {
        Self {
            groups: Vec::new(),
            ..Self::default()
        }
    }

    /// Parses a TOML configuration document and validates all constraints.
    pub fn parse_toml(input: &str) -> Result<Self> {
        let config: Self = toml::from_str(input)?;
        config.validate()?;
        Ok(config)
    }

    /// Reads, parses, and validates a configuration file from disk.
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path)?;
        Self::parse_toml(&content)
    }

    /// Validates and writes this configuration atomically to disk.
    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let serialized = toml::to_string_pretty(self)?;
        crate::auth::write_file_atomic(path, serialized.as_bytes(), false)
    }

    /// Returns sorted unique Google account names from configured profiles or group endpoints.
    pub fn configured_google_accounts(&self) -> Vec<String> {
        let mut accounts: BTreeSet<String> =
            self.providers.google.accounts.keys().cloned().collect();
        for group in &self.groups {
            for endpoint in &group.endpoints {
                if endpoint.provider == ProviderKind::Google {
                    accounts.insert(endpoint.account_name().to_string());
                }
            }
        }
        accounts.into_iter().collect()
    }

    /// Returns sorted unique Google account names referenced by sync group endpoints.
    pub fn active_google_accounts(&self, group_filter: Option<&str>) -> Result<Vec<String>> {
        let groups: Vec<&SyncGroupConfig> = match group_filter {
            Some(group_id) => {
                let group = self
                    .groups
                    .iter()
                    .find(|g| g.id == group_id)
                    .ok_or_else(|| TaskTwineError::NotFound(format!("sync group '{group_id}'")))?;
                vec![group]
            }
            None => self.groups.iter().collect(),
        };
        let mut accounts = BTreeSet::new();
        for group in groups {
            for endpoint in &group.endpoints {
                if endpoint.provider == ProviderKind::Google {
                    accounts.insert(endpoint.account_name().to_string());
                }
            }
        }
        Ok(accounts.into_iter().collect())
    }

    /// Reports whether any configured sync group includes an endpoint for `kind`.
    pub fn uses_provider(&self, kind: ProviderKind) -> bool {
        self.groups
            .iter()
            .any(|group| group.endpoints.iter().any(|ep| ep.provider == kind))
    }

    /// Returns the sorted unique Google account names referenced by profiles or group endpoints.
    pub fn google_accounts(&self) -> Vec<String> {
        self.configured_google_accounts()
    }

    /// Adds a new named Google account profile after validating its label and configuration.
    pub fn add_google_account(&mut self, label: &str, profile: GoogleAccountConfig) -> Result<()> {
        validate_account_name(label)?;
        if self.providers.google.accounts.contains_key(label) {
            return Err(TaskTwineError::Config(format!(
                "google account '{label}' already exists"
            )));
        }
        let mut next = self.clone();
        next.providers
            .google
            .accounts
            .insert(label.to_string(), profile);
        next.validate()?;
        *self = next;
        Ok(())
    }

    /// Removes a Google account profile when no sync group endpoint references it.
    pub fn remove_google_account(&mut self, label: &str) -> Result<()> {
        for group in &self.groups {
            if group
                .endpoints
                .iter()
                .any(|ep| ep.provider == ProviderKind::Google && ep.account_name() == label)
            {
                return Err(TaskTwineError::Config(format!(
                    "cannot remove google account '{label}': still referenced by sync group '{}'",
                    group.id
                )));
            }
        }
        let mut next = self.clone();
        if next.providers.google.accounts.remove(label).is_none() {
            return Err(TaskTwineError::NotFound(format!(
                "google account '{label}'"
            )));
        }
        next.validate()?;
        *self = next;
        Ok(())
    }

    /// Appends a sync group and commits the change only if the resulting configuration is valid.
    pub fn add_group(&mut self, group: SyncGroupConfig) -> Result<()> {
        let mut next = self.clone();
        next.groups.push(group);
        next.validate()?;
        *self = next;
        Ok(())
    }

    /// Replaces an existing sync group matched by `id` when the resulting configuration is valid.
    pub fn update_group(&mut self, group: SyncGroupConfig) -> Result<()> {
        let mut next = self.clone();
        let target = next
            .groups
            .iter_mut()
            .find(|existing| existing.id == group.id)
            .ok_or_else(|| TaskTwineError::NotFound(format!("sync group '{}'", group.id)))?;
        *target = group;
        next.validate()?;
        *self = next;
        Ok(())
    }

    /// Removes and returns a sync group matched by `group_id`.
    pub fn remove_group(&mut self, group_id: &str) -> Result<SyncGroupConfig> {
        let mut next = self.clone();
        let pos = next
            .groups
            .iter()
            .position(|group| group.id == group_id)
            .ok_or_else(|| TaskTwineError::NotFound(format!("sync group '{group_id}'")))?;
        let removed = next.groups.remove(pos);
        next.validate()?;
        *self = next;
        Ok(removed)
    }

    /// Builds a valid, unique lowercase ASCII group ID slug from `hint`.
    pub fn suggest_group_id(&self, hint: &str) -> String {
        let mut slug = String::new();
        for ch in hint.chars() {
            if ch.is_ascii_alphanumeric() {
                slug.push(ch.to_ascii_lowercase());
            } else if ch == '_' {
                slug.push('_');
            } else if !slug.ends_with('-') {
                slug.push('-');
            }
        }
        let mut base = slug.trim_matches('-').to_string();
        if base.len() > 56 {
            base.truncate(56);
            base = base.trim_end_matches('-').to_string();
        }
        if base.is_empty() {
            base = "link".to_string();
        }

        let existing: BTreeSet<&str> = self.groups.iter().map(|g| g.id.trim()).collect();
        if !existing.contains(base.as_str()) {
            return base;
        }
        for suffix in 2.. {
            let candidate = format!("{base}-{suffix}");
            if !existing.contains(candidate.as_str()) {
                return candidate;
            }
        }
        unreachable!()
    }

    /// Validates group uniqueness, endpoint counts, account names, list mappings, and safety limits.
    pub fn validate(&self) -> Result<()> {
        let ratio = self.sync.max_delete_ratio;
        if !ratio.is_finite() || ratio <= 0.0 || ratio > 1.0 {
            return Err(TaskTwineError::Config(format!(
                "sync.max_delete_ratio must be in (0.0, 1.0], got {ratio}"
            )));
        }

        if self.providers.google.endpoint.trim().is_empty() {
            return Err(TaskTwineError::Config(
                "providers.google.endpoint must not be empty".to_string(),
            ));
        }

        for (account, profile) in &self.providers.google.accounts {
            validate_account_name(account)?;
            if let Some(endpoint) = &profile.endpoint
                && endpoint.trim().is_empty()
            {
                return Err(TaskTwineError::Config(format!(
                    "providers.google.accounts.{account}.endpoint must not be empty"
                )));
            }
        }

        let mut seen_groups = BTreeSet::new();
        let mut seen_endpoints = BTreeSet::new();

        for group in &self.groups {
            let group_id = group.id.trim();
            if group_id.is_empty() {
                return Err(TaskTwineError::Config(
                    "group id must not be empty".to_string(),
                ));
            }
            if !seen_groups.insert(group_id) {
                return Err(TaskTwineError::Config(format!(
                    "duplicate group id '{group_id}'"
                )));
            }
            if group.endpoints.len() < 2 {
                return Err(TaskTwineError::Config(format!(
                    "group '{group_id}' must define at least 2 endpoints"
                )));
            }

            for endpoint in &group.endpoints {
                let list = endpoint.list.trim();
                if list.is_empty() {
                    return Err(TaskTwineError::Config(format!(
                        "group '{group_id}' has an endpoint with an empty list name"
                    )));
                }
                match endpoint.provider {
                    ProviderKind::Apple => {
                        if endpoint.account.is_some() {
                            return Err(TaskTwineError::Config(format!(
                                "group '{group_id}' sets 'account' on an apple endpoint, which is not supported"
                            )));
                        }
                    }
                    ProviderKind::Google => {
                        validate_account_name(endpoint.account_name())?;
                    }
                }
                let instance_id = endpoint.provider_instance_id();
                if !seen_endpoints.insert((instance_id.clone(), list.to_string())) {
                    return Err(TaskTwineError::Config(format!(
                        "duplicate endpoint mapping ({instance_id}, '{list}')"
                    )));
                }
            }
        }

        Ok(())
    }
}

/// Timing, conflict resolution, and deletion guard configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncConfig {
    pub poll_interval_secs: u64,
    pub full_sync_interval_hours: u64,
    pub debounce_ms: u64,
    pub conflict_policy: ConflictPolicy,
    pub delete_policy: DeletePolicy,
    pub max_deletes_per_cycle: usize,
    pub max_delete_ratio: f64,
    pub snooze_sync_mode: SnoozeSyncMode,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            poll_interval_secs: DEFAULT_POLL_INTERVAL_SECS,
            full_sync_interval_hours: DEFAULT_FULL_SYNC_INTERVAL_HOURS,
            debounce_ms: DEFAULT_DEBOUNCE_MS,
            conflict_policy: ConflictPolicy::default(),
            delete_policy: DeletePolicy::default(),
            max_deletes_per_cycle: DEFAULT_MAX_DELETES_PER_CYCLE,
            max_delete_ratio: DEFAULT_MAX_DELETE_RATIO,
            snooze_sync_mode: SnoozeSyncMode::default(),
        }
    }
}

/// Secret storage configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    pub token_store: TokenStoreKind,
}

/// Provider configuration container matching `[providers.google]` and `[providers.apple]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProvidersConfig {
    pub google: GoogleConfig,
    pub apple: AppleConfig,
}

/// Google Tasks provider defaults and named per-account overrides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GoogleConfig {
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret_path: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub accounts: BTreeMap<String, GoogleAccountConfig>,
}

impl Default for GoogleConfig {
    fn default() -> Self {
        Self {
            endpoint: DEFAULT_GOOGLE_ENDPOINT.to_string(),
            client_secret_path: None,
            accounts: BTreeMap::new(),
        }
    }
}

impl GoogleConfig {
    /// Resolves effective endpoint and client secret settings for a named Google account.
    pub fn effective_account(&self, account: &str) -> EffectiveGoogleAccount {
        let profile = self.accounts.get(account);
        EffectiveGoogleAccount {
            account: account.to_string(),
            endpoint: profile
                .and_then(|p| p.endpoint.clone())
                .unwrap_or_else(|| self.endpoint.clone()),
            client_secret_path: profile
                .and_then(|p| p.client_secret_path.clone())
                .or_else(|| self.client_secret_path.clone()),
        }
    }
}

/// Optional overrides for a single named Google account under `[providers.google.accounts.<name>]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GoogleAccountConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret_path: Option<String>,
}

/// Resolved Google account settings after inheriting global defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveGoogleAccount {
    pub account: String,
    pub endpoint: String,
    pub client_secret_path: Option<String>,
}

/// Apple Reminders provider configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppleConfig {
    pub subtasks_sqlite: SubtasksSqliteMode,
}

/// Synchronization group linking two or more provider endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncGroupConfig {
    pub id: String,
    #[serde(default)]
    pub only_scheduled: bool,
    #[serde(default = "default_true")]
    pub include_completed: bool,
    pub endpoints: Vec<GroupEndpoint>,
}

impl Default for SyncGroupConfig {
    fn default() -> Self {
        Self {
            id: "default".to_string(),
            only_scheduled: false,
            include_completed: true,
            endpoints: vec![
                GroupEndpoint {
                    provider: ProviderKind::Google,
                    account: None,
                    list: DEFAULT_GOOGLE_LIST.to_string(),
                },
                GroupEndpoint {
                    provider: ProviderKind::Apple,
                    account: None,
                    list: DEFAULT_APPLE_LIST.to_string(),
                },
            ],
        }
    }
}

/// One provider list bound into a [`SyncGroupConfig`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupEndpoint {
    pub provider: ProviderKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub list: String,
}

impl GroupEndpoint {
    /// Returns the explicit account name, or `"default"` for Google endpoints without one.
    pub fn account_name(&self) -> &str {
        match self.provider {
            ProviderKind::Google => self.account.as_deref().unwrap_or(DEFAULT_GOOGLE_ACCOUNT),
            ProviderKind::Apple => self.account.as_deref().unwrap_or(""),
        }
    }

    /// Returns the stable provider instance identifier (`google:<account>` or `apple`).
    pub fn provider_instance_id(&self) -> String {
        match self.provider {
            ProviderKind::Google => format!("google:{}", self.account_name()),
            ProviderKind::Apple => "apple".to_string(),
        }
    }
}

/// Conflict resolution strategy when both sides change between sync cycles.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    #[default]
    NewestWins,
    GoogleWins,
    AppleWins,
}

/// Deletion propagation policy between endpoints.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeletePolicy {
    #[default]
    TwoWay,
    NoDelete,
    GoogleToApple,
    AppleToGoogle,
}

/// Credential storage backend selection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenStoreKind {
    #[default]
    Keychain,
    File,
}

/// Strategy for reading Apple Reminders subtask hierarchy from local SQLite when EventKit omits it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtasksSqliteMode {
    #[default]
    Auto,
    Off,
    Required,
}

/// Policy for propagating reminder snooze time changes back to Google Tasks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnoozeSyncMode {
    #[default]
    Reschedule,
    LocalOnly,
}

/// Validates that a Google account profile name matches lowercase ASCII `[a-z0-9_-]{1,64}`.
pub fn validate_account_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if valid {
        Ok(())
    } else {
        Err(TaskTwineError::Config(format!(
            "invalid account name '{name}': must match ASCII [a-z0-9_-]{{1,64}}"
        )))
    }
}

/// Resolves the configuration file path using explicit overrides and directory inputs.
///
/// Precedence:
/// 1. `cli_override`
/// 2. `env_override`
/// 3. `<home_dir>/.config/tasktwine/config.toml` when that file exists
/// 4. `<app_support_dir>/tasktwine/config.toml`
pub fn resolve_config_path(
    cli_override: Option<&Path>,
    env_override: Option<&Path>,
    home_dir: Option<&Path>,
    app_support_dir: Option<&Path>,
) -> PathBuf {
    if let Some(path) = cli_override.filter(|p| !p.as_os_str().is_empty()) {
        return path.to_path_buf();
    }
    if let Some(path) = env_override.filter(|p| !p.as_os_str().is_empty()) {
        return path.to_path_buf();
    }
    if let Some(home) = home_dir {
        let xdg_candidate = home.join(".config").join("tasktwine").join("config.toml");
        if xdg_candidate.exists() {
            return xdg_candidate;
        }
    }
    if let Some(app_support) = app_support_dir {
        return app_support.join("tasktwine").join("config.toml");
    }
    if let Some(home) = home_dir {
        return home.join(".config").join("tasktwine").join("config.toml");
    }
    PathBuf::from("config.toml")
}

/// Resolves the configuration path using the `TASKTWINE_CONFIG` environment variable and OS directories.
pub fn default_config_path(cli_override: Option<&Path>) -> PathBuf {
    let env_override = std::env::var_os("TASKTWINE_CONFIG")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let base_dirs = BaseDirs::new();
    resolve_config_path(
        cli_override,
        env_override.as_deref(),
        base_dirs.as_ref().map(BaseDirs::home_dir),
        base_dirs.as_ref().map(BaseDirs::config_dir),
    )
}

fn default_true() -> bool {
    true
}

fn default_groups() -> Vec<SyncGroupConfig> {
    vec![SyncGroupConfig::default()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("tasktwine-cfg-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn empty_toml_uses_expected_defaults() {
        let cfg = AppConfig::parse_toml("").unwrap();
        assert_eq!(cfg.sync.poll_interval_secs, 180);
        assert_eq!(cfg.sync.full_sync_interval_hours, 6);
        assert_eq!(cfg.sync.debounce_ms, 1500);
        assert_eq!(cfg.sync.conflict_policy, ConflictPolicy::NewestWins);
        assert_eq!(cfg.sync.delete_policy, DeletePolicy::TwoWay);
        assert_eq!(cfg.sync.max_deletes_per_cycle, 20);
        assert!((cfg.sync.max_delete_ratio - 0.30).abs() < f64::EPSILON);
        assert_eq!(cfg.sync.snooze_sync_mode, SnoozeSyncMode::Reschedule);
        assert_eq!(cfg.security.token_store, TokenStoreKind::Keychain);
        assert_eq!(cfg.providers.google.endpoint, DEFAULT_GOOGLE_ENDPOINT);
        assert_eq!(
            cfg.providers.apple.subtasks_sqlite,
            SubtasksSqliteMode::Auto
        );
        assert_eq!(cfg.groups.len(), 1);
        assert_eq!(cfg.groups[0].id, "default");
        assert!(!cfg.groups[0].only_scheduled);
        assert!(cfg.groups[0].include_completed);
        assert_eq!(cfg.groups[0].endpoints[0].list, "~default");
        assert_eq!(cfg.groups[0].endpoints[0].account_name(), "default");
        assert_eq!(
            cfg.groups[0].endpoints[0].provider_instance_id(),
            "google:default"
        );
        assert_eq!(cfg.groups[0].endpoints[1].list, "Google Tasks");
        assert_eq!(cfg.groups[0].endpoints[1].provider_instance_id(), "apple");
        assert_eq!(cfg.google_accounts(), vec!["default".to_string()]);
    }

    #[test]
    fn multi_account_config_parses_and_merges_overrides() {
        let raw = r#"
[sync]
snooze_sync_mode = "local_only"
max_delete_ratio = 0.5

[security]
token_store = "file"

[providers.google]
endpoint = "https://default.example/mcp"
client_secret_path = "/secrets/default.json"

[providers.google.accounts.work]
endpoint = "https://work.example/mcp"

[providers.google.accounts.extra]
client_secret_path = "/secrets/extra.json"

[providers.apple]
subtasks_sqlite = "required"

[[groups]]
id = "personal"
only_scheduled = true
include_completed = false
endpoints = [
    { provider = "google", list = "~default" },
    { provider = "apple", list = "Personal" },
]

[[groups]]
id = "work"
endpoints = [
    { provider = "google", account = "work", list = "Work" },
    { provider = "apple", list = "Work" },
]
"#;
        let cfg = AppConfig::parse_toml(raw).unwrap();
        assert_eq!(cfg.sync.snooze_sync_mode, SnoozeSyncMode::LocalOnly);
        assert_eq!(cfg.security.token_store, TokenStoreKind::File);
        assert_eq!(
            cfg.providers.apple.subtasks_sqlite,
            SubtasksSqliteMode::Required
        );
        assert_eq!(
            cfg.google_accounts(),
            vec![
                "default".to_string(),
                "extra".to_string(),
                "work".to_string()
            ]
        );

        let work = cfg.providers.google.effective_account("work");
        assert_eq!(work.account, "work");
        assert_eq!(work.endpoint, "https://work.example/mcp");
        assert_eq!(
            work.client_secret_path.as_deref(),
            Some("/secrets/default.json")
        );

        let extra = cfg.providers.google.effective_account("extra");
        assert_eq!(extra.endpoint, "https://default.example/mcp");
        assert_eq!(
            extra.client_secret_path.as_deref(),
            Some("/secrets/extra.json")
        );

        assert_eq!(cfg.groups[1].endpoints[0].account_name(), "work");
        assert_eq!(
            cfg.groups[1].endpoints[0].provider_instance_id(),
            "google:work"
        );
    }

    #[test]
    fn google_accounts_empty_when_no_google_entries_exist() {
        let cfg = AppConfig {
            groups: vec![SyncGroupConfig {
                id: "apple-only".to_string(),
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
            }],
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.google_accounts(), Vec::<String>::new());
    }

    #[test]
    fn validate_account_name_enforces_ascii_charset_and_length() {
        assert!(validate_account_name("default").is_ok());
        assert!(validate_account_name("work_acct-01").is_ok());
        assert!(validate_account_name(&"a".repeat(64)).is_ok());

        for bad in [
            "",
            "Work",
            "Work_Acct-01",
            "../etc",
            "a/b",
            "work account",
            "acct.name",
            "аккаунт",
            &"a".repeat(65),
        ] {
            assert!(
                validate_account_name(bad).is_err(),
                "expected error for account name '{bad}'"
            );
        }
    }

    #[test]
    fn validate_rejects_invalid_configurations() {
        // Duplicate group ID
        let dup_group = AppConfig {
            groups: vec![
                SyncGroupConfig {
                    id: "dup".to_string(),
                    only_scheduled: false,
                    include_completed: true,
                    endpoints: vec![
                        GroupEndpoint {
                            provider: ProviderKind::Google,
                            account: None,
                            list: "A".to_string(),
                        },
                        GroupEndpoint {
                            provider: ProviderKind::Apple,
                            account: None,
                            list: "A".to_string(),
                        },
                    ],
                },
                SyncGroupConfig {
                    id: "dup".to_string(),
                    only_scheduled: false,
                    include_completed: true,
                    endpoints: vec![
                        GroupEndpoint {
                            provider: ProviderKind::Google,
                            account: None,
                            list: "B".to_string(),
                        },
                        GroupEndpoint {
                            provider: ProviderKind::Apple,
                            account: None,
                            list: "B".to_string(),
                        },
                    ],
                },
            ],
            ..Default::default()
        };
        assert!(dup_group.validate().is_err());

        // Fewer than 2 endpoints
        let one_ep = AppConfig {
            groups: vec![SyncGroupConfig {
                id: "solo".to_string(),
                only_scheduled: false,
                include_completed: true,
                endpoints: vec![GroupEndpoint {
                    provider: ProviderKind::Google,
                    account: None,
                    list: "~default".to_string(),
                }],
            }],
            ..Default::default()
        };
        assert!(one_ep.validate().is_err());

        // Account set on Apple endpoint
        let apple_acct = AppConfig {
            groups: vec![SyncGroupConfig {
                id: "bad-apple".to_string(),
                only_scheduled: false,
                include_completed: true,
                endpoints: vec![
                    GroupEndpoint {
                        provider: ProviderKind::Google,
                        account: None,
                        list: "~default".to_string(),
                    },
                    GroupEndpoint {
                        provider: ProviderKind::Apple,
                        account: Some("work".to_string()),
                        list: "Google Tasks".to_string(),
                    },
                ],
            }],
            ..Default::default()
        };
        assert!(apple_acct.validate().is_err());

        // Duplicate (provider_instance_id, list) across groups
        let dup_list = AppConfig {
            groups: vec![
                SyncGroupConfig {
                    id: "g1".to_string(),
                    only_scheduled: false,
                    include_completed: true,
                    endpoints: vec![
                        GroupEndpoint {
                            provider: ProviderKind::Google,
                            account: Some("work".to_string()),
                            list: "Shared".to_string(),
                        },
                        GroupEndpoint {
                            provider: ProviderKind::Apple,
                            account: None,
                            list: "List1".to_string(),
                        },
                    ],
                },
                SyncGroupConfig {
                    id: "g2".to_string(),
                    only_scheduled: false,
                    include_completed: true,
                    endpoints: vec![
                        GroupEndpoint {
                            provider: ProviderKind::Google,
                            account: Some("work".to_string()),
                            list: "Shared".to_string(),
                        },
                        GroupEndpoint {
                            provider: ProviderKind::Apple,
                            account: None,
                            list: "List2".to_string(),
                        },
                    ],
                },
            ],
            ..Default::default()
        };
        assert!(dup_list.validate().is_err());

        // Same list name on different Google accounts is allowed
        let distinct_accounts = AppConfig {
            groups: vec![
                SyncGroupConfig {
                    id: "g1".to_string(),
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
                    id: "g2".to_string(),
                    only_scheduled: false,
                    include_completed: true,
                    endpoints: vec![
                        GroupEndpoint {
                            provider: ProviderKind::Google,
                            account: Some("work".to_string()),
                            list: "~default".to_string(),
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
        assert!(distinct_accounts.validate().is_ok());

        // Invalid account in providers.google.accounts
        let mut bad_profile = AppConfig::default();
        bad_profile
            .providers
            .google
            .accounts
            .insert("bad/name".to_string(), GoogleAccountConfig::default());
        assert!(bad_profile.validate().is_err());

        // Empty list name
        let mut empty_list = AppConfig::default();
        empty_list.groups[0].endpoints[1].list = "   ".to_string();
        assert!(empty_list.validate().is_err());

        // Out-of-range max_delete_ratio
        for bad_ratio in [0.0, -0.1, 1.01, f64::NAN, f64::INFINITY] {
            let mut cfg = AppConfig::default();
            cfg.sync.max_delete_ratio = bad_ratio;
            assert!(
                cfg.validate().is_err(),
                "expected error for max_delete_ratio={bad_ratio}"
            );
        }
    }

    #[test]
    fn resolve_config_path_follows_precedence() {
        let dir = TempDir::new();
        let home = dir.0.join("home");
        let app_support = dir.0.join("app_support");
        let cli = dir.0.join("cli.toml");
        let env = dir.0.join("env.toml");
        let dot_config = home.join(".config").join("tasktwine").join("config.toml");
        let expected_app_support = app_support.join("tasktwine").join("config.toml");

        assert_eq!(
            resolve_config_path(Some(&cli), Some(&env), Some(&home), Some(&app_support)),
            cli
        );
        assert_eq!(
            resolve_config_path(None, Some(&env), Some(&home), Some(&app_support)),
            env
        );
        // Falls back to app_support when ~/.config/tasktwine/config.toml does not exist.
        assert_eq!(
            resolve_config_path(None, None, Some(&home), Some(&app_support)),
            expected_app_support
        );

        fs::create_dir_all(dot_config.parent().unwrap()).unwrap();
        fs::write(&dot_config, "").unwrap();
        assert_eq!(
            resolve_config_path(None, None, Some(&home), Some(&app_support)),
            dot_config
        );
    }

    #[test]
    fn save_and_load_config_round_trip() {
        let dir = TempDir::new();
        let path = dir.0.join("nested").join("config.toml");
        let cfg = AppConfig::default();
        cfg.save_to_path(&path).unwrap();
        let loaded = AppConfig::load_from_path(&path).unwrap();
        assert_eq!(loaded, cfg);
    }

    #[test]
    fn empty_config_round_trips_without_default_groups() {
        let cfg = AppConfig::empty();
        assert!(cfg.groups.is_empty());
        assert!(cfg.configured_google_accounts().is_empty());
        assert!(cfg.google_accounts().is_empty());
        assert!(!cfg.uses_provider(ProviderKind::Google));
        assert!(!cfg.uses_provider(ProviderKind::Apple));

        let serialized = toml::to_string_pretty(&cfg).unwrap();
        let reparsed = AppConfig::parse_toml(&serialized).unwrap();
        assert!(reparsed.groups.is_empty());
        assert_eq!(reparsed, cfg);
    }

    #[test]
    fn account_queries_distinguish_configured_and_active_and_apple_only() {
        let apple_only = AppConfig {
            groups: vec![SyncGroupConfig {
                id: "apple-only".to_string(),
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
            }],
            ..AppConfig::empty()
        };
        assert!(apple_only.configured_google_accounts().is_empty());
        assert_eq!(
            apple_only.active_google_accounts(None).unwrap(),
            Vec::<String>::new()
        );
        assert!(!apple_only.uses_provider(ProviderKind::Google));
        assert!(apple_only.uses_provider(ProviderKind::Apple));

        let mut mixed = AppConfig::empty();
        mixed
            .add_google_account("extra", GoogleAccountConfig::default())
            .unwrap();
        mixed
            .add_group(SyncGroupConfig {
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
            })
            .unwrap();

        assert_eq!(
            mixed.configured_google_accounts(),
            vec!["extra".to_string(), "personal".to_string()]
        );
        assert_eq!(
            mixed.active_google_accounts(None).unwrap(),
            vec!["personal".to_string()]
        );
        assert_eq!(
            mixed.active_google_accounts(Some("personal")).unwrap(),
            vec!["personal".to_string()]
        );
        assert!(matches!(
            mixed.active_google_accounts(Some("missing")),
            Err(TaskTwineError::NotFound(_))
        ));
    }

    #[test]
    fn config_mutations_validate_and_suggest_unique_slugs() {
        let mut cfg = AppConfig::empty();

        assert!(matches!(
            cfg.add_google_account("Bad Name", GoogleAccountConfig::default()),
            Err(TaskTwineError::Config(_))
        ));
        assert!(cfg.providers.google.accounts.is_empty());

        cfg.add_google_account("personal", GoogleAccountConfig::default())
            .unwrap();
        assert!(matches!(
            cfg.add_google_account("personal", GoogleAccountConfig::default()),
            Err(TaskTwineError::Config(_))
        ));

        let group_a = SyncGroupConfig {
            id: "work".to_string(),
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
                    list: "Work".to_string(),
                },
            ],
        };
        cfg.add_group(group_a.clone()).unwrap();

        // Removing a referenced account fails and leaves config intact.
        assert!(matches!(
            cfg.remove_google_account("personal"),
            Err(TaskTwineError::Config(_))
        ));
        assert!(cfg.providers.google.accounts.contains_key("personal"));

        // Invalid add_group / update_group / remove_group leave cfg unchanged.
        let snapshot = cfg.clone();
        let dup_id_group = SyncGroupConfig {
            id: "work".to_string(),
            only_scheduled: false,
            include_completed: true,
            endpoints: vec![
                GroupEndpoint {
                    provider: ProviderKind::Google,
                    account: Some("other".to_string()),
                    list: "Other".to_string(),
                },
                GroupEndpoint {
                    provider: ProviderKind::Apple,
                    account: None,
                    list: "Other".to_string(),
                },
            ],
        };
        assert!(cfg.add_group(dup_id_group).is_err());
        assert_eq!(cfg, snapshot);

        let one_endpoint_group = SyncGroupConfig {
            id: "solo".to_string(),
            only_scheduled: false,
            include_completed: true,
            endpoints: vec![GroupEndpoint {
                provider: ProviderKind::Apple,
                account: None,
                list: "Solo".to_string(),
            }],
        };
        assert!(cfg.add_group(one_endpoint_group).is_err());
        assert_eq!(cfg, snapshot);

        let dup_mapping_group = SyncGroupConfig {
            id: "work-dup".to_string(),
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
                    list: "Work 2".to_string(),
                },
            ],
        };
        assert!(cfg.add_group(dup_mapping_group).is_err());
        assert_eq!(cfg, snapshot);

        let invalid_update = SyncGroupConfig {
            id: "work".to_string(),
            only_scheduled: true,
            include_completed: false,
            endpoints: vec![GroupEndpoint {
                provider: ProviderKind::Apple,
                account: None,
                list: "OnlyOne".to_string(),
            }],
        };
        assert!(cfg.update_group(invalid_update).is_err());
        assert_eq!(cfg, snapshot);

        assert!(matches!(
            cfg.update_group(SyncGroupConfig {
                id: "missing".to_string(),
                ..group_a.clone()
            }),
            Err(TaskTwineError::NotFound(_))
        ));
        assert_eq!(cfg, snapshot);

        assert!(matches!(
            cfg.remove_group("missing"),
            Err(TaskTwineError::NotFound(_))
        ));
        assert_eq!(cfg, snapshot);

        // Slug suggestion and disambiguation.
        assert_eq!(cfg.suggest_group_id("Личное Work!"), "work-2");
        cfg.add_group(SyncGroupConfig {
            id: "work-2".to_string(),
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
                    list: "Work 2".to_string(),
                },
            ],
        })
        .unwrap();
        assert_eq!(cfg.suggest_group_id("Личное Work!"), "work-3");
        assert_eq!(cfg.suggest_group_id("Личное"), "link");
        let long_slug = cfg.suggest_group_id(&"A".repeat(80));
        assert_eq!(long_slug.len(), 56);
        assert!(validate_account_name(&long_slug).is_ok());

        // Removing the group unblocks account deletion.
        let removed = cfg.remove_group("work").unwrap();
        assert_eq!(removed.id, "work");
        cfg.remove_google_account("personal").unwrap();
        assert!(!cfg.providers.google.accounts.contains_key("personal"));
        assert!(matches!(
            cfg.remove_google_account("personal"),
            Err(TaskTwineError::NotFound(_))
        ));
    }
}
