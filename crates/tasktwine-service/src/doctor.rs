//! Structured diagnostic audit for configuration, state, signing, credentials, and providers.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{SecondsFormat, Utc};
use tasktwine_core::config::{SubtasksSqliteMode, TokenStoreKind};
use tasktwine_core::provider::{ProviderKind, TaskProvider};
use tasktwine_core::store::StateStore;
use tasktwine_provider_google::resolve_client_credentials;

use crate::daemon;
use crate::manage::{is_same_kind_directional_delete_warning, load_config, select_token_store};
use crate::paths::AppPaths;
use crate::platform::{self, BinarySigningInfo, BundleInfoCheck, SubtasksProbeState};

/// Identifies which host executable initiated a diagnostic audit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoctorRuntimeContext {
    Cli,
    Gui,
}

/// Outcome severity of a single diagnostic check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckSeverity {
    Ok,
    Warn,
    Fail,
}

impl CheckSeverity {
    /// Returns the uppercase bracket tag used in CLI output (`OK`, `WARN`, `FAIL`).
    pub fn as_tag(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

/// Logical grouping for diagnostic findings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoctorCategory {
    Config,
    StateDb,
    BinarySigning,
    TokenStore,
    SyncLinks,
    GoogleAccount,
    AppleReminders,
}

impl DoctorCategory {
    /// Returns a human-readable heading for the category.
    pub fn label(self) -> &'static str {
        match self {
            Self::Config => "Configuration",
            Self::StateDb => "State database",
            Self::BinarySigning => "Signing & bundle",
            Self::TokenStore => "Token store",
            Self::SyncLinks => "Sync links",
            Self::GoogleAccount => "Google accounts",
            Self::AppleReminders => "Apple Reminders",
        }
    }
}

/// Suggested remediation action attached to a diagnostic check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoctorAction {
    OpenRemindersSettings,
    OpenFullDiskAccessSettings,
    RevealPath(PathBuf),
    SignInGoogleAccount(String),
}

/// Single structured diagnostic finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorCheck {
    pub category: DoctorCategory,
    pub severity: CheckSeverity,
    pub title: String,
    pub detail: String,
    pub action: Option<DoctorAction>,
}

/// Aggregated result of running the TaskTwine diagnostic audit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorReport {
    pub checks: Vec<DoctorCheck>,
    pub failure_count: usize,
    pub warning_count: usize,
}

impl DoctorReport {
    /// Builds a report summary by counting failures and warnings in `checks`.
    pub fn from_checks(checks: Vec<DoctorCheck>) -> Self {
        let failure_count = checks
            .iter()
            .filter(|c| c.severity == CheckSeverity::Fail)
            .count();
        let warning_count = checks
            .iter()
            .filter(|c| c.severity == CheckSeverity::Warn)
            .count();
        Self {
            checks,
            failure_count,
            warning_count,
        }
    }

    /// Returns `true` when no check reported [`CheckSeverity::Fail`].
    pub fn is_ok(&self) -> bool {
        self.failure_count == 0
    }
}

fn push_check(
    checks: &mut Vec<DoctorCheck>,
    category: DoctorCategory,
    severity: CheckSeverity,
    title: impl Into<String>,
    detail: impl Into<String>,
    action: Option<DoctorAction>,
) {
    checks.push(DoctorCheck {
        category,
        severity,
        title: title.into(),
        detail: detail.into(),
        action,
    });
}

/// Runs the structured TaskTwine diagnostic audit across config, state, signing, auth, and providers.
pub async fn run_doctor(paths: &AppPaths, runtime_context: DoctorRuntimeContext) -> DoctorReport {
    let caps = platform::capabilities();
    let mut checks = Vec::new();

    let config = match load_config(&paths.config_path) {
        Ok(cfg) => {
            push_check(
                &mut checks,
                DoctorCategory::Config,
                CheckSeverity::Ok,
                "Config valid",
                paths.config_path.display().to_string(),
                None,
            );
            cfg
        }
        Err(err) => {
            push_check(
                &mut checks,
                DoctorCategory::Config,
                CheckSeverity::Fail,
                "Config invalid",
                err.to_string(),
                Some(DoctorAction::RevealPath(paths.config_path.clone())),
            );
            return DoctorReport::from_checks(checks);
        }
    };

    if paths.state_db_path.exists() {
        match StateStore::open_read_only(&paths.state_db_path)
            .and_then(|store| store.schema_version())
        {
            Ok(version) => {
                push_check(
                    &mut checks,
                    DoctorCategory::StateDb,
                    CheckSeverity::Ok,
                    format!("State DB readable (schema v{version})"),
                    paths.state_db_path.display().to_string(),
                    None,
                );
            }
            Err(err) => {
                push_check(
                    &mut checks,
                    DoctorCategory::StateDb,
                    CheckSeverity::Fail,
                    "State DB check failed",
                    err.to_string(),
                    Some(DoctorAction::RevealPath(paths.state_db_path.clone())),
                );
            }
        }
    } else {
        push_check(
            &mut checks,
            DoctorCategory::StateDb,
            CheckSeverity::Warn,
            "State DB not created yet",
            paths.state_db_path.display().to_string(),
            None,
        );
    }

    if caps.supports_code_signing_checks {
        let current_exe = std::env::current_exe().ok();
        let daemon_exe = match runtime_context {
            DoctorRuntimeContext::Cli => None,
            DoctorRuntimeContext::Gui => match platform::resolve_daemon_binary(None) {
                Ok(path) => Some(path),
                Err(err) => {
                    push_check(
                        &mut checks,
                        DoctorCategory::BinarySigning,
                        CheckSeverity::Warn,
                        "Daemon binary not found",
                        err.to_string(),
                        None,
                    );
                    None
                }
            },
        };
        push_signing_checks(
            &mut checks,
            runtime_context,
            config.security.token_store,
            current_exe,
            daemon_exe,
            &platform::inspect_binary_signing,
            &platform::inspect_app_bundle_info_plist,
            &platform::has_embedded_info_plist,
            &platform::enclosing_app_bundle,
        );
    }

    let token_store = match select_token_store(config.security.token_store, &paths.data_dir) {
        Ok(store) => {
            match config.security.token_store {
                TokenStoreKind::File => {
                    let secrets_dir = paths.data_dir.join("secrets");
                    if secrets_dir.exists() {
                        match fs::read_dir(&secrets_dir) {
                            Ok(_) => push_check(
                                &mut checks,
                                DoctorCategory::TokenStore,
                                CheckSeverity::Ok,
                                "File token store readable",
                                secrets_dir.display().to_string(),
                                None,
                            ),
                            Err(err) => push_check(
                                &mut checks,
                                DoctorCategory::TokenStore,
                                CheckSeverity::Fail,
                                "File token store unreadable",
                                err.to_string(),
                                Some(DoctorAction::RevealPath(secrets_dir)),
                            ),
                        }
                    } else {
                        push_check(
                            &mut checks,
                            DoctorCategory::TokenStore,
                            CheckSeverity::Warn,
                            "File token store directory not created yet",
                            secrets_dir.display().to_string(),
                            None,
                        );
                    }
                }
                TokenStoreKind::Keychain => {
                    push_check(
                        &mut checks,
                        DoctorCategory::TokenStore,
                        CheckSeverity::Ok,
                        "Token store backend selected",
                        format!(
                            "{} (checked per account below)",
                            caps.system_secret_store_name
                        ),
                        None,
                    );
                }
            }
            store
        }
        Err(err) => {
            push_check(
                &mut checks,
                DoctorCategory::TokenStore,
                CheckSeverity::Fail,
                "Token store unavailable",
                err.to_string(),
                None,
            );
            return DoctorReport::from_checks(checks);
        }
    };

    for group in &config.groups {
        if let Some(warning) =
            is_same_kind_directional_delete_warning(group, config.sync.delete_policy)
        {
            push_check(
                &mut checks,
                DoctorCategory::SyncLinks,
                CheckSeverity::Warn,
                format!("Group '{}'", group.id),
                warning,
                None,
            );
        }
    }

    let configured_accounts = config.configured_google_accounts();
    let active_accounts: BTreeSet<String> = match config.active_google_accounts(None) {
        Ok(accounts) => accounts.into_iter().collect(),
        Err(err) => {
            push_check(
                &mut checks,
                DoctorCategory::Config,
                CheckSeverity::Fail,
                "Active Google account resolution failed",
                err.to_string(),
                None,
            );
            BTreeSet::new()
        }
    };

    if configured_accounts.is_empty() {
        push_check(
            &mut checks,
            DoctorCategory::GoogleAccount,
            CheckSeverity::Warn,
            "No Google accounts configured",
            String::new(),
            None,
        );
    }

    for account in configured_accounts {
        let is_active = active_accounts.contains(&account);
        let missing_severity = if is_active {
            CheckSeverity::Fail
        } else {
            CheckSeverity::Warn
        };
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
                    push_check(
                        &mut checks,
                        DoctorCategory::GoogleAccount,
                        CheckSeverity::Ok,
                        format!("Google ({account}) client credentials available"),
                        format!("client_id={}", creds.client_id),
                        None,
                    );
                    true
                }
                Err(err) => {
                    push_check(
                        &mut checks,
                        DoctorCategory::GoogleAccount,
                        missing_severity,
                        format!("Google ({account}) client credentials{inactive_note}"),
                        err.to_string(),
                        None,
                    );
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
                    push_check(
                        &mut checks,
                        DoctorCategory::GoogleAccount,
                        CheckSeverity::Warn,
                        format!("Google ({account}) token expired"),
                        format!("expired at {expires_text} with no refresh token"),
                        Some(DoctorAction::SignInGoogleAccount(account.clone())),
                    );
                } else {
                    let refresh_label = if has_refresh { "present" } else { "missing" };
                    push_check(
                        &mut checks,
                        DoctorCategory::GoogleAccount,
                        CheckSeverity::Ok,
                        format!("Google ({account}) token present"),
                        format!("expires_at={expires_text}, refresh_token={refresh_label}"),
                        None,
                    );
                }
                true
            }
            Ok(None) => {
                push_check(
                    &mut checks,
                    DoctorCategory::GoogleAccount,
                    missing_severity,
                    format!("Google ({account}) token missing{inactive_note}"),
                    format!("run 'tasktwine auth login --account {account}'"),
                    Some(DoctorAction::SignInGoogleAccount(account.clone())),
                );
                false
            }
            Err(err) => {
                push_check(
                    &mut checks,
                    DoctorCategory::GoogleAccount,
                    CheckSeverity::Fail,
                    format!("Google ({account}) token store read error"),
                    err.to_string(),
                    Some(DoctorAction::SignInGoogleAccount(account.clone())),
                );
                false
            }
        };

        if creds_ok && token_ok {
            match daemon::build_google_provider(&config, &account, Arc::clone(&token_store)) {
                Ok(provider) => match provider.list_containers().await {
                    Ok(lists) => {
                        push_check(
                            &mut checks,
                            DoctorCategory::GoogleAccount,
                            CheckSeverity::Ok,
                            format!("Google ({account}) MCP reachable"),
                            format!("{} task lists", lists.len()),
                            None,
                        );
                    }
                    Err(err) => {
                        push_check(
                            &mut checks,
                            DoctorCategory::GoogleAccount,
                            CheckSeverity::Fail,
                            format!("Google ({account}) MCP check failed"),
                            err.to_string(),
                            Some(DoctorAction::SignInGoogleAccount(account.clone())),
                        );
                    }
                },
                Err(err) => {
                    push_check(
                        &mut checks,
                        DoctorCategory::GoogleAccount,
                        CheckSeverity::Fail,
                        format!("Google ({account}) provider setup failed"),
                        err.to_string(),
                        None,
                    );
                }
            }
        }
    }

    if caps.supports_apple_reminders {
        if !config.uses_provider(ProviderKind::Apple) {
            push_check(
                &mut checks,
                DoctorCategory::AppleReminders,
                CheckSeverity::Ok,
                "Apple Reminders not used by any configured group (skipped)",
                String::new(),
                None,
            );
        } else {
            match platform::build_local_provider(
                config.providers.apple.subtasks_sqlite,
                config.sync.snooze_sync_mode,
            ) {
                Some(handle) => match handle.as_task_provider().list_containers().await {
                    Ok(lists) => {
                        push_check(
                            &mut checks,
                            DoctorCategory::AppleReminders,
                            CheckSeverity::Ok,
                            "Apple Reminders accessible",
                            format!("{} lists", lists.len()),
                            None,
                        );
                    }
                    Err(err) => {
                        push_check(
                            &mut checks,
                            DoctorCategory::AppleReminders,
                            CheckSeverity::Fail,
                            "Apple Reminders access failed",
                            err.to_string(),
                            Some(DoctorAction::OpenRemindersSettings),
                        );
                    }
                },
                None => {
                    push_check(
                        &mut checks,
                        DoctorCategory::AppleReminders,
                        CheckSeverity::Warn,
                        "Apple Reminders provider unavailable",
                        String::new(),
                        None,
                    );
                }
            }

            push_subtasks_sqlite_check(
                &mut checks,
                config.providers.apple.subtasks_sqlite,
                &|| platform::probe_subtasks_state(None),
            );
        }
    }

    DoctorReport::from_checks(checks)
}

/// Formats a structured [`DoctorReport`] as `[OK]` / `[WARN]` / `[FAIL]` lines for terminal output.
pub fn format_doctor_report(report: &DoctorReport) -> String {
    let mut out = String::new();
    for check in &report.checks {
        if check.detail.is_empty() {
            let _ = writeln!(out, "[{}] {}", check.severity.as_tag(), check.title);
        } else {
            let _ = writeln!(
                out,
                "[{}] {}: {}",
                check.severity.as_tag(),
                check.title,
                check.detail
            );
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn push_signing_checks(
    checks: &mut Vec<DoctorCheck>,
    runtime_context: DoctorRuntimeContext,
    token_store_kind: TokenStoreKind,
    current_exe: Option<PathBuf>,
    daemon_exe: Option<PathBuf>,
    inspect_signing: &dyn Fn(&Path) -> BinarySigningInfo,
    inspect_bundle_plist: &dyn Fn(&Path) -> BundleInfoCheck,
    has_embedded_plist: &dyn Fn(&Path) -> std::result::Result<bool, String>,
    enclosing_bundle: &dyn Fn(&Path) -> Option<PathBuf>,
) {
    let Some(exe) = current_exe else {
        push_check(
            checks,
            DoctorCategory::BinarySigning,
            CheckSeverity::Warn,
            "Could not determine current executable path",
            String::new(),
            None,
        );
        return;
    };

    let mut adhoc_targets: Vec<PathBuf> = Vec::new();
    let exe_reveal = enclosing_bundle(&exe).unwrap_or_else(|| exe.clone());

    let exe_label = match runtime_context {
        DoctorRuntimeContext::Cli => "Binary",
        DoctorRuntimeContext::Gui => "GUI binary",
    };
    if record_binary_signing(checks, exe_label, &exe, &exe_reveal, inspect_signing) {
        adhoc_targets.push(exe.clone());
    }

    match runtime_context {
        DoctorRuntimeContext::Cli => {
            record_embedded_plist_check(
                checks,
                "Embedded __TEXT,__info_plist",
                &exe,
                has_embedded_plist,
            );
        }
        DoctorRuntimeContext::Gui => {
            match inspect_bundle_plist(&exe) {
                BundleInfoCheck::Present(plist_path) => {
                    push_check(
                        checks,
                        DoctorCategory::BinarySigning,
                        CheckSeverity::Ok,
                        "App bundle Info.plist present",
                        plist_path.display().to_string(),
                        None,
                    );
                }
                BundleInfoCheck::Missing(reason) => {
                    push_check(
                        checks,
                        DoctorCategory::BinarySigning,
                        CheckSeverity::Fail,
                        "App bundle Info.plist missing",
                        reason,
                        Some(DoctorAction::RevealPath(exe_reveal.clone())),
                    );
                }
                BundleInfoCheck::NotInBundle => {
                    push_check(
                        checks,
                        DoctorCategory::BinarySigning,
                        CheckSeverity::Warn,
                        "GUI executable is not inside an .app bundle",
                        exe.display().to_string(),
                        Some(DoctorAction::RevealPath(exe.clone())),
                    );
                }
                BundleInfoCheck::Unsupported => {}
            }

            if let Some(daemon_path) = daemon_exe {
                let daemon_reveal =
                    enclosing_bundle(&daemon_path).unwrap_or_else(|| daemon_path.clone());
                if record_binary_signing(
                    checks,
                    "Daemon binary",
                    &daemon_path,
                    &daemon_reveal,
                    inspect_signing,
                ) {
                    adhoc_targets.push(daemon_path.clone());
                }
                record_embedded_plist_check(
                    checks,
                    "Daemon embedded __TEXT,__info_plist",
                    &daemon_path,
                    has_embedded_plist,
                );
            }
        }
    }

    if token_store_kind == TokenStoreKind::Keychain && !adhoc_targets.is_empty() {
        let affected = adhoc_targets
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let primary_reveal =
            enclosing_bundle(&adhoc_targets[0]).unwrap_or_else(|| adhoc_targets[0].clone());
        push_check(
            checks,
            DoctorCategory::BinarySigning,
            CheckSeverity::Warn,
            "Ad-hoc signing with Keychain token store",
            format!(
                "{affected} uses ad-hoc signing while security.token_store = \"keychain\". \
                 Classic login Keychain keeps separate ACLs for each ad-hoc Mach-O binary, which can cause \
                 repeated prompts or denied reads between the GUI and daemon. Sign with a stable certificate \
                 via TASKTWINE_SIGN_IDENTITY or switch security.token_store = \"file\"."
            ),
            Some(DoctorAction::RevealPath(primary_reveal)),
        );
    }
}

fn record_binary_signing(
    checks: &mut Vec<DoctorCheck>,
    label: &str,
    path: &Path,
    reveal_path: &Path,
    inspect_signing: &dyn Fn(&Path) -> BinarySigningInfo,
) -> bool {
    match inspect_signing(path) {
        BinarySigningInfo::Signed { summary } => {
            push_check(
                checks,
                DoctorCategory::BinarySigning,
                CheckSeverity::Ok,
                format!("{label} is code-signed ({summary})"),
                path.display().to_string(),
                None,
            );
            false
        }
        BinarySigningInfo::AdHoc => {
            push_check(
                checks,
                DoctorCategory::BinarySigning,
                CheckSeverity::Warn,
                format!("{label} is ad-hoc signed"),
                path.display().to_string(),
                Some(DoctorAction::RevealPath(reveal_path.to_path_buf())),
            );
            true
        }
        BinarySigningInfo::Unsigned => {
            push_check(
                checks,
                DoctorCategory::BinarySigning,
                CheckSeverity::Warn,
                format!("{label} is not code-signed"),
                path.display().to_string(),
                Some(DoctorAction::RevealPath(reveal_path.to_path_buf())),
            );
            false
        }
        BinarySigningInfo::Unknown(detail) => {
            push_check(
                checks,
                DoctorCategory::BinarySigning,
                CheckSeverity::Warn,
                format!("Could not verify {label} code signature"),
                detail,
                Some(DoctorAction::RevealPath(reveal_path.to_path_buf())),
            );
            false
        }
        BinarySigningInfo::Unsupported => false,
    }
}

fn record_embedded_plist_check(
    checks: &mut Vec<DoctorCheck>,
    label: &str,
    path: &Path,
    has_embedded_plist: &dyn Fn(&Path) -> std::result::Result<bool, String>,
) {
    match has_embedded_plist(path) {
        Ok(true) => push_check(
            checks,
            DoctorCategory::BinarySigning,
            CheckSeverity::Ok,
            format!("{label} section present"),
            String::new(),
            None,
        ),
        Ok(false) => push_check(
            checks,
            DoctorCategory::BinarySigning,
            CheckSeverity::Fail,
            format!("Missing {label} section"),
            path.display().to_string(),
            Some(DoctorAction::RevealPath(path.to_path_buf())),
        ),
        Err(err) => push_check(
            checks,
            DoctorCategory::BinarySigning,
            CheckSeverity::Warn,
            format!("Could not inspect {label}"),
            err,
            None,
        ),
    }
}

fn push_subtasks_sqlite_check(
    checks: &mut Vec<DoctorCheck>,
    mode: SubtasksSqliteMode,
    probe: &dyn Fn() -> SubtasksProbeState,
) {
    match mode {
        SubtasksSqliteMode::Off => {
            push_check(
                checks,
                DoctorCategory::AppleReminders,
                CheckSeverity::Ok,
                "Apple subtasks SQLite disabled by config",
                String::new(),
                None,
            );
        }
        SubtasksSqliteMode::Auto | SubtasksSqliteMode::Required => {
            let is_required = mode == SubtasksSqliteMode::Required;
            let severity = if is_required {
                CheckSeverity::Fail
            } else {
                CheckSeverity::Warn
            };
            match probe() {
                SubtasksProbeState::Available { readable_dbs } => {
                    push_check(
                        checks,
                        DoctorCategory::AppleReminders,
                        CheckSeverity::Ok,
                        "Apple subtasks SQLite store readable",
                        format!("{readable_dbs} database(s)"),
                        None,
                    );
                }
                SubtasksProbeState::PermissionDenied { path, detail } => {
                    push_check(
                        checks,
                        DoctorCategory::AppleReminders,
                        severity,
                        format!(
                            "Apple subtasks SQLite permission denied for '{}'",
                            path.display()
                        ),
                        format!(
                            "{detail}. Full Disk Access is checked for your terminal app when running the CLI, and for TaskTwine.app or the tasktwine binary when running from the GUI or background service."
                        ),
                        Some(DoctorAction::OpenFullDiskAccessSettings),
                    );
                }
                SubtasksProbeState::Unavailable { detail } => {
                    let suffix = if is_required {
                        " (mode=required)"
                    } else {
                        " (falling back to flat mode)"
                    };
                    push_check(
                        checks,
                        DoctorCategory::AppleReminders,
                        severity,
                        format!("Apple subtasks SQLite store unavailable{suffix}"),
                        detail,
                        None,
                    );
                }
                SubtasksProbeState::Unsupported => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use tasktwine_core::config::{
        AppConfig, DeletePolicy, GroupEndpoint, SyncGroupConfig, TokenStoreKind,
    };
    use tasktwine_core::provider::ProviderKind;
    use uuid::Uuid;

    use super::*;
    use crate::platform::{BinarySigningInfo, BundleInfoCheck, SubtasksProbeState};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("tasktwine-doctor-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_paths(root: &Path) -> AppPaths {
        let data_dir = root.join("data");
        AppPaths {
            config_path: root.join("config.toml"),
            state_db_path: data_dir.join("state.sqlite3"),
            sync_lock_path: data_dir.join("sync.lock"),
            log_dir: root.join("logs"),
            data_dir,
        }
    }

    #[test]
    fn doctor_reports_adhoc_keychain_acl_warning_and_formats_cli_lines() {
        let mut checks = Vec::new();
        push_signing_checks(
            &mut checks,
            DoctorRuntimeContext::Gui,
            TokenStoreKind::Keychain,
            Some(PathBuf::from(
                "/Applications/TaskTwine.app/Contents/MacOS/TaskTwine",
            )),
            Some(PathBuf::from(
                "/Applications/TaskTwine.app/Contents/MacOS/tasktwine",
            )),
            &|_| BinarySigningInfo::AdHoc,
            &|_| {
                BundleInfoCheck::Present(PathBuf::from(
                    "/Applications/TaskTwine.app/Contents/Info.plist",
                ))
            },
            &|_| Ok(true),
            &|_| Some(PathBuf::from("/Applications/TaskTwine.app")),
        );

        let acl_warning = checks
            .iter()
            .find(|check| {
                check.severity == CheckSeverity::Warn
                    && check.detail.contains("TASKTWINE_SIGN_IDENTITY")
                    && check.detail.contains("token_store = \"file\"")
            })
            .expect("expected ad-hoc Keychain ACL warning");
        assert_eq!(acl_warning.category, DoctorCategory::BinarySigning);
        assert_eq!(
            acl_warning.action,
            Some(DoctorAction::RevealPath(PathBuf::from(
                "/Applications/TaskTwine.app"
            )))
        );

        let report = DoctorReport::from_checks(checks);
        assert_eq!(report.failure_count, 0);
        assert!(report.warning_count >= 1);

        let rendered = format_doctor_report(&report);
        assert!(rendered.contains("[WARN]"));
        assert!(rendered.contains("TASKTWINE_SIGN_IDENTITY"));
        assert!(rendered.contains("token_store = \"file\""));
        assert!(rendered.contains("Keychain"));
    }

    #[test]
    fn doctor_cli_and_gui_signing_checks_handle_file_store_and_missing_plist() {
        let mut file_checks = Vec::new();
        push_signing_checks(
            &mut file_checks,
            DoctorRuntimeContext::Cli,
            TokenStoreKind::File,
            Some(PathBuf::from("/usr/local/bin/tasktwine")),
            None,
            &|_| BinarySigningInfo::AdHoc,
            &|_| BundleInfoCheck::NotInBundle,
            &|_| Ok(false),
            &|_| None,
        );
        assert!(
            !file_checks
                .iter()
                .any(|c| c.detail.contains("TASKTWINE_SIGN_IDENTITY"))
        );
        assert!(file_checks.iter().any(|c| {
            c.severity == CheckSeverity::Fail && c.title.contains("__TEXT,__info_plist")
        }));

        let mut gui_checks = Vec::new();
        push_signing_checks(
            &mut gui_checks,
            DoctorRuntimeContext::Gui,
            TokenStoreKind::Keychain,
            Some(PathBuf::from("/tmp/TaskTwine.app/Contents/MacOS/TaskTwine")),
            None,
            &|_| BinarySigningInfo::Signed {
                summary: "TaskTwine Local Dev".to_string(),
            },
            &|_| BundleInfoCheck::Missing("Contents/Info.plist missing".to_string()),
            &|_| Ok(true),
            &|_| Some(PathBuf::from("/tmp/TaskTwine.app")),
        );
        assert!(gui_checks.iter().any(|c| {
            c.severity == CheckSeverity::Fail
                && c.title == "App bundle Info.plist missing"
                && c.action
                    == Some(DoctorAction::RevealPath(PathBuf::from(
                        "/tmp/TaskTwine.app",
                    )))
        }));
    }

    #[test]
    fn subtasks_sqlite_check_respects_mode_and_attaches_fda_action() {
        let mut checks = Vec::new();
        push_subtasks_sqlite_check(&mut checks, SubtasksSqliteMode::Auto, &|| {
            SubtasksProbeState::PermissionDenied {
                path: PathBuf::from("/tmp/reminders"),
                detail: "operation not permitted".to_string(),
            }
        });
        assert_eq!(checks[0].severity, CheckSeverity::Warn);
        assert_eq!(
            checks[0].action,
            Some(DoctorAction::OpenFullDiskAccessSettings)
        );

        let mut required_checks = Vec::new();
        push_subtasks_sqlite_check(&mut required_checks, SubtasksSqliteMode::Required, &|| {
            SubtasksProbeState::Unavailable {
                detail: "no databases".to_string(),
            }
        });
        assert_eq!(required_checks[0].severity, CheckSeverity::Fail);
    }

    #[tokio::test]
    async fn run_doctor_reports_missing_config_and_does_not_create_missing_state_db() {
        let dir = TempDir::new();
        let paths = make_paths(&dir.0);

        let missing_cfg = run_doctor(&paths, DoctorRuntimeContext::Cli).await;
        assert_eq!(missing_cfg.failure_count, 1);
        assert!(!missing_cfg.is_ok());
        assert_eq!(missing_cfg.checks[0].category, DoctorCategory::Config);
        assert_eq!(missing_cfg.checks[0].severity, CheckSeverity::Fail);

        let mut cfg = AppConfig::empty();
        cfg.security.token_store = TokenStoreKind::File;
        cfg.sync.delete_policy = DeletePolicy::GoogleToApple;
        cfg.groups.push(SyncGroupConfig {
            id: "g-only".to_string(),
            only_scheduled: false,
            include_completed: true,
            endpoints: vec![
                GroupEndpoint {
                    provider: ProviderKind::Google,
                    account: Some("default".to_string()),
                    list: "A".to_string(),
                },
                GroupEndpoint {
                    provider: ProviderKind::Google,
                    account: Some("default".to_string()),
                    list: "B".to_string(),
                },
            ],
        });
        cfg.save_to_path(&paths.config_path).unwrap();

        let report = run_doctor(&paths, DoctorRuntimeContext::Cli).await;
        assert!(!paths.state_db_path.exists());
        assert!(report.checks.iter().any(|c| {
            c.category == DoctorCategory::StateDb && c.severity == CheckSeverity::Warn
        }));
        assert!(report.checks.iter().any(|c| {
            c.category == DoctorCategory::SyncLinks && c.severity == CheckSeverity::Warn
        }));
        assert!(report.checks.iter().any(|c| {
            c.category == DoctorCategory::GoogleAccount
                && c.severity == CheckSeverity::Fail
                && c.action == Some(DoctorAction::SignInGoogleAccount("default".to_string()))
        }));
        assert!(!report.is_ok());
    }
}
