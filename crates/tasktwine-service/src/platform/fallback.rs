//! Cross-platform fallback implementation of the `tasktwine-service` platform facade.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use directories::BaseDirs;
use tasktwine_core::auth::TokenStore;
use tasktwine_core::config::{SnoozeSyncMode, SubtasksSqliteMode, TokenStoreKind};
use tasktwine_core::error::{Result, TaskTwineError};
use tasktwine_core::provider::TaskProvider;
use tokio::sync::mpsc::UnboundedSender;

use super::{
    BinarySigningInfo, BundleInfoCheck, PermissionTarget, PlatformCapabilities,
    PlatformDaemonEvent, RemindersAccessState, ServiceStatusInfo, SubtasksProbeState,
    resolve_daemon_binary_inner,
};

#[cfg(windows)]
const DAEMON_BIN_NAME: &str = "tasktwine.exe";
#[cfg(not(windows))]
const DAEMON_BIN_NAME: &str = "tasktwine";

#[derive(Clone)]
pub(crate) enum LocalProviderInner {}

#[cfg_attr(target_os = "macos", allow(dead_code))]
impl LocalProviderInner {
    pub(crate) fn as_task_provider(&self) -> Arc<dyn TaskProvider> {
        match *self {}
    }

    pub(crate) fn id(&self) -> &str {
        match *self {}
    }

    pub(crate) fn is_within_echo_window(&self, _window: Duration) -> bool {
        match *self {}
    }
}

pub(crate) enum EventWatcherInner {}

#[cfg_attr(target_os = "macos", allow(dead_code))]
impl EventWatcherInner {
    pub(crate) fn stop(&mut self) {
        match *self {}
    }
}

pub(crate) fn capabilities() -> PlatformCapabilities {
    PlatformCapabilities {
        supports_apple_reminders: false,
        supports_system_secret_store: false,
        supports_background_service: false,
        supports_code_signing_checks: false,
        supports_full_disk_access: false,
        system_secret_store_name: "File store",
        service_manager_name: "Background service",
        file_manager_name: "File manager",
    }
}

pub(crate) fn default_token_store_kind() -> TokenStoreKind {
    TokenStoreKind::File
}

pub(crate) fn create_system_token_store() -> Result<Arc<dyn TokenStore>> {
    Err(TaskTwineError::Config(
        "security.token_store = 'keychain' requires macOS; configure 'file' on this platform"
            .to_string(),
    ))
}

fn ignore_plist_program_path(_plist_path: &Path) -> Option<PathBuf> {
    None
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn resolve_daemon_binary(explicit_override: Option<&Path>) -> Result<PathBuf> {
    let current_exe = std::env::current_exe().ok();
    let home_dir = BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf());
    let path_env = std::env::var_os("PATH");
    resolve_daemon_binary_with(
        explicit_override,
        None,
        current_exe.as_deref(),
        home_dir.as_deref(),
        path_env.as_deref(),
    )
}

pub(crate) fn resolve_daemon_binary_with(
    explicit_override: Option<&Path>,
    plist_path: Option<&Path>,
    current_exe: Option<&Path>,
    home_dir: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Result<PathBuf> {
    resolve_daemon_binary_inner(
        explicit_override,
        plist_path,
        current_exe,
        home_dir,
        path_env,
        &[],
        ignore_plist_program_path,
        DAEMON_BIN_NAME,
        "",
    )
}

pub(crate) fn service_install(
    _explicit_config: Option<&Path>,
    _daemon_binary: Option<&Path>,
) -> Result<PathBuf> {
    Err(TaskTwineError::Internal(
        "background service management is unavailable on this platform".to_string(),
    ))
}

pub(crate) fn service_uninstall(_explicit_config: Option<&Path>) -> Result<()> {
    Err(TaskTwineError::Internal(
        "background service management is unavailable on this platform".to_string(),
    ))
}

pub(crate) fn service_start(_explicit_config: Option<&Path>) -> Result<()> {
    Err(TaskTwineError::Internal(
        "background service management is unavailable on this platform".to_string(),
    ))
}

pub(crate) fn service_stop(_explicit_config: Option<&Path>) -> Result<()> {
    Err(TaskTwineError::Internal(
        "background service management is unavailable on this platform".to_string(),
    ))
}

pub(crate) fn service_status(_explicit_config: Option<&Path>) -> Result<ServiceStatusInfo> {
    Ok(ServiceStatusInfo {
        available: false,
        label: String::new(),
        installed: false,
        loaded: false,
        service_file_path: None,
        program_path: None,
        detail: Some("background service management is unavailable on this platform".to_string()),
    })
}

pub(crate) fn reveal_in_file_manager(_path: &Path) -> Result<()> {
    Err(TaskTwineError::Internal(
        "file manager reveal is unavailable on this platform".to_string(),
    ))
}

pub(crate) fn open_permission_settings(_target: PermissionTarget) -> Result<()> {
    Err(TaskTwineError::Internal(
        "permission settings are unavailable on this platform".to_string(),
    ))
}

pub(crate) fn inspect_binary_signing(_path: &Path) -> BinarySigningInfo {
    BinarySigningInfo::Unsupported
}

pub(crate) fn has_embedded_info_plist(_path: &Path) -> std::result::Result<bool, String> {
    Err("embedded Info.plist inspection is unavailable on this platform".to_string())
}

pub(crate) fn enclosing_app_bundle(_exe_path: &Path) -> Option<PathBuf> {
    None
}

pub(crate) fn inspect_app_bundle_info_plist(_exe_path: &Path) -> BundleInfoCheck {
    BundleInfoCheck::Unsupported
}

pub(crate) fn reminders_access_state() -> RemindersAccessState {
    RemindersAccessState::Unsupported
}

pub(crate) fn probe_subtasks_state(_stores_dir: Option<&Path>) -> SubtasksProbeState {
    SubtasksProbeState::Unsupported
}

pub(crate) fn build_local_provider(
    _subtasks_sqlite: SubtasksSqliteMode,
    _snooze_sync_mode: SnoozeSyncMode,
) -> Option<LocalProviderInner> {
    None
}

pub(crate) fn start_event_watcher(
    _sender: UnboundedSender<PlatformDaemonEvent>,
) -> Result<EventWatcherInner> {
    Err(TaskTwineError::Internal(
        "OS event watcher is unavailable on this platform".to_string(),
    ))
}
