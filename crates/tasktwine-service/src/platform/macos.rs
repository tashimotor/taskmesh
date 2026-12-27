//! macOS implementation of the `tasktwine-service` platform facade.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use directories::BaseDirs;
use tasktwine_core::auth::TokenStore;
use tasktwine_core::config::{SnoozeSyncMode, SubtasksSqliteMode, TokenStoreKind};
use tasktwine_core::error::{Result, TaskTwineError};
use tasktwine_core::provider::TaskProvider;
use tasktwine_macos::launchd::{self, LAUNCH_AGENT_LABEL, LaunchAgentConfig};
use tasktwine_macos::permissions::{self, BinarySigningStatus};
use tasktwine_macos::{DaemonTrigger, KeychainTokenStore, MacEventWatcher};
use tasktwine_provider_apple::{AppleRemindersProvider, RemindersAuthStatus, SubtasksProbeStatus};
use tokio::sync::mpsc::UnboundedSender;

use super::{
    BinarySigningInfo, BundleInfoCheck, PermissionTarget, PlatformCapabilities,
    PlatformDaemonEvent, RemindersAccessState, ServiceStatusInfo, SubtasksProbeState,
    resolve_daemon_binary_inner,
};
use crate::paths::make_absolute_path;

const DAEMON_BIN_NAME: &str = "tasktwine";
const MISSING_BIN_HINT: &str = "; run './scripts/build-macos.sh --install' and try again";
const EXTRA_BIN_DIRS: [&str; 2] = ["/opt/homebrew/bin", "/usr/local/bin"];
const CONTROL_PROGRAM_PLACEHOLDER: &str = "/usr/local/bin/tasktwine";

#[derive(Clone)]
pub(crate) struct LocalProviderInner(Arc<AppleRemindersProvider>);

impl LocalProviderInner {
    pub(crate) fn as_task_provider(&self) -> Arc<dyn TaskProvider> {
        Arc::clone(&self.0) as Arc<dyn TaskProvider>
    }

    pub(crate) fn id(&self) -> &str {
        self.0.id()
    }

    pub(crate) fn is_within_echo_window(&self, window: Duration) -> bool {
        self.0.is_within_echo_window(window)
    }
}

pub(crate) struct EventWatcherInner {
    watcher: MacEventWatcher,
    bridge: Option<JoinHandle<()>>,
}

impl EventWatcherInner {
    pub(crate) fn stop(&mut self) {
        self.watcher.stop();
        if let Some(bridge) = self.bridge.take() {
            let _ = bridge.join();
        }
    }
}

impl Drop for EventWatcherInner {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) fn capabilities() -> PlatformCapabilities {
    PlatformCapabilities {
        supports_apple_reminders: true,
        supports_system_secret_store: true,
        supports_background_service: true,
        supports_code_signing_checks: true,
        supports_full_disk_access: true,
        system_secret_store_name: "macOS Keychain",
        service_manager_name: "LaunchAgent",
        file_manager_name: "Finder",
    }
}

pub(crate) fn default_token_store_kind() -> TokenStoreKind {
    TokenStoreKind::Keychain
}

pub(crate) fn create_system_token_store() -> Result<Arc<dyn TokenStore>> {
    Ok(Arc::new(KeychainTokenStore::new()))
}

pub(crate) fn read_plist_program_path(plist_path: &Path) -> Option<PathBuf> {
    launchd::read_installed_program_path(plist_path)
        .ok()
        .flatten()
}

fn default_plist_path() -> Option<PathBuf> {
    let base_dirs = BaseDirs::new()?;
    Some(
        base_dirs
            .home_dir()
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{LAUNCH_AGENT_LABEL}.plist")),
    )
}

pub(crate) fn resolve_daemon_binary(explicit_override: Option<&Path>) -> Result<PathBuf> {
    let plist_path = default_plist_path();
    let current_exe = std::env::current_exe().ok();
    let home_dir = BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf());
    let path_env = std::env::var_os("PATH");
    resolve_daemon_binary_with(
        explicit_override,
        plist_path.as_deref(),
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
    let extra_dirs: [PathBuf; 2] = EXTRA_BIN_DIRS.map(PathBuf::from);
    resolve_daemon_binary_inner(
        explicit_override,
        plist_path,
        current_exe,
        home_dir,
        path_env,
        &extra_dirs,
        read_plist_program_path,
        DAEMON_BIN_NAME,
        MISSING_BIN_HINT,
    )
}

fn build_control_launch_agent_config_with_home(
    home_dir: &Path,
    explicit_config: Option<&Path>,
) -> Result<(LaunchAgentConfig, Option<PathBuf>)> {
    let config_path = explicit_config.map(make_absolute_path).transpose()?;
    let mut cfg = LaunchAgentConfig::default_for_user_with_home(
        home_dir,
        PathBuf::from(CONTROL_PROGRAM_PLACEHOLDER),
        config_path,
    )?;
    let plist_program = read_plist_program_path(&cfg.plist_path);
    if let Some(ref program) = plist_program {
        cfg.program_path = program.clone();
    }
    Ok((cfg, plist_program))
}

fn build_control_launch_agent_config(
    explicit_config: Option<&Path>,
) -> Result<(LaunchAgentConfig, Option<PathBuf>)> {
    let base_dirs = BaseDirs::new().ok_or_else(|| {
        TaskTwineError::Config("could not resolve user home directory".to_string())
    })?;
    build_control_launch_agent_config_with_home(base_dirs.home_dir(), explicit_config)
}

pub(crate) fn service_install(
    explicit_config: Option<&Path>,
    daemon_binary: Option<&Path>,
) -> Result<PathBuf> {
    let program_path = resolve_daemon_binary(daemon_binary)?;
    let config_path = explicit_config.map(make_absolute_path).transpose()?;
    let cfg = LaunchAgentConfig::default_for_user(program_path, config_path)?;
    launchd::install(&cfg)?;
    Ok(cfg.plist_path)
}

pub(crate) fn service_uninstall(explicit_config: Option<&Path>) -> Result<()> {
    let (cfg, _) = build_control_launch_agent_config(explicit_config)?;
    launchd::uninstall(&cfg)
}

pub(crate) fn service_start(explicit_config: Option<&Path>) -> Result<()> {
    let (cfg, _) = build_control_launch_agent_config(explicit_config)?;
    launchd::start(&cfg)
}

pub(crate) fn service_stop(explicit_config: Option<&Path>) -> Result<()> {
    let (cfg, _) = build_control_launch_agent_config(explicit_config)?;
    launchd::stop(&cfg)
}

pub(crate) fn service_status(explicit_config: Option<&Path>) -> Result<ServiceStatusInfo> {
    let (cfg, plist_program) = build_control_launch_agent_config(explicit_config)?;
    let status = launchd::status(&cfg)?;
    let program_path = plist_program.or_else(|| resolve_daemon_binary(None).ok());
    Ok(ServiceStatusInfo {
        available: true,
        label: status.label,
        installed: status.installed,
        loaded: status.loaded,
        service_file_path: Some(cfg.plist_path),
        program_path,
        detail: status.detail,
    })
}

pub(crate) fn reveal_in_file_manager(path: &Path) -> Result<()> {
    permissions::reveal_in_finder(path)
}

pub(crate) fn open_permission_settings(target: PermissionTarget) -> Result<()> {
    match target {
        PermissionTarget::Reminders => permissions::open_reminders_settings(),
        PermissionTarget::FullDiskAccess => permissions::open_full_disk_access_settings(),
    }
}

pub(crate) fn inspect_binary_signing(path: &Path) -> BinarySigningInfo {
    map_signing_status(permissions::inspect_binary_signing(path))
}

fn map_signing_status(status: BinarySigningStatus) -> BinarySigningInfo {
    match status {
        BinarySigningStatus::Signed { summary } => BinarySigningInfo::Signed { summary },
        BinarySigningStatus::AdHoc => BinarySigningInfo::AdHoc,
        BinarySigningStatus::Unsigned => BinarySigningInfo::Unsigned,
        BinarySigningStatus::Unknown(detail) => BinarySigningInfo::Unknown(detail),
    }
}

pub(crate) fn has_embedded_info_plist(path: &Path) -> std::result::Result<bool, String> {
    permissions::has_embedded_info_plist(path)
}

pub(crate) fn enclosing_app_bundle(exe_path: &Path) -> Option<PathBuf> {
    permissions::enclosing_app_bundle(exe_path)
}

pub(crate) fn inspect_app_bundle_info_plist(exe_path: &Path) -> BundleInfoCheck {
    match permissions::inspect_app_bundle_info_plist(exe_path) {
        None => BundleInfoCheck::NotInBundle,
        Some(Ok(path)) => BundleInfoCheck::Present(path),
        Some(Err(reason)) => BundleInfoCheck::Missing(reason),
    }
}

pub(crate) fn reminders_access_state() -> RemindersAccessState {
    map_reminders_auth_status(tasktwine_provider_apple::reminders_authorization_status())
}

fn map_reminders_auth_status(status: RemindersAuthStatus) -> RemindersAccessState {
    match status {
        RemindersAuthStatus::FullAccess => RemindersAccessState::FullAccess,
        RemindersAuthStatus::Denied => RemindersAccessState::Denied,
        RemindersAuthStatus::Restricted => RemindersAccessState::Restricted,
        RemindersAuthStatus::WriteOnly => RemindersAccessState::WriteOnly,
        RemindersAuthStatus::NotDetermined => RemindersAccessState::NotDetermined,
        RemindersAuthStatus::Unknown(code) => RemindersAccessState::Unknown(code),
    }
}

pub(crate) fn probe_subtasks_state(stores_dir: Option<&Path>) -> SubtasksProbeState {
    map_subtasks_probe_status(tasktwine_provider_apple::probe_subtasks_status(stores_dir))
}

fn map_subtasks_probe_status(status: SubtasksProbeStatus) -> SubtasksProbeState {
    match status {
        SubtasksProbeStatus::Available { readable_dbs } => {
            SubtasksProbeState::Available { readable_dbs }
        }
        SubtasksProbeStatus::PermissionDenied { path, detail } => {
            SubtasksProbeState::PermissionDenied { path, detail }
        }
        SubtasksProbeStatus::Unavailable { detail } => SubtasksProbeState::Unavailable { detail },
    }
}

pub(crate) fn build_local_provider(
    subtasks_sqlite: SubtasksSqliteMode,
    snooze_sync_mode: SnoozeSyncMode,
) -> Option<LocalProviderInner> {
    Some(LocalProviderInner(Arc::new(AppleRemindersProvider::new(
        subtasks_sqlite,
        snooze_sync_mode,
    ))))
}

fn map_daemon_trigger(trigger: DaemonTrigger) -> PlatformDaemonEvent {
    match trigger {
        DaemonTrigger::AppleChanged => PlatformDaemonEvent::LocalStoreChanged,
        DaemonTrigger::SystemWake => PlatformDaemonEvent::SystemWake,
    }
}

pub(crate) fn start_event_watcher(
    sender: UnboundedSender<PlatformDaemonEvent>,
) -> Result<EventWatcherInner> {
    let (raw_tx, mut raw_rx) = tokio::sync::mpsc::unbounded_channel::<DaemonTrigger>();
    let watcher = MacEventWatcher::start(raw_tx)?;
    let bridge = match thread::Builder::new()
        .name("tasktwine-event-bridge".to_string())
        .spawn(move || {
            while let Some(trigger) = raw_rx.blocking_recv() {
                if sender.send(map_daemon_trigger(trigger)).is_err() {
                    break;
                }
            }
        }) {
        Ok(handle) => handle,
        Err(err) => {
            let mut watcher = watcher;
            watcher.stop();
            return Err(TaskTwineError::Io(err));
        }
    };
    Ok(EventWatcherInner {
        watcher,
        bridge: Some(bridge),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use uuid::Uuid;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("tasktwine-macos-facade-test-{}", Uuid::new_v4()));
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
    fn control_launch_agent_config_succeeds_without_daemon_binary() {
        let dir = TempDir::new();
        let (cfg, plist_program) =
            build_control_launch_agent_config_with_home(&dir.0, None).unwrap();
        assert_eq!(cfg.label, LAUNCH_AGENT_LABEL);
        assert_eq!(
            cfg.plist_path,
            dir.0
                .join("Library")
                .join("LaunchAgents")
                .join(format!("{LAUNCH_AGENT_LABEL}.plist"))
        );
        assert_eq!(plist_program, None);

        fs::create_dir_all(cfg.plist_path.parent().unwrap()).unwrap();
        let missing_bin = dir.0.join("deleted").join("tasktwine");
        fs::write(
            &cfg.plist_path,
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCH_AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>daemon</string>
    </array>
</dict>
</plist>
"#,
                missing_bin.display()
            ),
        )
        .unwrap();

        let (cfg_with_plist, reported) =
            build_control_launch_agent_config_with_home(&dir.0, None).unwrap();
        assert_eq!(cfg_with_plist.program_path, missing_bin);
        assert_eq!(reported, Some(missing_bin));
    }

    #[test]
    fn mappers_preserve_all_variants() {
        assert_eq!(
            map_daemon_trigger(DaemonTrigger::AppleChanged),
            PlatformDaemonEvent::LocalStoreChanged
        );
        assert_eq!(
            map_daemon_trigger(DaemonTrigger::SystemWake),
            PlatformDaemonEvent::SystemWake
        );
        assert_eq!(
            map_signing_status(BinarySigningStatus::AdHoc),
            BinarySigningInfo::AdHoc
        );
        assert_eq!(
            map_signing_status(BinarySigningStatus::Unsigned),
            BinarySigningInfo::Unsigned
        );
        assert_eq!(
            map_signing_status(BinarySigningStatus::Signed {
                summary: "Test Cert".to_string()
            }),
            BinarySigningInfo::Signed {
                summary: "Test Cert".to_string()
            }
        );
        assert_eq!(
            map_reminders_auth_status(RemindersAuthStatus::FullAccess),
            RemindersAccessState::FullAccess
        );
        assert_eq!(
            map_reminders_auth_status(RemindersAuthStatus::Unknown(42)),
            RemindersAccessState::Unknown(42)
        );
        assert_eq!(
            map_subtasks_probe_status(SubtasksProbeStatus::Available { readable_dbs: 2 }),
            SubtasksProbeState::Available { readable_dbs: 2 }
        );
        assert_eq!(
            map_subtasks_probe_status(SubtasksProbeStatus::PermissionDenied {
                path: PathBuf::from("/tmp/stores"),
                detail: "denied".to_string(),
            }),
            SubtasksProbeState::PermissionDenied {
                path: PathBuf::from("/tmp/stores"),
                detail: "denied".to_string(),
            }
        );
    }

    #[test]
    fn bundle_helpers_and_lazy_local_provider_avoid_tcc_prompts() {
        let dir = TempDir::new();
        let macos_dir = dir.0.join("TaskTwine.app").join("Contents").join("MacOS");
        fs::create_dir_all(&macos_dir).unwrap();
        let exe = macos_dir.join("TaskTwine");
        fs::write(&exe, b"").unwrap();

        assert_eq!(
            enclosing_app_bundle(&exe),
            Some(dir.0.join("TaskTwine.app"))
        );
        assert!(matches!(
            inspect_app_bundle_info_plist(&exe),
            BundleInfoCheck::Missing(_)
        ));
        let info_plist = dir
            .0
            .join("TaskTwine.app")
            .join("Contents")
            .join("Info.plist");
        fs::write(&info_plist, b"<plist/>").unwrap();
        assert_eq!(
            inspect_app_bundle_info_plist(&exe),
            BundleInfoCheck::Present(info_plist)
        );
        assert_eq!(
            inspect_app_bundle_info_plist(Path::new("/usr/local/bin/tasktwine")),
            BundleInfoCheck::NotInBundle
        );

        let handle =
            build_local_provider(SubtasksSqliteMode::Auto, SnoozeSyncMode::Reschedule).unwrap();
        assert_eq!(handle.id(), "apple");
        assert!(!handle.is_within_echo_window(Duration::from_secs(1)));
    }
}
