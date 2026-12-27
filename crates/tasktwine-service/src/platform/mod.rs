//! Cross-platform facade isolating OS-specific integrations.

#[cfg(any(not(target_os = "macos"), test))]
mod fallback;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(not(target_os = "macos"))]
use fallback as imp;
#[cfg(target_os = "macos")]
use macos as imp;

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tasktwine_core::auth::TokenStore;
use tasktwine_core::config::{SnoozeSyncMode, SubtasksSqliteMode, TokenStoreKind};
use tasktwine_core::error::{Result, TaskTwineError};
use tasktwine_core::provider::TaskProvider;
use tokio::sync::mpsc::UnboundedSender;

use crate::paths::make_absolute_path;

/// Describes OS integrations available on the current runtime platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformCapabilities {
    pub supports_apple_reminders: bool,
    pub supports_system_secret_store: bool,
    pub supports_background_service: bool,
    pub supports_code_signing_checks: bool,
    pub supports_full_disk_access: bool,
    pub system_secret_store_name: &'static str,
    pub service_manager_name: &'static str,
    pub file_manager_name: &'static str,
}

/// OS privacy settings pane that can be opened on behalf of the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionTarget {
    Reminders,
    FullDiskAccess,
}

/// Platform-independent code-signing inspection result for an executable or bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinarySigningInfo {
    Signed { summary: String },
    AdHoc,
    Unsigned,
    Unknown(String),
    Unsupported,
}

/// Result of checking `Contents/Info.plist` for an executable path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BundleInfoCheck {
    NotInBundle,
    Present(PathBuf),
    Missing(String),
    Unsupported,
}

/// Non-prompting local authorization state for Apple Reminders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemindersAccessState {
    FullAccess,
    Denied,
    Restricted,
    WriteOnly,
    NotDetermined,
    Unknown(isize),
    Unsupported,
}

/// Result of probing local Reminders SQLite stores for subtask hierarchy discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubtasksProbeState {
    Available { readable_dbs: usize },
    PermissionDenied { path: PathBuf, detail: String },
    Unavailable { detail: String },
    Unsupported,
}

/// Status snapshot for the platform background service manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceStatusInfo {
    pub available: bool,
    pub label: String,
    pub installed: bool,
    pub loaded: bool,
    pub service_file_path: Option<PathBuf>,
    pub program_path: Option<PathBuf>,
    pub detail: Option<String>,
}

/// Platform change or power notification delivered to the background daemon loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformDaemonEvent {
    LocalStoreChanged,
    SystemWake,
}

/// Active handle for background OS change and wake notifications.
pub struct PlatformEventWatcher {
    inner: imp::EventWatcherInner,
}

impl PlatformEventWatcher {
    /// Stops the watcher and releases platform resources.
    pub fn stop(&mut self) {
        self.inner.stop();
    }
}

/// Handle wrapping the platform-local task provider (Apple Reminders on macOS).
#[derive(Clone)]
pub struct LocalProviderHandle {
    inner: imp::LocalProviderInner,
}

impl LocalProviderHandle {
    /// Returns the provider instance as a [`TaskProvider`] trait object.
    pub fn as_task_provider(&self) -> Arc<dyn TaskProvider> {
        self.inner.as_task_provider()
    }

    /// Returns the stable provider instance identifier.
    pub fn id(&self) -> &str {
        self.inner.id()
    }

    /// Returns `true` when a local write occurred within `window`.
    pub fn is_within_echo_window(&self, window: Duration) -> bool {
        self.inner.is_within_echo_window(window)
    }
}

/// Returns the capability matrix for the current OS.
pub fn capabilities() -> PlatformCapabilities {
    imp::capabilities()
}

/// Returns the default token store backend (`Keychain` on macOS, `File` elsewhere).
pub fn default_token_store_kind() -> TokenStoreKind {
    imp::default_token_store_kind()
}

/// Opens the platform-native secret store backend when supported.
pub fn create_system_token_store() -> Result<Arc<dyn TokenStore>> {
    imp::create_system_token_store()
}

/// Resolves the `tasktwine` daemon executable using the current process environment.
pub fn resolve_daemon_binary(explicit_override: Option<&Path>) -> Result<PathBuf> {
    imp::resolve_daemon_binary(explicit_override)
}

/// Resolves the `tasktwine` daemon executable using explicit inputs without reading or mutating env.
///
/// Lookup order on macOS:
/// 1. `explicit_override`
/// 2. Existing executable `ProgramArguments[0]` (file name `tasktwine`) from `plist_path`
/// 3. Sibling `tasktwine` next to `current_exe`
/// 4. `<home_dir>/.local/bin/tasktwine`
/// 5. `tasktwine` in `path_env` followed by `/opt/homebrew/bin` and `/usr/local/bin`
pub fn resolve_daemon_binary_with(
    explicit_override: Option<&Path>,
    plist_path: Option<&Path>,
    current_exe: Option<&Path>,
    home_dir: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Result<PathBuf> {
    imp::resolve_daemon_binary_with(
        explicit_override,
        plist_path,
        current_exe,
        home_dir,
        path_env,
    )
}

/// Installs and starts the background service, returning the service definition path.
pub fn service_install(
    explicit_config: Option<&Path>,
    daemon_binary: Option<&Path>,
) -> Result<PathBuf> {
    imp::service_install(explicit_config, daemon_binary)
}

/// Stops and removes the background service definition.
pub fn service_uninstall(explicit_config: Option<&Path>) -> Result<()> {
    imp::service_uninstall(explicit_config)
}

/// Starts or restarts the installed background service.
pub fn service_start(explicit_config: Option<&Path>) -> Result<()> {
    imp::service_start(explicit_config)
}

/// Stops the running background service.
pub fn service_stop(explicit_config: Option<&Path>) -> Result<()> {
    imp::service_stop(explicit_config)
}

/// Queries the installation and runtime status of the background service.
pub fn service_status(explicit_config: Option<&Path>) -> Result<ServiceStatusInfo> {
    imp::service_status(explicit_config)
}

/// Reveals `path` in the platform file manager.
pub fn reveal_in_file_manager(path: &Path) -> Result<()> {
    imp::reveal_in_file_manager(path)
}

/// Opens the OS privacy settings pane corresponding to `target`.
pub fn open_permission_settings(target: PermissionTarget) -> Result<()> {
    imp::open_permission_settings(target)
}

/// Inspects code-signing metadata for `path`.
pub fn inspect_binary_signing(path: &Path) -> BinarySigningInfo {
    imp::inspect_binary_signing(path)
}

/// Checks whether `path` embeds a standalone `(__TEXT,__info_plist)` section.
pub fn has_embedded_info_plist(path: &Path) -> std::result::Result<bool, String> {
    imp::has_embedded_info_plist(path)
}

/// Returns the enclosing `.app` bundle directory when `exe_path` resides in `*.app/Contents/MacOS/`.
pub fn enclosing_app_bundle(exe_path: &Path) -> Option<PathBuf> {
    imp::enclosing_app_bundle(exe_path)
}

/// Checks for `Contents/Info.plist` inside the enclosing `.app` bundle of `exe_path`.
pub fn inspect_app_bundle_info_plist(exe_path: &Path) -> BundleInfoCheck {
    imp::inspect_app_bundle_info_plist(exe_path)
}

/// Returns the local Reminders authorization state without triggering a permission prompt.
pub fn reminders_access_state() -> RemindersAccessState {
    imp::reminders_access_state()
}

/// Probes local Reminders SQLite stores for subtask hierarchy availability.
pub fn probe_subtasks_state(stores_dir: Option<&Path>) -> SubtasksProbeState {
    imp::probe_subtasks_state(stores_dir)
}

/// Constructs the platform-local task provider, or `None` when unsupported.
pub fn build_local_provider(
    subtasks_sqlite: SubtasksSqliteMode,
    snooze_sync_mode: SnoozeSyncMode,
) -> Option<LocalProviderHandle> {
    imp::build_local_provider(subtasks_sqlite, snooze_sync_mode)
        .map(|inner| LocalProviderHandle { inner })
}

/// Starts OS change and system wake notifications, forwarding events to `sender`.
pub fn start_event_watcher(
    sender: UnboundedSender<PlatformDaemonEvent>,
) -> Result<PlatformEventWatcher> {
    imp::start_event_watcher(sender).map(|inner| PlatformEventWatcher { inner })
}

#[allow(clippy::too_many_arguments)]
fn resolve_daemon_binary_inner(
    explicit_override: Option<&Path>,
    plist_path: Option<&Path>,
    current_exe: Option<&Path>,
    home_dir: Option<&Path>,
    path_env: Option<&OsStr>,
    extra_dirs: &[PathBuf],
    read_plist_program: fn(&Path) -> Option<PathBuf>,
    daemon_bin_name: &str,
    missing_hint: &str,
) -> Result<PathBuf> {
    if let Some(path) = explicit_override {
        if !is_executable_file(path) {
            return Err(TaskTwineError::NotFound(format!(
                "explicit daemon binary '{}' does not exist or is not executable",
                path.display()
            )));
        }
        return if path.is_absolute() {
            Ok(path.to_path_buf())
        } else {
            make_absolute_path(path)
        };
    }

    if let Some(plist) = plist_path
        && let Some(program) = read_plist_program(plist)
        && program.is_absolute()
        && program.file_name().and_then(|name| name.to_str()) == Some(daemon_bin_name)
        && is_executable_file(&program)
    {
        return Ok(program);
    }

    if let Some(exe) = current_exe
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(daemon_bin_name);
        if is_executable_file(&sibling) {
            return Ok(sibling);
        }
    }

    if let Some(home) = home_dir {
        let local_bin = home.join(".local").join("bin").join(daemon_bin_name);
        if is_executable_file(&local_bin) {
            return Ok(local_bin);
        }
    }

    let mut search_dirs: Vec<PathBuf> = path_env
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| !dir.as_os_str().is_empty())
        .collect();
    for dir in extra_dirs {
        if !search_dirs.iter().any(|existing| existing == dir) {
            search_dirs.push(dir.clone());
        }
    }

    for dir in search_dirs {
        let candidate = dir.join(daemon_bin_name);
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
    }

    Err(TaskTwineError::NotFound(format!(
        "could not locate the '{daemon_bin_name}' daemon binary{missing_hint}"
    )))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::path::{Path, PathBuf};

    use tasktwine_core::config::{SnoozeSyncMode, SubtasksSqliteMode, TokenStoreKind};
    use tasktwine_core::error::TaskTwineError;
    use uuid::Uuid;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("tasktwine-platform-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_executable(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, b"#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(path, perms).unwrap();
        }
    }

    fn write_non_executable(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, b"not executable\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o644);
            fs::set_permissions(path, perms).unwrap();
        }
    }

    fn write_launch_agent_plist(plist_path: &Path, program: &Path) {
        if let Some(parent) = plist_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>io.github.tashimotor.tasktwine</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>daemon</string>
    </array>
</dict>
</plist>
"#,
            program.display()
        );
        fs::write(plist_path, xml).unwrap();
    }

    #[test]
    fn platform_capabilities_and_default_token_store_match_target_os() {
        let caps = capabilities();
        let store_kind = default_token_store_kind();

        #[cfg(target_os = "macos")]
        {
            assert!(caps.supports_apple_reminders);
            assert!(caps.supports_system_secret_store);
            assert!(caps.supports_background_service);
            assert!(caps.supports_code_signing_checks);
            assert!(caps.supports_full_disk_access);
            assert_eq!(caps.system_secret_store_name, "macOS Keychain");
            assert_eq!(caps.service_manager_name, "LaunchAgent");
            assert_eq!(caps.file_manager_name, "Finder");
            assert_eq!(store_kind, TokenStoreKind::Keychain);
        }

        #[cfg(not(target_os = "macos"))]
        {
            assert!(!caps.supports_apple_reminders);
            assert!(!caps.supports_system_secret_store);
            assert!(!caps.supports_background_service);
            assert!(!caps.supports_code_signing_checks);
            assert!(!caps.supports_full_disk_access);
            assert_eq!(store_kind, TokenStoreKind::File);
        }
    }

    #[test]
    fn resolve_daemon_binary_prefers_existing_plist_then_bundled_sibling_then_local_bin_then_path()
    {
        let dir = TempDir::new();
        let explicit = dir.0.join("explicit").join("custom-daemon");
        let plist_bin = dir.0.join("plist").join("tasktwine");
        let plist_path = dir.0.join("LaunchAgents").join("agent.plist");
        let bundle_macos = dir.0.join("TaskTwine.app").join("Contents").join("MacOS");
        let current_exe = bundle_macos.join("TaskTwine");
        let sibling = bundle_macos.join("tasktwine");
        let home = dir.0.join("home");
        let local_bin = home.join(".local").join("bin").join("tasktwine");
        let path_dir = dir.0.join("path-bin");
        let path_bin = path_dir.join("tasktwine");

        write_executable(&explicit);
        write_executable(&plist_bin);
        write_launch_agent_plist(&plist_path, &plist_bin);
        write_executable(&current_exe);
        write_executable(&sibling);
        write_executable(&local_bin);
        write_executable(&path_bin);

        let path_env = OsString::from(path_dir.as_os_str());

        assert_eq!(
            resolve_daemon_binary_with(
                Some(&explicit),
                Some(&plist_path),
                Some(&current_exe),
                Some(&home),
                Some(&path_env),
            )
            .unwrap(),
            explicit
        );

        #[cfg(target_os = "macos")]
        assert_eq!(
            resolve_daemon_binary_with(
                None,
                Some(&plist_path),
                Some(&current_exe),
                Some(&home),
                Some(&path_env),
            )
            .unwrap(),
            plist_bin
        );

        fs::remove_file(&plist_bin).unwrap();
        assert_eq!(
            resolve_daemon_binary_with(
                None,
                Some(&plist_path),
                Some(&current_exe),
                Some(&home),
                Some(&path_env),
            )
            .unwrap(),
            sibling
        );

        fs::remove_file(&sibling).unwrap();
        assert_eq!(
            resolve_daemon_binary_with(
                None,
                Some(&plist_path),
                Some(&current_exe),
                Some(&home),
                Some(&path_env),
            )
            .unwrap(),
            local_bin
        );

        fs::remove_file(&local_bin).unwrap();
        assert_eq!(
            resolve_daemon_binary_with(
                None,
                Some(&plist_path),
                Some(&current_exe),
                Some(&home),
                Some(&path_env),
            )
            .unwrap(),
            path_bin
        );
    }

    #[test]
    fn resolve_daemon_binary_ignores_stale_plist_and_handles_minimal_gui_path() {
        let dir = TempDir::new();
        let missing_plist_bin = dir.0.join("deleted").join("tasktwine");
        let plist_path = dir.0.join("LaunchAgents").join("agent.plist");
        let wrong_name_bin = dir
            .0
            .join("TaskTwine.app")
            .join("Contents")
            .join("MacOS")
            .join("TaskTwine");
        let non_exec_bin = dir.0.join("nonexec").join("tasktwine");
        let empty_home = dir.0.join("empty-home");
        let homebrew_dir = dir.0.join("opt-homebrew-bin");
        let usr_local_dir = dir.0.join("usr-local-bin");
        let homebrew_bin = homebrew_dir.join("tasktwine");
        let usr_local_bin = usr_local_dir.join("tasktwine");

        write_launch_agent_plist(&plist_path, &missing_plist_bin);
        write_executable(&homebrew_bin);
        write_executable(&usr_local_bin);

        let minimal_gui_path = OsString::from("/usr/bin:/bin");
        let extra_dirs = [homebrew_dir.clone(), usr_local_dir.clone()];

        #[cfg(target_os = "macos")]
        let read_plist = macos::read_plist_program_path;
        #[cfg(not(target_os = "macos"))]
        let read_plist = |_path: &Path| None;

        assert_eq!(
            resolve_daemon_binary_inner(
                None,
                Some(&plist_path),
                None,
                Some(&empty_home),
                Some(&minimal_gui_path),
                &extra_dirs,
                read_plist,
                "tasktwine",
                "",
            )
            .unwrap(),
            homebrew_bin
        );

        write_executable(&wrong_name_bin);
        write_launch_agent_plist(&plist_path, &wrong_name_bin);
        fs::remove_file(&homebrew_bin).unwrap();

        assert_eq!(
            resolve_daemon_binary_inner(
                None,
                Some(&plist_path),
                None,
                Some(&empty_home),
                Some(&minimal_gui_path),
                &extra_dirs,
                read_plist,
                "tasktwine",
                "",
            )
            .unwrap(),
            usr_local_bin
        );

        write_non_executable(&non_exec_bin);
        write_launch_agent_plist(&plist_path, &non_exec_bin);
        fs::remove_file(&usr_local_bin).unwrap();

        let err = resolve_daemon_binary_inner(
            None,
            Some(&plist_path),
            None,
            Some(&empty_home),
            Some(&minimal_gui_path),
            &extra_dirs,
            read_plist,
            "tasktwine",
            "; run './scripts/build-macos.sh --install'",
        )
        .unwrap_err();
        assert!(matches!(err, TaskTwineError::NotFound(_)));
        assert!(
            err.to_string()
                .contains("./scripts/build-macos.sh --install")
        );

        let explicit_missing = dir.0.join("missing-explicit");
        let explicit_err = resolve_daemon_binary_with(
            Some(&explicit_missing),
            None,
            None,
            Some(&empty_home),
            Some(&minimal_gui_path),
        )
        .unwrap_err();
        assert!(matches!(explicit_err, TaskTwineError::NotFound(_)));
    }

    #[test]
    fn fallback_facade_reports_unsupported_and_file_token_store() {
        let dir = TempDir::new();
        let caps = fallback::capabilities();
        assert!(!caps.supports_apple_reminders);
        assert!(!caps.supports_system_secret_store);
        assert!(!caps.supports_background_service);
        assert!(!caps.supports_code_signing_checks);
        assert!(!caps.supports_full_disk_access);
        assert_eq!(caps.service_manager_name, "Background service");
        assert_eq!(caps.file_manager_name, "File manager");
        assert_eq!(caps.system_secret_store_name, "File store");
        assert_eq!(fallback::default_token_store_kind(), TokenStoreKind::File);
        assert!(fallback::create_system_token_store().is_err());

        let status = fallback::service_status(None).unwrap();
        assert!(!status.available);
        assert!(!status.installed);
        assert!(!status.loaded);
        assert!(fallback::service_install(None, None).is_err());
        assert!(fallback::service_uninstall(None).is_err());
        assert!(fallback::service_start(None).is_err());
        assert!(fallback::service_stop(None).is_err());

        assert!(fallback::reveal_in_file_manager(&dir.0).is_err());
        assert!(fallback::open_permission_settings(PermissionTarget::Reminders).is_err());
        assert!(fallback::open_permission_settings(PermissionTarget::FullDiskAccess).is_err());
        assert_eq!(
            fallback::inspect_binary_signing(&dir.0),
            BinarySigningInfo::Unsupported
        );
        assert!(fallback::has_embedded_info_plist(&dir.0).is_err());
        assert_eq!(fallback::enclosing_app_bundle(&dir.0), None);
        assert_eq!(
            fallback::inspect_app_bundle_info_plist(&dir.0),
            BundleInfoCheck::Unsupported
        );
        assert_eq!(
            fallback::reminders_access_state(),
            RemindersAccessState::Unsupported
        );
        assert_eq!(
            fallback::probe_subtasks_state(Some(&dir.0)),
            SubtasksProbeState::Unsupported
        );
        assert!(
            fallback::build_local_provider(SubtasksSqliteMode::Auto, SnoozeSyncMode::Reschedule)
                .is_none()
        );

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(fallback::start_event_watcher(tx).is_err());

        let bin_dir = dir.0.join("bin");
        let fallback_bin = bin_dir.join("tasktwine");
        let plist_bin = dir.0.join("plist").join("tasktwine");
        let plist_path = dir.0.join("agent.plist");
        write_executable(&plist_bin);
        write_launch_agent_plist(&plist_path, &plist_bin);
        write_executable(&fallback_bin);
        let path_env = OsString::from(bin_dir.as_os_str());
        assert_eq!(
            fallback::resolve_daemon_binary_with(
                None,
                Some(&plist_path),
                None,
                None,
                Some(&path_env),
            )
            .unwrap(),
            fallback_bin
        );
    }
}
