//! Local dashboard snapshot collection and plain-text rendering.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use tasktwine_core::config::AppConfig;
use tasktwine_core::provider::ProviderKind;
use tasktwine_core::store::{StateStore, SyncRunRecord};
#[cfg(target_os = "macos")]
use tasktwine_macos::launchd;
use tasktwine_provider_apple::{RemindersAuthStatus, SubtasksProbeStatus};
use tasktwine_provider_google::resolve_client_credentials;

use crate::{AppPaths, manage};

/// Maximum number of recent sync runs loaded into a dashboard snapshot.
pub const STATUS_RECENT_RUNS_LIMIT: usize = 5;

/// Runtime status of the background LaunchAgent service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceSnapshot {
    Status {
        #[allow(dead_code)]
        label: String,
        installed: bool,
        loaded: bool,
    },
    #[cfg_attr(target_os = "macos", allow(dead_code))]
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
    pub reminders_auth: RemindersAuthStatus,
    pub subtasks_probe: Option<SubtasksProbeStatus>,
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
    pub service: ServiceSnapshot,
    pub last_run: Option<SyncRunRecord>,
    pub recent_runs: Vec<SyncRunRecord>,
    pub google_accounts: Vec<GoogleAccountSnapshot>,
    pub apple: AppleAccountSnapshot,
    pub links: Vec<LinkSnapshot>,
}

/// Collects local TaskTwine status without network calls, EventKit TCC prompts, or state DB creation.
pub fn collect_snapshot(paths: &AppPaths, explicit_config: Option<&Path>) -> DashboardSnapshot {
    let now = Utc::now();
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
    let mut recent_runs = Vec::new();
    let mut group_sync_times: BTreeMap<String, Option<DateTime<Utc>>> = BTreeMap::new();

    if state_db_exists {
        match StateStore::open_read_only(&paths.state_db_path) {
            Ok(store) => {
                match store.list_recent_sync_runs(STATUS_RECENT_RUNS_LIMIT) {
                    Ok(runs) => recent_runs = runs,
                    Err(err) => state_db_error = Some(err.to_string()),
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
    let mut google_accounts = Vec::new();
    let mut links = Vec::new();
    let mut apple_used = false;

    if let Some(config) = &loaded_config {
        apple_used = config.uses_provider(ProviderKind::Apple);
        let configured_accounts = config.configured_google_accounts();
        if !configured_accounts.is_empty() {
            match crate::select_token_store(config.security.token_store, &paths.data_dir) {
                Ok(token_store) => {
                    for account in configured_accounts {
                        let effective = config.providers.google.effective_account(&account);
                        let has_client_credentials = resolve_client_credentials(
                            &account,
                            token_store.as_ref(),
                            &effective,
                            |key| std::env::var(key).ok(),
                        )
                        .is_ok();
                        let (has_token, token_expired_without_refresh, error) =
                            match token_store.load_token(&account) {
                                Ok(Some(token)) => {
                                    let expired_no_refresh =
                                        token.expires_at.is_some_and(|exp| exp <= now)
                                            && token.refresh_token.is_none();
                                    (true, expired_no_refresh, None)
                                }
                                Ok(None) => (false, false, None),
                                Err(err) => (false, false, Some(err.to_string())),
                            };
                        google_accounts.push(GoogleAccountSnapshot {
                            account,
                            has_client_credentials,
                            has_token,
                            token_expired_without_refresh,
                            error,
                        });
                    }
                }
                Err(err) => {
                    let message = err.to_string();
                    for account in configured_accounts {
                        google_accounts.push(GoogleAccountSnapshot {
                            account,
                            has_client_credentials: false,
                            has_token: false,
                            token_expired_without_refresh: false,
                            error: Some(message.clone()),
                        });
                    }
                }
            }
        }

        for group in &config.groups {
            let endpoints = group
                .endpoints
                .iter()
                .map(manage::format_endpoint_label)
                .collect();
            let last_successful_sync_at = group_sync_times.get(&group.id).copied().flatten();
            let warning =
                manage::is_same_kind_directional_delete_warning(group, config.sync.delete_policy);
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

    let reminders_auth = tasktwine_provider_apple::reminders_authorization_status();
    #[cfg(target_os = "macos")]
    let subtasks_probe = if apple_used {
        Some(tasktwine_provider_apple::probe_subtasks_status(None))
    } else {
        None
    };
    #[cfg(not(target_os = "macos"))]
    let subtasks_probe = None;

    let service = collect_service_snapshot(explicit_config);

    DashboardSnapshot {
        now,
        config_path: paths.config_path.clone(),
        config_exists,
        config_error,
        state_db_path: paths.state_db_path.clone(),
        state_db_exists,
        state_db_error,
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

fn collect_service_snapshot(explicit_config: Option<&Path>) -> ServiceSnapshot {
    #[cfg(target_os = "macos")]
    {
        match crate::build_launch_agent_config(explicit_config)
            .and_then(|cfg| launchd::status(&cfg))
        {
            Ok(status) => ServiceSnapshot::Status {
                label: status.label,
                installed: status.installed,
                loaded: status.loaded,
            },
            Err(err) => ServiceSnapshot::Error(err.to_string()),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = explicit_config;
        ServiceSnapshot::Unavailable
    }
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
pub(crate) fn should_show_apple_account(
    used_by_groups: bool,
    reminders_auth: RemindersAuthStatus,
) -> bool {
    used_by_groups || reminders_auth == RemindersAuthStatus::FullAccess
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
        RemindersAuthStatus::FullAccess => "full access".to_string(),
        RemindersAuthStatus::Denied => "denied".to_string(),
        RemindersAuthStatus::Restricted => "restricted".to_string(),
        RemindersAuthStatus::WriteOnly => "write-only".to_string(),
        RemindersAuthStatus::NotDetermined => "not determined".to_string(),
        RemindersAuthStatus::Unknown(code) => format!("unknown ({code})"),
    };
    match &apple.subtasks_probe {
        Some(SubtasksProbeStatus::Available { readable_dbs }) => {
            format!("{auth}, subtasks ok ({readable_dbs} db)")
        }
        Some(SubtasksProbeStatus::PermissionDenied { .. }) => {
            format!("{auth}, subtasks permission denied (Full Disk Access)")
        }
        Some(SubtasksProbeStatus::Unavailable { .. }) => {
            format!("{auth}, subtasks unavailable")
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
    use std::time::{SystemTime, UNIX_EPOCH};

    use chrono::{Duration as ChronoDuration, TimeZone, Utc};
    use tasktwine_core::config::AppConfig;
    use tasktwine_core::model::TriggerKind;
    use tasktwine_core::store::SyncRunRecord;
    use tasktwine_provider_apple::{RemindersAuthStatus, SubtasksProbeStatus};

    use super::*;
    use crate::AppPaths;

    fn temp_paths(label: &str) -> AppPaths {
        let dir = std::env::temp_dir().join(format!(
            "tasktwine-dashboard-{label}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let data_dir = dir.join("data");
        AppPaths {
            config_path: dir.join("config.toml"),
            state_db_path: data_dir.join("state.sqlite3"),
            log_dir: dir.join("logs"),
            data_dir,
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

        let snapshot = DashboardSnapshot {
            now,
            config_path: "/tmp/config.toml".into(),
            config_exists: true,
            config_error: None,
            state_db_path: "/tmp/state.sqlite3".into(),
            state_db_exists: true,
            state_db_error: None,
            service: ServiceSnapshot::Status {
                label: "io.github.tashimotor.tasktwine".to_string(),
                installed: true,
                loaded: true,
            },
            last_run: Some(last_run.clone()),
            recent_runs: vec![last_run],
            google_accounts: vec![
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
            ],
            apple: AppleAccountSnapshot {
                used_by_groups: true,
                reminders_auth: RemindersAuthStatus::FullAccess,
                subtasks_probe: Some(SubtasksProbeStatus::PermissionDenied {
                    path: "/tmp/Stores".into(),
                    detail: "operation not permitted".to_string(),
                }),
            },
            links: vec![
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
            ],
        };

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

        let snapshot = DashboardSnapshot {
            now,
            config_path: "/tmp/empty.toml".into(),
            config_exists: true,
            config_error: None,
            state_db_path: "/tmp/state.sqlite3".into(),
            state_db_exists: false,
            state_db_error: None,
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
                reminders_auth: RemindersAuthStatus::NotDetermined,
                subtasks_probe: None,
            },
            links: Vec::new(),
        };

        let rendered = format_dashboard(&snapshot);
        assert!(rendered.contains("service: not installed"));
        assert!(rendered.contains("last sync: never"));
        assert!(rendered.contains("Accounts:\n  (none configured)"));
        assert!(rendered.contains("Sync links:\n  (none configured)"));
    }

    #[test]
    fn format_dashboard_shows_apple_when_full_access_granted_without_links() {
        let now = Utc.with_ymd_and_hms(2026, 12, 25, 12, 0, 0).unwrap();
        let snapshot = DashboardSnapshot {
            now,
            config_path: "/tmp/empty.toml".into(),
            config_exists: true,
            config_error: None,
            state_db_path: "/tmp/state.sqlite3".into(),
            state_db_exists: false,
            state_db_error: None,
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
                reminders_auth: RemindersAuthStatus::FullAccess,
                subtasks_probe: None,
            },
            links: Vec::new(),
        };

        let rendered = format_dashboard(&snapshot);
        assert!(rendered.contains("apple:reminders  full access"));
        assert!(rendered.contains("Sync links:\n  (none configured)"));
    }

    #[test]
    fn format_dashboard_hides_apple_for_google_only_config() {
        let now = Utc.with_ymd_and_hms(2026, 12, 25, 12, 0, 0).unwrap();
        for reminders_auth in [
            RemindersAuthStatus::NotDetermined,
            RemindersAuthStatus::Unknown(0),
        ] {
            let snapshot = DashboardSnapshot {
                now,
                config_path: "/tmp/google-only.toml".into(),
                config_exists: true,
                config_error: None,
                state_db_path: "/tmp/state.sqlite3".into(),
                state_db_exists: false,
                state_db_error: None,
                service: ServiceSnapshot::Status {
                    label: "io.github.tashimotor.tasktwine".to_string(),
                    installed: false,
                    loaded: false,
                },
                last_run: None,
                recent_runs: Vec::new(),
                google_accounts: vec![GoogleAccountSnapshot {
                    account: "personal".to_string(),
                    has_client_credentials: true,
                    has_token: true,
                    token_expired_without_refresh: false,
                    error: None,
                }],
                apple: AppleAccountSnapshot {
                    used_by_groups: false,
                    reminders_auth,
                    subtasks_probe: None,
                },
                links: vec![LinkSnapshot {
                    id: "shared".to_string(),
                    endpoints: vec![
                        "google:personal [~default]".to_string(),
                        "google:work [~default]".to_string(),
                    ],
                    only_scheduled: false,
                    include_completed: true,
                    last_successful_sync_at: None,
                    warning: None,
                }],
            };

            let rendered = format_dashboard(&snapshot);
            assert!(rendered.contains("google:personal"));
            assert!(!rendered.contains("apple:reminders"));
            assert!(rendered.contains("[shared]"));
        }
    }

    #[test]
    fn collect_snapshot_does_not_create_missing_state_db() {
        let paths = temp_paths("no-state-db");
        let config = AppConfig::empty();
        config.save_to_path(&paths.config_path).unwrap();
        assert!(!paths.state_db_path.exists());

        let snapshot = collect_snapshot(&paths, None);
        assert!(snapshot.config_exists);
        assert!(snapshot.config_error.is_none());
        assert!(!snapshot.state_db_exists);
        assert!(!paths.state_db_path.exists());
        assert!(snapshot.google_accounts.is_empty());
        assert!(snapshot.links.is_empty());
        assert!(!snapshot.apple.used_by_groups);
        assert!(snapshot.apple.subtasks_probe.is_none());

        let rendered = format_dashboard(&snapshot);
        let expect_apple =
            should_show_apple_account(snapshot.apple.used_by_groups, snapshot.apple.reminders_auth);
        assert_eq!(rendered.contains("apple:reminders"), expect_apple);
        if !expect_apple {
            assert!(rendered.contains("Accounts:\n  (none configured)"));
        }

        let _ = fs::remove_dir_all(paths.config_path.parent().unwrap());
    }

    #[test]
    fn collect_snapshot_captures_invalid_config_error() {
        let paths = temp_paths("invalid-config");
        fs::write(&paths.config_path, "not valid = [ toml").unwrap();

        let snapshot = collect_snapshot(&paths, None);
        assert!(snapshot.config_exists);
        assert!(snapshot.config_error.is_some());
        assert!(!snapshot.state_db_exists);
        assert!(!paths.state_db_path.exists());
        assert!(snapshot.links.is_empty());

        let rendered = format_dashboard(&snapshot);
        assert!(rendered.contains("Config error:"));

        let _ = fs::remove_dir_all(paths.config_path.parent().unwrap());
    }

    #[test]
    fn collect_snapshot_reads_file_store_and_existing_state_db() {
        use tasktwine_core::auth::{
            FileTokenStore, OAuthClientCredentials, OAuthToken, TokenStore,
        };
        use tasktwine_core::config::{GroupEndpoint, SyncGroupConfig, TokenStoreKind};
        use tasktwine_core::store::GroupState;

        let paths = temp_paths("existing-state-db");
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

        let snapshot = collect_snapshot(&paths, None);
        assert!(snapshot.state_db_exists);
        assert!(snapshot.state_db_error.is_none());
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

        let _ = fs::remove_dir_all(paths.config_path.parent().unwrap());
    }
}
