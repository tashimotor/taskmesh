//! Local dashboard snapshot collection, live refresh, and plain-text rendering.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use tasktwine_core::auth::{FileTokenStore, TokenStore};
use tasktwine_core::config::{
    AppConfig, DeletePolicy, GroupEndpoint, SubtasksSqliteMode, SyncConfig, SyncGroupConfig,
    TokenStoreKind,
};
use tasktwine_core::error::Result;
use tasktwine_core::provider::ProviderKind;
use tasktwine_core::store::{StateStore, SyncRunRecord};
use tasktwine_provider_google::resolve_client_credentials;

use crate::paths::AppPaths;
use crate::platform::{
    self, PlatformCapabilities, RemindersAccessState, ServiceStatusInfo, SubtasksProbeState,
};

/// Maximum number of recent sync runs loaded for CLI `status` snapshots.
pub const STATUS_RECENT_RUNS_LIMIT: usize = 5;

/// Maximum number of recent sync runs loaded for the GUI sync history view.
pub const GUI_RECENT_RUNS_LIMIT: usize = 50;

/// Runtime status of the platform background service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceSnapshot {
    Status {
        label: String,
        installed: bool,
        loaded: bool,
    },
    Unavailable,
    Error(String),
}

/// Local credential and token status for one configured Google account profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleAccountSnapshot {
    pub account: String,
    pub has_client_credentials: bool,
    pub has_token: bool,
    pub token_expired_without_refresh: bool,
    pub error: Option<String>,
}

/// Local authorization and subtask SQLite probe status for Apple Reminders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppleAccountSnapshot {
    pub used_by_groups: bool,
    pub reminders_auth: RemindersAccessState,
    pub subtasks_probe: Option<SubtasksProbeState>,
}

/// Display metadata and last sync watermark for one configured sync group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSnapshot {
    pub id: String,
    pub endpoints: Vec<String>,
    pub only_scheduled: bool,
    pub include_completed: bool,
    pub last_successful_sync_at: Option<DateTime<Utc>>,
    pub warning: Option<String>,
}

/// Strictly local snapshot of configuration, auth, sync state, and background service health.
#[derive(Debug, Clone)]
pub struct DashboardSnapshot {
    pub now: DateTime<Utc>,
    pub config_path: PathBuf,
    pub config_exists: bool,
    pub config_error: Option<String>,
    pub state_db_path: PathBuf,
    pub state_db_exists: bool,
    pub state_db_error: Option<String>,
    pub schema_version: Option<i64>,
    pub sync_config: Option<SyncConfig>,
    pub token_store_kind: Option<TokenStoreKind>,
    pub subtasks_sqlite_mode: Option<SubtasksSqliteMode>,
    pub latest_blocked_run: Option<SyncRunRecord>,
    pub capabilities: PlatformCapabilities,
    pub service: ServiceSnapshot,
    pub last_run: Option<SyncRunRecord>,
    pub recent_runs: Vec<SyncRunRecord>,
    pub google_accounts: Vec<GoogleAccountSnapshot>,
    pub apple: AppleAccountSnapshot,
    pub links: Vec<LinkSnapshot>,
}

type TokenStoreFactory<'a> = dyn Fn(TokenStoreKind, &Path) -> Result<Arc<dyn TokenStore>> + 'a;

struct SnapshotDeps<'a> {
    token_store: &'a TokenStoreFactory<'a>,
    subtasks_probe: &'a dyn Fn() -> SubtasksProbeState,
    reminders_access: &'a dyn Fn() -> RemindersAccessState,
    service_status: &'a dyn Fn(Option<&Path>) -> Result<ServiceStatusInfo>,
}

/// Collects local TaskTwine status with the default CLI recent-runs limit.
pub fn collect_snapshot(paths: &AppPaths, explicit_config: Option<&Path>) -> DashboardSnapshot {
    collect_snapshot_with_runs_limit(paths, explicit_config, STATUS_RECENT_RUNS_LIMIT)
}

/// Collects local TaskTwine status without network calls, permission prompts, or DB creation.
pub fn collect_snapshot_with_runs_limit(
    paths: &AppPaths,
    explicit_config: Option<&Path>,
    runs_limit: usize,
) -> DashboardSnapshot {
    let deps = SnapshotDeps {
        token_store: &select_token_store,
        subtasks_probe: &|| platform::probe_subtasks_state(None),
        reminders_access: &platform::reminders_access_state,
        service_status: &platform::service_status,
    };
    build_snapshot(paths, explicit_config, runs_limit, None, &deps)
}

/// Refreshes config, read-only state DB, service status, and non-prompting Reminders access state.
///
/// Preserves cached token-store statuses and subtask probe results from `previous` without
/// invoking the token store or probing local Reminders SQLite stores.
pub fn refresh_live_state(
    paths: &AppPaths,
    explicit_config: Option<&Path>,
    previous: &DashboardSnapshot,
    runs_limit: usize,
) -> DashboardSnapshot {
    let deps = SnapshotDeps {
        token_store: &select_token_store,
        subtasks_probe: &|| platform::probe_subtasks_state(None),
        reminders_access: &platform::reminders_access_state,
        service_status: &platform::service_status,
    };
    build_snapshot(paths, explicit_config, runs_limit, Some(previous), &deps)
}

fn select_token_store(kind: TokenStoreKind, data_dir: &Path) -> Result<Arc<dyn TokenStore>> {
    match kind {
        TokenStoreKind::Keychain => platform::create_system_token_store(),
        TokenStoreKind::File => Ok(Arc::new(FileTokenStore::new(data_dir.join("secrets")))),
    }
}

fn build_snapshot(
    paths: &AppPaths,
    explicit_config: Option<&Path>,
    runs_limit: usize,
    previous: Option<&DashboardSnapshot>,
    deps: &SnapshotDeps<'_>,
) -> DashboardSnapshot {
    let now = Utc::now();
    let capabilities = platform::capabilities();
    let config_exists = paths.config_path.exists();
    let mut config_error = None;
    let mut loaded_config = None;

    if config_exists {
        match AppConfig::load_from_path(&paths.config_path) {
            Ok(config) => loaded_config = Some(config),
            Err(err) => config_error = Some(err.to_string()),
        }
    }

    let state_db_exists = paths.state_db_path.exists();
    let mut state_db_error = None;
    let mut schema_version = None;
    let mut recent_runs = Vec::new();
    let mut group_sync_times: BTreeMap<String, Option<DateTime<Utc>>> = BTreeMap::new();

    if state_db_exists {
        match StateStore::open_read_only(&paths.state_db_path) {
            Ok(store) => {
                match store.schema_version() {
                    Ok(version) => schema_version = Some(version),
                    Err(err) => state_db_error = Some(err.to_string()),
                }
                match store.list_recent_sync_runs(runs_limit) {
                    Ok(runs) => recent_runs = runs,
                    Err(err) => {
                        if state_db_error.is_none() {
                            state_db_error = Some(err.to_string());
                        }
                    }
                }
                match store.list_group_states() {
                    Ok(states) => {
                        for state in states {
                            group_sync_times.insert(state.id, state.last_successful_sync_at);
                        }
                    }
                    Err(err) => {
                        if state_db_error.is_none() {
                            state_db_error = Some(err.to_string());
                        }
                    }
                }
            }
            Err(err) => state_db_error = Some(err.to_string()),
        }
    }

    let last_run = recent_runs.first().cloned();
    let latest_blocked_run = compute_latest_blocked_run(&recent_runs);
    let mut google_accounts = Vec::new();
    let mut links = Vec::new();
    let mut apple_used = false;
    let mut sync_config = None;
    let mut token_store_kind = None;
    let mut subtasks_sqlite_mode = None;

    if let Some(config) = &loaded_config {
        sync_config = Some(config.sync.clone());
        token_store_kind = Some(config.security.token_store);
        subtasks_sqlite_mode = Some(config.providers.apple.subtasks_sqlite);
        apple_used = config.uses_provider(ProviderKind::Apple);
        let configured_accounts = config.configured_google_accounts();
        if !configured_accounts.is_empty() {
            google_accounts = match previous {
                Some(prev) => cached_google_accounts(&configured_accounts, &prev.google_accounts),
                None => probe_google_accounts(now, config, paths, &configured_accounts, deps),
            };
        }

        for group in &config.groups {
            let endpoints = group.endpoints.iter().map(format_endpoint_label).collect();
            let last_successful_sync_at = group_sync_times.get(&group.id).copied().flatten();
            let warning = is_same_kind_directional_delete_warning(group, config.sync.delete_policy);
            links.push(LinkSnapshot {
                id: group.id.clone(),
                endpoints,
                only_scheduled: group.only_scheduled,
                include_completed: group.include_completed,
                last_successful_sync_at,
                warning,
            });
        }
    }

    let reminders_auth = (deps.reminders_access)();
    let subtasks_probe = match previous {
        Some(prev) => {
            if apple_used {
                prev.apple.subtasks_probe.clone()
            } else {
                None
            }
        }
        None => {
            if apple_used && capabilities.supports_apple_reminders {
                Some((deps.subtasks_probe)())
            } else {
                None
            }
        }
    };

    let service = map_service_status((deps.service_status)(explicit_config));

    DashboardSnapshot {
        now,
        config_path: paths.config_path.clone(),
        config_exists,
        config_error,
        state_db_path: paths.state_db_path.clone(),
        state_db_exists,
        state_db_error,
        schema_version,
        sync_config,
        token_store_kind,
        subtasks_sqlite_mode,
        latest_blocked_run,
        capabilities,
        service,
        last_run,
        recent_runs,
        google_accounts,
        apple: AppleAccountSnapshot {
            used_by_groups: apple_used,
            reminders_auth,
            subtasks_probe,
        },
        links,
    }
}

fn cached_google_accounts(
    configured_accounts: &[String],
    previous_accounts: &[GoogleAccountSnapshot],
) -> Vec<GoogleAccountSnapshot> {
    configured_accounts
        .iter()
        .map(|account| {
            previous_accounts
                .iter()
                .find(|entry| entry.account == *account)
                .cloned()
                .unwrap_or_else(|| GoogleAccountSnapshot {
                    account: account.clone(),
                    has_client_credentials: false,
                    has_token: false,
                    token_expired_without_refresh: false,
                    error: None,
                })
        })
        .collect()
}

fn probe_google_accounts(
    now: DateTime<Utc>,
    config: &AppConfig,
    paths: &AppPaths,
    configured_accounts: &[String],
    deps: &SnapshotDeps<'_>,
) -> Vec<GoogleAccountSnapshot> {
    match (deps.token_store)(config.security.token_store, &paths.data_dir) {
        Ok(token_store) => configured_accounts
            .iter()
            .map(|account| {
                let effective = config.providers.google.effective_account(account);
                let has_client_credentials =
                    resolve_client_credentials(account, token_store.as_ref(), &effective, |key| {
                        std::env::var(key).ok()
                    })
                    .is_ok();
                let (has_token, token_expired_without_refresh, error) =
                    match token_store.load_token(account) {
                        Ok(Some(token)) => {
                            let expired_no_refresh = token.expires_at.is_some_and(|exp| exp <= now)
                                && token.refresh_token.is_none();
                            (true, expired_no_refresh, None)
                        }
                        Ok(None) => (false, false, None),
                        Err(err) => (false, false, Some(err.to_string())),
                    };
                GoogleAccountSnapshot {
                    account: account.clone(),
                    has_client_credentials,
                    has_token,
                    token_expired_without_refresh,
                    error,
                }
            })
            .collect(),
        Err(err) => {
            let message = err.to_string();
            configured_accounts
                .iter()
                .map(|account| GoogleAccountSnapshot {
                    account: account.clone(),
                    has_client_credentials: false,
                    has_token: false,
                    token_expired_without_refresh: false,
                    error: Some(message.clone()),
                })
                .collect()
        }
    }
}

fn compute_latest_blocked_run(recent_runs: &[SyncRunRecord]) -> Option<SyncRunRecord> {
    for run in recent_runs {
        if run.dry_run {
            continue;
        }
        if run.deletes_blocked {
            return Some(run.clone());
        }
        if run.success {
            return None;
        }
    }
    None
}

fn map_service_status(result: Result<ServiceStatusInfo>) -> ServiceSnapshot {
    match result {
        Ok(status) if status.available => ServiceSnapshot::Status {
            label: status.label,
            installed: status.installed,
            loaded: status.loaded,
        },
        Ok(_) => ServiceSnapshot::Unavailable,
        Err(err) => ServiceSnapshot::Error(err.to_string()),
    }
}

fn format_endpoint_label(ep: &GroupEndpoint) -> String {
    format!("{} [{}]", ep.provider_instance_id(), ep.list)
}

fn is_same_kind_directional_delete_warning(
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

/// Formats a compact human-readable age relative to `now`.
pub fn format_relative_time(now: DateTime<Utc>, then: DateTime<Utc>) -> String {
    let secs = now.signed_duration_since(then).num_seconds();
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}

/// Returns `true` when Apple Reminders should appear in account listings.
pub fn should_show_apple_account(
    used_by_groups: bool,
    reminders_auth: RemindersAccessState,
) -> bool {
    used_by_groups || reminders_auth == RemindersAccessState::FullAccess
}

/// Renders a scrollback-friendly plain-text status dashboard from `snapshot`.
pub fn format_dashboard(snapshot: &DashboardSnapshot) -> String {
    let mut out = String::new();

    let service_label = format_service_status(&snapshot.service);
    let last_sync_label = format_last_run_summary(snapshot.now, snapshot.last_run.as_ref());
    let _ = writeln!(
        out,
        "TaskTwine  service: {service_label}  last sync: {last_sync_label}"
    );

    if let Some(err) = &snapshot.config_error {
        let _ = writeln!(out, "Config error: {err}");
    }
    if let Some(err) = &snapshot.state_db_error {
        let _ = writeln!(out, "State DB error: {err}");
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "Accounts:");

    let mut account_rows: Vec<(String, String)> = snapshot
        .google_accounts
        .iter()
        .map(|acct| {
            (
                format!("google:{}", acct.account),
                format_google_status(acct),
            )
        })
        .collect();
    if should_show_apple_account(snapshot.apple.used_by_groups, snapshot.apple.reminders_auth) {
        account_rows.push((
            "apple:reminders".to_string(),
            format_apple_status(&snapshot.apple),
        ));
    }

    if account_rows.is_empty() {
        let _ = writeln!(out, "  (none configured)");
    } else {
        let label_width = account_rows
            .iter()
            .map(|(label, _)| label.len())
            .max()
            .unwrap_or(0);
        for (label, status) in account_rows {
            let _ = writeln!(out, "  {label:<label_width$}  {status}");
        }
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "Sync links:");

    if snapshot.links.is_empty() {
        let _ = writeln!(out, "  (none configured)");
    } else {
        let id_width = snapshot
            .links
            .iter()
            .map(|link| link.id.len() + 2)
            .max()
            .unwrap_or(0);
        for link in &snapshot.links {
            let tag = format!("[{}]", link.id);
            let endpoints = link.endpoints.join(" <-> ");
            let flags = format_link_flags(link.only_scheduled, link.include_completed);
            let sync_age = link
                .last_successful_sync_at
                .map(|ts| format_relative_time(snapshot.now, ts))
                .unwrap_or_else(|| "never".to_string());
            let _ = writeln!(
                out,
                "  {tag:<id_width$}  {endpoints}{flags}  last sync: {sync_age}"
            );
            if let Some(warning) = &link.warning {
                let _ = writeln!(out, "    warning: {warning}");
            }
        }
    }

    out
}

fn format_service_status(service: &ServiceSnapshot) -> String {
    match service {
        ServiceSnapshot::Status {
            installed: true,
            loaded: true,
            ..
        } => "running".to_string(),
        ServiceSnapshot::Status {
            installed: false,
            loaded: true,
            ..
        } => "loaded".to_string(),
        ServiceSnapshot::Status {
            installed: true,
            loaded: false,
            ..
        } => "stopped".to_string(),
        ServiceSnapshot::Status {
            installed: false,
            loaded: false,
            ..
        } => "not installed".to_string(),
        ServiceSnapshot::Unavailable => "unavailable".to_string(),
        ServiceSnapshot::Error(err) => format!("error ({err})"),
    }
}

fn format_last_run_summary(now: DateTime<Utc>, last_run: Option<&SyncRunRecord>) -> String {
    let Some(run) = last_run else {
        return "never".to_string();
    };
    let age = format_relative_time(now, run.finished_at);
    let outcome = if run.success { "ok" } else { "failed" };
    if run.dry_run {
        format!("{age} (dry-run, {outcome})")
    } else {
        format!("{age} ({outcome})")
    }
}

fn format_google_status(acct: &GoogleAccountSnapshot) -> String {
    if let Some(err) = &acct.error {
        return format!("error ({err})");
    }
    match (
        acct.has_client_credentials,
        acct.has_token,
        acct.token_expired_without_refresh,
    ) {
        (true, true, false) => "authorized".to_string(),
        (true, true, true) => "token expired (no refresh token)".to_string(),
        (false, true, false) => "missing client credentials".to_string(),
        (false, true, true) => "token expired, missing client credentials".to_string(),
        (true, false, _) => "missing token".to_string(),
        (false, false, _) => "missing client credentials and token".to_string(),
    }
}

fn format_apple_status(apple: &AppleAccountSnapshot) -> String {
    let auth = match apple.reminders_auth {
        RemindersAccessState::FullAccess => "full access".to_string(),
        RemindersAccessState::Denied => "denied".to_string(),
        RemindersAccessState::Restricted => "restricted".to_string(),
        RemindersAccessState::WriteOnly => "write-only".to_string(),
        RemindersAccessState::NotDetermined => "not determined".to_string(),
        RemindersAccessState::Unknown(code) => format!("unknown ({code})"),
        RemindersAccessState::Unsupported => "unsupported".to_string(),
    };
    match &apple.subtasks_probe {
        Some(SubtasksProbeState::Available { readable_dbs }) => {
            format!("{auth}, subtasks ok ({readable_dbs} db)")
        }
        Some(SubtasksProbeState::PermissionDenied { .. }) => {
            format!("{auth}, subtasks permission denied (Full Disk Access)")
        }
        Some(SubtasksProbeState::Unavailable { .. }) => {
            format!("{auth}, subtasks unavailable")
        }
        Some(SubtasksProbeState::Unsupported) => {
            format!("{auth}, subtasks unsupported")
        }
        None => auth,
    }
}

fn format_link_flags(only_scheduled: bool, include_completed: bool) -> &'static str {
    match (only_scheduled, include_completed) {
        (true, false) => "  (only scheduled, no completed)",
        (true, true) => "  (only scheduled)",
        (false, false) => "  (no completed)",
        (false, true) => "",
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use chrono::{Duration as ChronoDuration, TimeZone, Utc};
    use tasktwine_core::auth::{FileTokenStore, OAuthClientCredentials, OAuthToken, TokenStore};
    use tasktwine_core::config::{
        AppConfig, GroupEndpoint, SubtasksSqliteMode, SyncConfig, SyncGroupConfig, TokenStoreKind,
    };
    use tasktwine_core::error::Result;
    use tasktwine_core::model::TriggerKind;
    use tasktwine_core::provider::ProviderKind;
    use tasktwine_core::store::{GroupState, SCHEMA_VERSION, StateStore, SyncRunRecord};

    use super::*;
    use crate::paths::AppPaths;
    use crate::platform::{self, RemindersAccessState, ServiceStatusInfo, SubtasksProbeState};

    struct PanicTokenStore;

    impl TokenStore for PanicTokenStore {
        fn load_token(&self, _account: &str) -> Result<Option<OAuthToken>> {
            panic!("TokenStore::load_token must not be called during refresh_live_state");
        }

        fn save_token(&self, _account: &str, _token: &OAuthToken) -> Result<()> {
            panic!("TokenStore::save_token must not be called during refresh_live_state");
        }

        fn delete_token(&self, _account: &str) -> Result<()> {
            panic!("TokenStore::delete_token must not be called during refresh_live_state");
        }

        fn load_client_credentials(
            &self,
            _account: &str,
        ) -> Result<Option<OAuthClientCredentials>> {
            panic!(
                "TokenStore::load_client_credentials must not be called during refresh_live_state"
            );
        }

        fn save_client_credentials(
            &self,
            _account: &str,
            _creds: &OAuthClientCredentials,
        ) -> Result<()> {
            panic!(
                "TokenStore::save_client_credentials must not be called during refresh_live_state"
            );
        }

        fn delete_client_credentials(&self, _account: &str) -> Result<()> {
            panic!(
                "TokenStore::delete_client_credentials must not be called during refresh_live_state"
            );
        }
    }

    struct TempPaths(AppPaths);

    impl TempPaths {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tasktwine-dashboard-{label}-{}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&dir).unwrap();
            let data_dir = dir.join("data");
            let sync_lock_path = data_dir.join("sync.lock");
            Self(AppPaths {
                config_path: dir.join("config.toml"),
                state_db_path: data_dir.join("state.sqlite3"),
                log_dir: dir.join("logs"),
                data_dir,
                sync_lock_path,
            })
        }
    }

    impl Drop for TempPaths {
        fn drop(&mut self) {
            if let Some(root) = self.0.config_path.parent() {
                let _ = fs::remove_dir_all(root);
            }
        }
    }

    fn base_snapshot(now: DateTime<Utc>) -> DashboardSnapshot {
        DashboardSnapshot {
            now,
            config_path: PathBuf::from("/tmp/config.toml"),
            config_exists: true,
            config_error: None,
            state_db_path: PathBuf::from("/tmp/state.sqlite3"),
            state_db_exists: false,
            state_db_error: None,
            schema_version: None,
            sync_config: Some(SyncConfig::default()),
            token_store_kind: Some(TokenStoreKind::File),
            subtasks_sqlite_mode: Some(SubtasksSqliteMode::Auto),
            latest_blocked_run: None,
            capabilities: platform::capabilities(),
            service: ServiceSnapshot::Status {
                label: "io.github.tashimotor.tasktwine".to_string(),
                installed: false,
                loaded: false,
            },
            last_run: None,
            recent_runs: Vec::new(),
            google_accounts: Vec::new(),
            apple: AppleAccountSnapshot {
                used_by_groups: false,
                reminders_auth: RemindersAccessState::NotDetermined,
                subtasks_probe: None,
            },
            links: Vec::new(),
        }
    }

    fn sync_run(
        started_at: DateTime<Utc>,
        dry_run: bool,
        success: bool,
        deletes_blocked: bool,
        warning: Option<&str>,
    ) -> SyncRunRecord {
        SyncRunRecord {
            id: None,
            trigger: TriggerKind::Poll,
            started_at,
            finished_at: started_at + ChronoDuration::seconds(5),
            dry_run,
            success,
            created: 0,
            updated: 0,
            completed: 0,
            reopened: 0,
            deleted: 0,
            conflicts: 0,
            skipped: 0,
            deletes_blocked,
            elicitation_blocked: false,
            warnings: warning.map(|w| vec![w.to_string()]).unwrap_or_default(),
            error_message: None,
        }
    }

    #[test]
    fn format_relative_time_formats_seconds_minutes_hours_and_days() {
        let now = Utc.with_ymd_and_hms(2026, 12, 25, 12, 0, 0).unwrap();
        assert_eq!(format_relative_time(now, now), "just now");
        assert_eq!(
            format_relative_time(now, now - ChronoDuration::seconds(45)),
            "just now"
        );
        assert_eq!(
            format_relative_time(now, now - ChronoDuration::minutes(5)),
            "5m ago"
        );
        assert_eq!(
            format_relative_time(now, now - ChronoDuration::hours(2)),
            "2h ago"
        );
        assert_eq!(
            format_relative_time(now, now - ChronoDuration::days(3)),
            "3d ago"
        );
    }

    #[test]
    fn format_dashboard_displays_service_accounts_and_links() {
        let now = Utc.with_ymd_and_hms(2026, 12, 25, 12, 0, 0).unwrap();
        let last_run = SyncRunRecord {
            id: Some(1),
            trigger: TriggerKind::Poll,
            started_at: now - ChronoDuration::minutes(6),
            finished_at: now - ChronoDuration::minutes(5),
            dry_run: false,
            success: true,
            created: 1,
            updated: 2,
            completed: 0,
            reopened: 0,
            deleted: 0,
            conflicts: 0,
            skipped: 0,
            deletes_blocked: false,
            elicitation_blocked: false,
            warnings: Vec::new(),
            error_message: None,
        };

        let mut snapshot = base_snapshot(now);
        snapshot.state_db_exists = true;
        snapshot.schema_version = Some(SCHEMA_VERSION);
        snapshot.service = ServiceSnapshot::Status {
            label: "io.github.tashimotor.tasktwine".to_string(),
            installed: true,
            loaded: true,
        };
        snapshot.last_run = Some(last_run.clone());
        snapshot.recent_runs = vec![last_run];
        snapshot.google_accounts = vec![
            GoogleAccountSnapshot {
                account: "personal".to_string(),
                has_client_credentials: true,
                has_token: true,
                token_expired_without_refresh: false,
                error: None,
            },
            GoogleAccountSnapshot {
                account: "work".to_string(),
                has_client_credentials: true,
                has_token: false,
                token_expired_without_refresh: false,
                error: None,
            },
        ];
        snapshot.apple = AppleAccountSnapshot {
            used_by_groups: true,
            reminders_auth: RemindersAccessState::FullAccess,
            subtasks_probe: Some(SubtasksProbeState::PermissionDenied {
                path: "/tmp/Stores".into(),
                detail: "operation not permitted".to_string(),
            }),
        };
        snapshot.links = vec![
            LinkSnapshot {
                id: "personal".to_string(),
                endpoints: vec![
                    "google:personal [~default]".to_string(),
                    "apple [Personal]".to_string(),
                ],
                only_scheduled: false,
                include_completed: true,
                last_successful_sync_at: Some(now - ChronoDuration::minutes(5)),
                warning: None,
            },
            LinkSnapshot {
                id: "work".to_string(),
                endpoints: vec!["google:work [Work]".to_string(), "apple [Work]".to_string()],
                only_scheduled: true,
                include_completed: false,
                last_successful_sync_at: None,
                warning: None,
            },
            LinkSnapshot {
                id: "shared".to_string(),
                endpoints: vec![
                    "google:personal [Shared]".to_string(),
                    "google:work [Shared]".to_string(),
                ],
                only_scheduled: false,
                include_completed: true,
                last_successful_sync_at: Some(now - ChronoDuration::hours(2)),
                warning: None,
            },
        ];

        let rendered = format_dashboard(&snapshot);
        assert!(rendered.contains("TaskTwine"));
        assert!(rendered.contains("service: running"));
        assert!(rendered.contains("last sync: 5m ago (ok)"));
        assert!(rendered.contains("Accounts:"));
        assert!(rendered.contains("google:personal"));
        assert!(rendered.contains("authorized"));
        assert!(rendered.contains("google:work"));
        assert!(rendered.contains("missing token"));
        assert!(rendered.contains("apple:reminders"));
        assert!(rendered.contains("full access"));
        assert!(rendered.contains("permission denied"));
        assert!(rendered.contains("Sync links:"));
        assert!(rendered.contains("[personal]"));
        assert!(rendered.contains("google:personal [~default] <-> apple [Personal]"));
        assert!(rendered.contains("last sync: 5m ago"));
        assert!(rendered.contains("[work]"));
        assert!(rendered.contains("google:work [Work] <-> apple [Work]"));
        assert!(rendered.contains("last sync: never"));
        assert!(rendered.contains("[shared]"));
        assert!(rendered.contains("google:personal [Shared] <-> google:work [Shared]"));
        assert!(rendered.contains("last sync: 2h ago"));
    }

    #[test]
    fn format_dashboard_handles_empty_config_cleanly() {
        let now = Utc.with_ymd_and_hms(2026, 12, 25, 12, 0, 0).unwrap();
        let config = AppConfig::empty();
        assert!(config.configured_google_accounts().is_empty());
        assert!(config.groups.is_empty());

        let snapshot = base_snapshot(now);
        let rendered = format_dashboard(&snapshot);
        assert!(rendered.contains("service: not installed"));
        assert!(rendered.contains("last sync: never"));
        assert!(rendered.contains("Accounts:\n  (none configured)"));
        assert!(rendered.contains("Sync links:\n  (none configured)"));
    }

    #[test]
    fn format_dashboard_shows_apple_when_full_access_granted_without_links() {
        let now = Utc.with_ymd_and_hms(2026, 12, 25, 12, 0, 0).unwrap();
        let mut snapshot = base_snapshot(now);
        snapshot.apple = AppleAccountSnapshot {
            used_by_groups: false,
            reminders_auth: RemindersAccessState::FullAccess,
            subtasks_probe: None,
        };

        let rendered = format_dashboard(&snapshot);
        assert!(rendered.contains("apple:reminders  full access"));
        assert!(rendered.contains("Sync links:\n  (none configured)"));
    }

    #[test]
    fn format_dashboard_hides_apple_for_google_only_config() {
        let now = Utc.with_ymd_and_hms(2026, 12, 25, 12, 0, 0).unwrap();
        for reminders_auth in [
            RemindersAccessState::NotDetermined,
            RemindersAccessState::Unknown(0),
            RemindersAccessState::Unsupported,
        ] {
            let mut snapshot = base_snapshot(now);
            snapshot.google_accounts = vec![GoogleAccountSnapshot {
                account: "personal".to_string(),
                has_client_credentials: true,
                has_token: true,
                token_expired_without_refresh: false,
                error: None,
            }];
            snapshot.apple = AppleAccountSnapshot {
                used_by_groups: false,
                reminders_auth,
                subtasks_probe: None,
            };
            snapshot.links = vec![LinkSnapshot {
                id: "shared".to_string(),
                endpoints: vec![
                    "google:personal [~default]".to_string(),
                    "google:work [~default]".to_string(),
                ],
                only_scheduled: false,
                include_completed: true,
                last_successful_sync_at: None,
                warning: None,
            }];

            let rendered = format_dashboard(&snapshot);
            assert!(rendered.contains("google:personal"));
            assert!(!rendered.contains("apple:reminders"));
            assert!(rendered.contains("[shared]"));
        }
    }

    #[test]
    fn collect_snapshot_does_not_create_missing_state_db() {
        let temp = TempPaths::new("no-state-db");
        let paths = &temp.0;
        let config = AppConfig::empty();
        config.save_to_path(&paths.config_path).unwrap();
        assert!(!paths.state_db_path.exists());

        let snapshot = collect_snapshot(paths, None);
        assert!(snapshot.config_exists);
        assert!(snapshot.config_error.is_none());
        assert!(!snapshot.state_db_exists);
        assert!(snapshot.schema_version.is_none());
        assert!(!paths.state_db_path.exists());
        assert!(snapshot.google_accounts.is_empty());
        assert!(snapshot.links.is_empty());
        assert!(!snapshot.apple.used_by_groups);
        assert!(snapshot.apple.subtasks_probe.is_none());
        assert!(snapshot.latest_blocked_run.is_none());
        assert_eq!(snapshot.sync_config, Some(config.sync));
        assert_eq!(snapshot.token_store_kind, Some(config.security.token_store));
        assert_eq!(
            snapshot.subtasks_sqlite_mode,
            Some(config.providers.apple.subtasks_sqlite)
        );
        assert_eq!(snapshot.capabilities, platform::capabilities());

        let rendered = format_dashboard(&snapshot);
        let expect_apple =
            should_show_apple_account(snapshot.apple.used_by_groups, snapshot.apple.reminders_auth);
        assert_eq!(rendered.contains("apple:reminders"), expect_apple);
        if !expect_apple {
            assert!(rendered.contains("Accounts:\n  (none configured)"));
        }
    }

    #[test]
    fn collect_snapshot_captures_invalid_config_error() {
        let temp = TempPaths::new("invalid-config");
        let paths = &temp.0;
        fs::write(&paths.config_path, "not valid = [ toml").unwrap();

        let snapshot = collect_snapshot(paths, None);
        assert!(snapshot.config_exists);
        assert!(snapshot.config_error.is_some());
        assert!(snapshot.sync_config.is_none());
        assert!(snapshot.token_store_kind.is_none());
        assert!(snapshot.subtasks_sqlite_mode.is_none());
        assert!(!snapshot.state_db_exists);
        assert!(!paths.state_db_path.exists());
        assert!(snapshot.links.is_empty());

        let rendered = format_dashboard(&snapshot);
        assert!(rendered.contains("Config error:"));
    }

    #[test]
    fn collect_snapshot_reads_file_store_and_existing_state_db() {
        let temp = TempPaths::new("existing-state-db");
        let paths = &temp.0;
        let mut config = AppConfig::empty();
        config.security.token_store = TokenStoreKind::File;
        config
            .add_group(SyncGroupConfig {
                id: "shared".to_string(),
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
                        list: "Work".to_string(),
                    },
                ],
            })
            .unwrap();
        config.save_to_path(&paths.config_path).unwrap();

        let token_store = FileTokenStore::new(paths.data_dir.join("secrets"));
        token_store
            .save_client_credentials(
                "personal",
                &OAuthClientCredentials {
                    client_id: "test-client-id".to_string(),
                    client_secret: "test-client-secret".to_string(),
                    auth_uri: None,
                    token_uri: None,
                    redirect_uris: Vec::new(),
                },
            )
            .unwrap();
        token_store
            .save_token(
                "personal",
                &OAuthToken {
                    access_token: "test-access-token".to_string(),
                    refresh_token: Some("test-refresh-token".to_string()),
                    token_type: Some("Bearer".to_string()),
                    scope: None,
                    expires_at: None,
                },
            )
            .unwrap();

        let sync_time = Utc.with_ymd_and_hms(2026, 12, 25, 11, 55, 0).unwrap();
        let store = StateStore::open(&paths.state_db_path).unwrap();
        store
            .update_group_state(&GroupState {
                id: "shared".to_string(),
                last_full_sync_at: Some(sync_time),
                last_incremental_sync_at: None,
                last_successful_sync_at: Some(sync_time),
                updated_at: sync_time,
            })
            .unwrap();
        store
            .record_sync_run(&SyncRunRecord {
                id: None,
                trigger: TriggerKind::Manual,
                started_at: sync_time - ChronoDuration::seconds(10),
                finished_at: sync_time,
                dry_run: false,
                success: true,
                created: 1,
                updated: 0,
                completed: 0,
                reopened: 0,
                deleted: 0,
                conflicts: 0,
                skipped: 0,
                deletes_blocked: false,
                elicitation_blocked: false,
                warnings: Vec::new(),
                error_message: None,
            })
            .unwrap();
        drop(store);

        let snapshot = collect_snapshot(paths, None);
        assert!(snapshot.state_db_exists);
        assert!(snapshot.state_db_error.is_none());
        assert_eq!(snapshot.schema_version, Some(SCHEMA_VERSION));
        assert_eq!(snapshot.recent_runs.len(), 1);
        assert!(snapshot.last_run.is_some());
        assert_eq!(snapshot.google_accounts.len(), 2);

        let personal = snapshot
            .google_accounts
            .iter()
            .find(|a| a.account == "personal")
            .unwrap();
        assert!(personal.has_client_credentials);
        assert!(personal.has_token);
        assert!(personal.error.is_none());

        let work = snapshot
            .google_accounts
            .iter()
            .find(|a| a.account == "work")
            .unwrap();
        assert!(!work.has_token);

        assert_eq!(snapshot.links.len(), 1);
        assert_eq!(snapshot.links[0].last_successful_sync_at, Some(sync_time));
        assert!(!snapshot.apple.used_by_groups);
        assert!(snapshot.apple.subtasks_probe.is_none());

        let rendered = format_dashboard(&snapshot);
        let expect_apple =
            should_show_apple_account(snapshot.apple.used_by_groups, snapshot.apple.reminders_auth);
        assert!(!rendered.contains("test-access-token"));
        assert!(!rendered.contains("test-refresh-token"));
        assert!(!rendered.contains("test-client-secret"));
        assert_eq!(rendered.contains("apple:reminders"), expect_apple);
        assert!(rendered.contains("google:personal"));
        assert!(rendered.contains("authorized"));
        assert!(rendered.contains("[shared]"));
    }

    #[test]
    fn collect_snapshot_with_runs_limit_respects_gui_limit_and_metadata() {
        assert_eq!(STATUS_RECENT_RUNS_LIMIT, 5);
        assert_eq!(GUI_RECENT_RUNS_LIMIT, 50);

        let temp = TempPaths::new("gui-limit");
        let paths = &temp.0;
        let mut config = AppConfig::empty();
        config.security.token_store = TokenStoreKind::File;
        config.sync.poll_interval_secs = 240;
        config.providers.apple.subtasks_sqlite = SubtasksSqliteMode::Off;
        config.save_to_path(&paths.config_path).unwrap();

        let base_time = Utc.with_ymd_and_hms(2026, 12, 25, 10, 0, 0).unwrap();
        let store = StateStore::open(&paths.state_db_path).unwrap();
        for i in 0..60_i64 {
            store
                .record_sync_run(&sync_run(
                    base_time + ChronoDuration::seconds(i * 10),
                    false,
                    true,
                    false,
                    None,
                ))
                .unwrap();
        }
        drop(store);

        let cli_snapshot = collect_snapshot(paths, None);
        assert_eq!(cli_snapshot.recent_runs.len(), STATUS_RECENT_RUNS_LIMIT);

        let gui_snapshot = collect_snapshot_with_runs_limit(paths, None, GUI_RECENT_RUNS_LIMIT);
        assert_eq!(gui_snapshot.recent_runs.len(), GUI_RECENT_RUNS_LIMIT);
        assert_eq!(gui_snapshot.schema_version, Some(SCHEMA_VERSION));
        assert_eq!(
            gui_snapshot
                .sync_config
                .as_ref()
                .map(|c| c.poll_interval_secs),
            Some(240)
        );
        assert_eq!(gui_snapshot.token_store_kind, Some(TokenStoreKind::File));
        assert_eq!(
            gui_snapshot.subtasks_sqlite_mode,
            Some(SubtasksSqliteMode::Off)
        );
        assert_eq!(gui_snapshot.capabilities, platform::capabilities());
    }

    #[test]
    fn refresh_live_state_skips_token_store_and_does_not_create_missing_state_db() {
        let temp = TempPaths::new("refresh-live");
        let paths = &temp.0;
        let mut config = AppConfig::empty();
        config.security.token_store = TokenStoreKind::File;
        config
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
        config.save_to_path(&paths.config_path).unwrap();
        assert!(!paths.state_db_path.exists());

        let cached_probe = SubtasksProbeState::Available { readable_dbs: 3 };
        let mut previous = base_snapshot(Utc::now());
        previous.google_accounts = vec![GoogleAccountSnapshot {
            account: "personal".to_string(),
            has_client_credentials: true,
            has_token: true,
            token_expired_without_refresh: false,
            error: None,
        }];
        previous.apple = AppleAccountSnapshot {
            used_by_groups: true,
            reminders_auth: RemindersAccessState::NotDetermined,
            subtasks_probe: Some(cached_probe.clone()),
        };

        let panic_deps = SnapshotDeps {
            token_store: &|_kind: TokenStoreKind, _data_dir: &Path| {
                Ok(Arc::new(PanicTokenStore) as Arc<dyn TokenStore>)
            },
            subtasks_probe: &|| {
                panic!("probe_subtasks_state must not be called during refresh_live_state");
            },
            reminders_access: &|| RemindersAccessState::FullAccess,
            service_status: &|_explicit_config: Option<&Path>| {
                Ok(ServiceStatusInfo {
                    available: true,
                    label: "io.github.tashimotor.tasktwine".to_string(),
                    installed: true,
                    loaded: true,
                    service_file_path: None,
                    program_path: None,
                    detail: None,
                })
            },
        };

        // Missing state DB stays absent while config, service status, and reminders access refresh.
        let refreshed_no_db = build_snapshot(
            paths,
            None,
            GUI_RECENT_RUNS_LIMIT,
            Some(&previous),
            &panic_deps,
        );
        assert!(!refreshed_no_db.state_db_exists);
        assert!(!paths.state_db_path.exists());
        assert!(refreshed_no_db.schema_version.is_none());
        assert!(refreshed_no_db.latest_blocked_run.is_none());
        assert_eq!(refreshed_no_db.google_accounts, previous.google_accounts);
        assert_eq!(
            refreshed_no_db.apple.reminders_auth,
            RemindersAccessState::FullAccess
        );
        assert_eq!(
            refreshed_no_db.apple.subtasks_probe,
            Some(cached_probe.clone())
        );
        assert_eq!(
            refreshed_no_db.service,
            ServiceSnapshot::Status {
                label: "io.github.tashimotor.tasktwine".to_string(),
                installed: true,
                loaded: true,
            }
        );

        // Public entry point also leaves missing state DB uncreated.
        let refreshed_public = refresh_live_state(paths, None, &previous, GUI_RECENT_RUNS_LIMIT);
        assert!(!paths.state_db_path.exists());
        assert_eq!(refreshed_public.google_accounts, previous.google_accounts);
        assert_eq!(
            refreshed_public.apple.subtasks_probe,
            Some(cached_probe.clone())
        );

        // Update config (add a second Google account), create state DB with a blocked run.
        config
            .add_group(SyncGroupConfig {
                id: "work".to_string(),
                only_scheduled: true,
                include_completed: false,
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
            })
            .unwrap();
        config.save_to_path(&paths.config_path).unwrap();

        let t0 = Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap();
        let store = StateStore::open(&paths.state_db_path).unwrap();
        store
            .update_group_state(&GroupState {
                id: "personal".to_string(),
                last_full_sync_at: Some(t0),
                last_incremental_sync_at: None,
                last_successful_sync_at: Some(t0),
                updated_at: t0,
            })
            .unwrap();
        store
            .record_sync_run(&sync_run(
                t0,
                false,
                true,
                true,
                Some("mass delete blocked on personal"),
            ))
            .unwrap();
        // A dry-run or failed non-blocked run must not clear latest_blocked_run.
        store
            .record_sync_run(&sync_run(
                t0 + ChronoDuration::seconds(20),
                true,
                true,
                false,
                None,
            ))
            .unwrap();
        store
            .record_sync_run(&sync_run(
                t0 + ChronoDuration::seconds(40),
                false,
                false,
                false,
                None,
            ))
            .unwrap();
        drop(store);

        let refreshed_blocked = build_snapshot(
            paths,
            None,
            GUI_RECENT_RUNS_LIMIT,
            Some(&refreshed_no_db),
            &panic_deps,
        );
        assert!(refreshed_blocked.state_db_exists);
        assert_eq!(refreshed_blocked.schema_version, Some(SCHEMA_VERSION));
        assert_eq!(refreshed_blocked.links.len(), 2);
        assert_eq!(refreshed_blocked.links[0].last_successful_sync_at, Some(t0));
        assert!(refreshed_blocked.links[1].only_scheduled);
        assert!(!refreshed_blocked.links[1].include_completed);
        let blocked = refreshed_blocked
            .latest_blocked_run
            .as_ref()
            .expect("expected latest_blocked_run to be populated");
        assert!(blocked.deletes_blocked);
        assert_eq!(
            blocked.warnings,
            vec!["mass delete blocked on personal".to_string()]
        );
        let cached_personal = refreshed_blocked
            .google_accounts
            .iter()
            .find(|a| a.account == "personal")
            .unwrap();
        assert!(cached_personal.has_token);
        assert!(
            refreshed_blocked
                .google_accounts
                .iter()
                .any(|a| a.account == "work")
        );
        assert_eq!(
            refreshed_blocked.apple.subtasks_probe,
            Some(cached_probe.clone())
        );

        // Recording a clean live run clears latest_blocked_run on the next live refresh.
        let store = StateStore::open(&paths.state_db_path).unwrap();
        store
            .record_sync_run(&sync_run(
                t0 + ChronoDuration::seconds(60),
                false,
                true,
                false,
                None,
            ))
            .unwrap();
        drop(store);

        let refreshed_cleared = build_snapshot(
            paths,
            None,
            GUI_RECENT_RUNS_LIMIT,
            Some(&refreshed_blocked),
            &panic_deps,
        );
        assert!(refreshed_cleared.latest_blocked_run.is_none());
        assert_eq!(refreshed_cleared.recent_runs.len(), 4);
        assert_eq!(refreshed_cleared.apple.subtasks_probe, Some(cached_probe));
    }
}
