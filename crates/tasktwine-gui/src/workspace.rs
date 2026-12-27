//! Main GPUI workspace window shell, navigation sidebar, menus, and live refresh loop.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::{DialogButtonProps, DialogFooter, DialogId};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::select::{SearchableVec, Select, SelectItem, SelectState};
use gpui_kit::component::status_bar::StatusBar;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, TitleBar, WindowExt as _,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, ClickEvent, ClipboardItem, Context, Entity,
    FocusHandle, InteractiveElement as _, IntoElement, KeyBinding, Menu, MenuItem, MouseButton,
    OsAction, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, SystemMenuType, Task, Window, WindowBounds, WindowOptions, div,
    prelude::FluentBuilder as _, px, size,
};
use tasktwine_core::config::{
    AppConfig, ConflictPolicy, DEFAULT_GOOGLE_ACCOUNT, SnoozeSyncMode, SubtasksSqliteMode,
    TokenStoreKind,
};
use tasktwine_core::model::{SyncEvent, SyncReport, TriggerKind};
use tasktwine_core::store::SyncRunRecord;
use tasktwine_service::dashboard::{
    AppleAccountSnapshot, DashboardSnapshot, GUI_RECENT_RUNS_LIMIT, GoogleAccountSnapshot,
    LinkSnapshot, ServiceSnapshot, collect_snapshot_with_runs_limit, format_relative_time,
    refresh_live_state, should_show_apple_account,
};
use tasktwine_service::doctor::{DoctorRuntimeContext, run_doctor};
use tasktwine_service::lock::is_sync_busy_error;
use tasktwine_service::manage::{
    OAUTH_LOGIN_TIMEOUT, authorize_google_account, init_workspace, list_google_containers,
    load_or_init_empty, logout_google_account, remove_google_account, save_settings,
};
use tasktwine_service::paths::AppPaths;
use tasktwine_service::platform::{
    self, PermissionTarget, RemindersAccessState, SubtasksProbeState,
};
use tasktwine_service::service::{
    read_service_logs, service_install, service_start, service_status, service_stop,
    service_uninstall,
};
use tasktwine_service::sync::{SyncRequest, run_sync};
use tasktwine_service::tasks::{LinkTasksState, load_link_tasks};

use crate::modals::add_account::{open_add_account_dialog, open_import_client_secret_dialog};
use crate::modals::command_palette::open_command_palette;
use crate::modals::link_editor::{open_add_link_dialog, open_edit_link_dialog};
use crate::runtime::AppRuntime;
use crate::state::{
    OAuthPendingState, Route, SyncProgressState, TaskFilter, WorkspaceState,
    default_route_for_snapshot,
};
use crate::theme::{TaskTwinePalette, apply_theme};
use crate::views::account_view::{
    GoogleAccountDetails, RemoteListsState, load_google_account_details, render_apple_account_view,
    render_google_account_view,
};
use crate::views::doctor_view::{DoctorViewState, render_doctor_view};
use crate::views::link_view::{
    apply_sync_event, render_dry_run_card, render_link_workspace, render_sync_progress_banner,
};
use crate::views::onboarding_view::{OnboardingSigningStatus, render_onboarding_view};
use crate::views::service_view::{
    ServiceControlAction, ServiceLogTab, ServiceLogsState, render_service_logs_view,
};
use crate::views::settings_view::{
    ConflictPolicyOption, DeletePolicyOption, SettingsDraft, SettingsSyncState, SnoozeSyncOption,
    SubtasksModeOption, TokenStoreOption, conflict_policy_options, delete_policy_options,
    parse_and_validate_settings_draft, render_settings_view, snooze_sync_options,
    subtasks_mode_options, token_store_options,
};

const WINDOW_WIDTH: f32 = 1080.0;
const WINDOW_HEIGHT: f32 = 720.0;
const WINDOW_MIN_WIDTH: f32 = 860.0;
const WINDOW_MIN_HEIGHT: f32 = 560.0;
const SIDEBAR_WIDTH: f32 = 224.0;
const STATUS_BAR_HEIGHT: f32 = 26.0;
const LIVE_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const APP_ID: &str = "io.github.tashimotor.tasktwine";

const BRAND_MARK_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"><path d="M3 14c3.5 0 3.5-8 7-8s3.5 8 7 8"/><path d="M3 6c3.5 0 3.5 8 7 8s3.5-8 7-8" opacity="0.55"/></svg>"#;

gpui_kit::actions!(
    tasktwine,
    [
        Quit,
        CloseWindow,
        Refresh,
        SyncNow,
        OpenCommandPalette,
        OpenSettings,
    ]
);

/// Registers TaskTwine's global keyboard shortcuts.
pub fn register_keybindings(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-k", OpenCommandPalette, None),
        KeyBinding::new("cmd-r", Refresh, None),
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-q", Quit, None),
    ]);
}

/// Builds the native application menu bar.
pub fn app_menus() -> Vec<Menu> {
    use gpui_kit::component::input;

    vec![
        Menu::new("TaskTwine").items([
            MenuItem::action("Settings…", OpenSettings),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Quit TaskTwine", Quit),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", input::Undo, OsAction::Undo),
            MenuItem::os_action("Redo", input::Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", input::Cut, OsAction::Cut),
            MenuItem::os_action("Copy", input::Copy, OsAction::Copy),
            MenuItem::os_action("Paste", input::Paste, OsAction::Paste),
            MenuItem::os_action("Select All", input::SelectAll, OsAction::SelectAll),
        ]),
        Menu::new("View").items([
            MenuItem::action("Command Palette…", OpenCommandPalette),
            MenuItem::action("Refresh", Refresh),
            MenuItem::separator(),
            MenuItem::action("Close Window", CloseWindow),
        ]),
        Menu::new("Sync").items([MenuItem::action("Sync Now", SyncNow)]),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatusTone {
    Ok,
    Accent,
    Warn,
    Err,
    Subtle,
}

impl StatusTone {
    pub(crate) fn fg(self, palette: TaskTwinePalette) -> gpui_kit::Hsla {
        match self {
            Self::Ok => palette.status_ok_color(),
            Self::Accent => palette.status_accent_color(),
            Self::Warn => palette.status_warn_color(),
            Self::Err => palette.status_err_color(),
            Self::Subtle => palette.text_subtle_color(),
        }
    }

    pub(crate) fn bg(self, palette: TaskTwinePalette) -> gpui_kit::Hsla {
        match self {
            Self::Ok => palette.status_ok_bg_color(),
            Self::Accent => palette.status_accent_bg_color(),
            Self::Warn => palette.status_warn_bg_color(),
            Self::Err => palette.status_err_bg_color(),
            Self::Subtle => palette.element_bg_color(),
        }
    }

    fn dot(self, palette: TaskTwinePalette) -> gpui_kit::Hsla {
        match self {
            Self::Subtle => palette.dot_inactive_color(),
            _ => self.fg(palette),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MassDeleteTarget {
    All,
    Group(String),
}

#[derive(Debug, Clone)]
struct MassDeleteTargetItem {
    label: SharedString,
    value: MassDeleteTarget,
}

impl SelectItem for MassDeleteTargetItem {
    type Value = MassDeleteTarget;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }
}

/// Root workspace view hosting the titlebar, sidebar, banner slots, routed content, and statusbar.
pub struct WorkspaceView {
    pub state: WorkspaceState,
    pub runtime: AppRuntime,
    pub palette: TaskTwinePalette,
    pub focus_handle: FocusHandle,
    pub task_search_input: Entity<InputState>,
    pub command_palette_input: Entity<InputState>,
    pub log_filter_input: Entity<InputState>,
    pub log_filter: String,
    pub service_log_tab: ServiceLogTab,
    pub service_log_lines: usize,
    pub service_logs_state: ServiceLogsState,
    pub service_action_busy: bool,
    pub doctor_state: DoctorViewState,
    pub onboarding_step: usize,
    pub onboarding_signing_status: Option<OnboardingSigningStatus>,
    pub onboarding_initializing: bool,
    pub settings_poll_input: Entity<InputState>,
    pub settings_full_sync_input: Entity<InputState>,
    pub settings_debounce_input: Entity<InputState>,
    pub settings_max_deletes_input: Entity<InputState>,
    pub settings_max_ratio_input: Entity<InputState>,
    pub settings_conflict_select: Entity<SelectState<SearchableVec<ConflictPolicyOption>>>,
    pub settings_delete_select: Entity<SelectState<SearchableVec<DeletePolicyOption>>>,
    pub settings_snooze_select: Entity<SelectState<SearchableVec<SnoozeSyncOption>>>,
    pub settings_token_store_select: Entity<SelectState<SearchableVec<TokenStoreOption>>>,
    pub settings_subtasks_select: Entity<SelectState<SearchableVec<SubtasksModeOption>>>,
    pub settings_sync_state: SettingsSyncState,
    mass_delete_target_select: Entity<SelectState<SearchableVec<MassDeleteTargetItem>>>,
    pub collapsed_task_parents: HashSet<String>,
    pub expanded_sync_runs: HashSet<String>,
    pub last_dry_run_group_filter: Option<String>,
    pub google_account_details: HashMap<String, GoogleAccountDetails>,
    pub google_remote_lists: HashMap<String, RemoteListsState>,
    pub apple_remote_lists: RemoteListsState,
    initial_route_applied: bool,
    is_refreshing_live: bool,
    snapshot_generation: u64,
    tasks_generation: u64,
    oauth_generation: u64,
    account_details_generation: u64,
    doctor_generation: u64,
    service_logs_generation: u64,
    onboarding_signing_generation: u64,
    _appearance_subscription: Subscription,
    _search_subscription: Subscription,
    _log_filter_subscription: Subscription,
    _snapshot_task: Option<Task<()>>,
    _tasks_task: Option<Task<()>>,
    _sync_task: Option<Task<()>>,
    _sync_events_task: Option<Task<()>>,
    _oauth_task: Option<Task<()>>,
    _oauth_url_task: Option<Task<()>>,
    _account_details_task: Option<Task<()>>,
    _service_action_task: Option<Task<()>>,
    _doctor_task: Option<Task<()>>,
    _service_logs_task: Option<Task<()>>,
    _onboarding_signing_task: Option<Task<()>>,
    _onboarding_init_task: Option<Task<()>>,
    _settings_save_task: Option<Task<()>>,
    _live_refresh_task: Task<()>,
}

impl WorkspaceView {
    /// Returns the window options matching the TaskTwine desktop shell geometry.
    pub fn window_options(cx: &mut App) -> WindowOptions {
        let bounds = Bounds::centered(None, size(px(WINDOW_WIDTH), px(WINDOW_HEIGHT)), cx);
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(WINDOW_MIN_WIDTH), px(WINDOW_MIN_HEIGHT))),
            app_id: Some(APP_ID.to_string()),
            focus: true,
            show: true,
            ..TitleBar::window_options()
        }
    }

    /// Builds a new workspace view, applies system appearance, starts initial snapshot loading, and
    /// schedules the 5-second live refresh timer.
    pub fn new(
        paths: AppPaths,
        explicit_config: Option<PathBuf>,
        runtime: AppRuntime,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let palette = apply_theme(window.appearance(), cx);
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let appearance_subscription = cx.observe_window_appearance(window, |this, window, cx| {
            this.palette = apply_theme(window.appearance(), cx);
            cx.notify();
        });

        let task_search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search tasks, notes, schedules…"));
        let search_subscription = cx.subscribe(&task_search_input, |this, input, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.state.task_search = input.read(cx).value().to_string();
                cx.notify();
            }
        });

        let command_palette_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("Type a command, account, or link…"));
        let log_filter_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter log lines…"));
        let log_filter_subscription = cx.subscribe(&log_filter_input, |this, input, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.log_filter = input.read(cx).value().to_string();
                cx.notify();
            }
        });

        let default_draft = SettingsDraft::default();
        let initial_caps = platform::capabilities();
        let settings_poll_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(default_draft.poll_interval_secs.clone())
                .placeholder("180")
        });
        let settings_full_sync_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(default_draft.full_sync_interval_hours.clone())
                .placeholder("6")
        });
        let settings_debounce_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(default_draft.debounce_ms.clone())
                .placeholder("1500")
        });
        let settings_max_deletes_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(default_draft.max_deletes_per_cycle.clone())
                .placeholder("20")
        });
        let settings_max_ratio_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(default_draft.max_delete_ratio.clone())
                .placeholder("0.30")
        });
        let settings_conflict_select = cx.new(|cx| {
            let mut state = SelectState::new(
                SearchableVec::new(conflict_policy_options()),
                None,
                window,
                cx,
            );
            state.set_selected_value(&default_draft.conflict_policy, window, cx);
            state
        });
        let settings_delete_select = cx.new(|cx| {
            let mut state = SelectState::new(
                SearchableVec::new(delete_policy_options()),
                None,
                window,
                cx,
            );
            state.set_selected_value(&default_draft.delete_policy, window, cx);
            state
        });
        let settings_snooze_select = cx.new(|cx| {
            let mut state =
                SelectState::new(SearchableVec::new(snooze_sync_options()), None, window, cx);
            state.set_selected_value(&default_draft.snooze_sync_mode, window, cx);
            state
        });
        let settings_token_store_select = cx.new(|cx| {
            let mut state = SelectState::new(
                SearchableVec::new(token_store_options(
                    initial_caps.supports_system_secret_store,
                    initial_caps.system_secret_store_name,
                )),
                None,
                window,
                cx,
            );
            let default_store = if initial_caps.supports_system_secret_store {
                default_draft.token_store
            } else {
                TokenStoreKind::File
            };
            state.set_selected_value(&default_store, window, cx);
            state
        });
        let settings_subtasks_select = cx.new(|cx| {
            let mut state = SelectState::new(
                SearchableVec::new(subtasks_mode_options()),
                None,
                window,
                cx,
            );
            state.set_selected_value(&default_draft.subtasks_sqlite, window, cx);
            state
        });

        let mass_delete_target_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(Vec::<MassDeleteTargetItem>::new()),
                None,
                window,
                cx,
            )
        });

        let close_runtime = runtime.clone();
        window.on_window_should_close(cx, move |_window, _cx| {
            close_runtime.cancel_active_oauth();
            true
        });

        let live_refresh_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(LIVE_REFRESH_INTERVAL).await;
                let maybe_request = this
                    .update(cx, |view, _| {
                        if view.state.is_loading_snapshot || view.is_refreshing_live {
                            return None;
                        }
                        let previous = view.state.snapshot.clone()?;
                        view.is_refreshing_live = true;
                        let generation = view.snapshot_generation;
                        let paths = view.state.paths.clone();
                        let explicit_config = view.state.explicit_config.clone();
                        let rx = view
                            .runtime
                            .spawn_blocking(move || {
                                refresh_live_state(
                                    &paths,
                                    explicit_config.as_deref(),
                                    &previous,
                                    GUI_RECENT_RUNS_LIMIT,
                                )
                            })
                            .0;
                        Some((generation, rx))
                    })
                    .ok()
                    .flatten();

                let Some((generation, rx)) = maybe_request else {
                    if this.upgrade().is_none() {
                        break;
                    }
                    continue;
                };

                let next = rx.recv().await.ok();
                let alive = this
                    .update(cx, |view, cx| {
                        view.is_refreshing_live = false;
                        if view.snapshot_generation != generation {
                            return;
                        }
                        if let Some(snapshot) = next {
                            let prev_run = view
                                .state
                                .snapshot
                                .as_ref()
                                .and_then(|s| s.last_run.as_ref())
                                .map(|r| (r.id, r.finished_at));
                            let next_run =
                                snapshot.last_run.as_ref().map(|r| (r.id, r.finished_at));
                            let prev_route = view.state.route.clone();
                            view.settings_sync_state.on_snapshot(
                                snapshot.config_exists,
                                snapshot.config_error.is_some(),
                            );
                            view.state.reconcile_route(&snapshot);
                            view.state.capabilities = snapshot.capabilities;
                            view.state.snapshot = Some(snapshot);
                            if prev_run != next_run || prev_route != view.state.route {
                                view.reload_active_link_tasks(cx);
                            }
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        });

        let mut view = Self {
            state: WorkspaceState::new(paths, explicit_config),
            runtime,
            palette,
            focus_handle,
            task_search_input,
            command_palette_input,
            log_filter_input,
            log_filter: String::new(),
            service_log_tab: ServiceLogTab::AppLog,
            service_log_lines: 100,
            service_logs_state: ServiceLogsState::Idle,
            service_action_busy: false,
            doctor_state: DoctorViewState::Idle,
            onboarding_step: 0,
            onboarding_signing_status: None,
            onboarding_initializing: false,
            settings_poll_input,
            settings_full_sync_input,
            settings_debounce_input,
            settings_max_deletes_input,
            settings_max_ratio_input,
            settings_conflict_select,
            settings_delete_select,
            settings_snooze_select,
            settings_token_store_select,
            settings_subtasks_select,
            settings_sync_state: SettingsSyncState::default(),
            mass_delete_target_select,
            collapsed_task_parents: HashSet::new(),
            expanded_sync_runs: HashSet::new(),
            last_dry_run_group_filter: None,
            google_account_details: HashMap::new(),
            google_remote_lists: HashMap::new(),
            apple_remote_lists: RemoteListsState::Idle,
            initial_route_applied: false,
            is_refreshing_live: false,
            snapshot_generation: 0,
            tasks_generation: 0,
            oauth_generation: 0,
            account_details_generation: 0,
            doctor_generation: 0,
            service_logs_generation: 0,
            onboarding_signing_generation: 0,
            _appearance_subscription: appearance_subscription,
            _search_subscription: search_subscription,
            _log_filter_subscription: log_filter_subscription,
            _snapshot_task: None,
            _tasks_task: None,
            _sync_task: None,
            _sync_events_task: None,
            _oauth_task: None,
            _oauth_url_task: None,
            _account_details_task: None,
            _service_action_task: None,
            _doctor_task: None,
            _service_logs_task: None,
            _onboarding_signing_task: None,
            _onboarding_init_task: None,
            _settings_save_task: None,
            _live_refresh_task: live_refresh_task,
        };
        view.request_full_refresh(cx);
        view
    }

    /// Returns the active monospace font family for consistent code and counter alignment.
    pub(crate) fn mono_font(&self, cx: &mut Context<Self>) -> SharedString {
        cx.theme().mono_font_family.clone()
    }

    /// Triggers one full `collect_snapshot_with_runs_limit` load off the UI thread.
    pub fn request_full_refresh(&mut self, cx: &mut Context<Self>) {
        self.snapshot_generation = self.snapshot_generation.wrapping_add(1);
        let generation = self.snapshot_generation;
        self.state.is_loading_snapshot = true;
        let paths = self.state.paths.clone();
        let explicit_config = self.state.explicit_config.clone();
        let (rx, _handle) = self.runtime.spawn_blocking(move || {
            collect_snapshot_with_runs_limit(
                &paths,
                explicit_config.as_deref(),
                GUI_RECENT_RUNS_LIMIT,
            )
        });

        self._snapshot_task = Some(cx.spawn(async move |this, cx| {
            let result = rx.recv().await.ok();
            let _ = this.update(cx, |view, cx| {
                if view.snapshot_generation != generation {
                    return;
                }
                view.state.is_loading_snapshot = false;
                if let Some(snapshot) = result {
                    if !view.initial_route_applied {
                        view.state.route = default_route_for_snapshot(&snapshot);
                        view.initial_route_applied = true;
                    } else {
                        view.state.reconcile_route(&snapshot);
                    }
                    view.settings_sync_state
                        .on_snapshot(snapshot.config_exists, snapshot.config_error.is_some());
                    view.state.capabilities = snapshot.capabilities;
                    let valid_accounts: HashSet<&str> = snapshot
                        .google_accounts
                        .iter()
                        .map(|entry| entry.account.as_str())
                        .collect();
                    view.google_account_details
                        .retain(|account, _| valid_accounts.contains(account.as_str()));
                    view.google_remote_lists
                        .retain(|account, _| valid_accounts.contains(account.as_str()));
                    view.state.snapshot = Some(snapshot);
                    view.reload_active_link_tasks(cx);
                    match view.state.route.clone() {
                        Route::GoogleAccount { account } => {
                            view.reload_google_account_details(account, cx);
                        }
                        Route::Onboarding
                            if view.onboarding_signing_status.is_none()
                                && view.state.capabilities.supports_code_signing_checks =>
                        {
                            view.load_onboarding_signing_status(cx);
                        }
                        Route::ServiceLogs
                            if matches!(view.service_logs_state, ServiceLogsState::Idle) =>
                        {
                            view.reload_service_status_and_logs(cx);
                        }
                        _ => {}
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Reloads cached read-only tasks for the currently routed sync link without creating a DB.
    pub fn reload_active_link_tasks(&mut self, cx: &mut Context<Self>) {
        let Route::Link { group_id } = &self.state.route else {
            return;
        };
        let group_id = group_id.clone();
        self.tasks_generation = self.tasks_generation.wrapping_add(1);
        let generation = self.tasks_generation;
        let state_db_path = self.state.paths.state_db_path.clone();
        let (rx, _handle) = self
            .runtime
            .spawn_blocking(move || load_link_tasks(&state_db_path, &group_id));

        self._tasks_task = Some(cx.spawn(async move |this, cx| {
            let result = rx.recv().await.ok();
            let _ = this.update(cx, |view, cx| {
                if view.tasks_generation != generation {
                    return;
                }
                if let Some(tasks_state) = result {
                    if let Some(selected_id) = view.state.selected_task_id.as_deref() {
                        let still_exists = matches!(
                            &tasks_state,
                            LinkTasksState::Ready(snap)
                                if snap.rows.iter().any(|row| row.task.id == selected_id)
                        );
                        if !still_exists {
                            view.state.selected_task_id = None;
                        }
                    }
                    view.state.link_tasks = Some(tasks_state);
                    cx.notify();
                }
            });
        }));
    }

    /// Toggles collapse state for a parent task row in the unfiltered task tree.
    pub fn toggle_task_parent_expanded(&mut self, task_id: String, cx: &mut Context<Self>) {
        if !self.collapsed_task_parents.remove(&task_id) {
            self.collapsed_task_parents.insert(task_id);
        }
        cx.notify();
    }

    /// Toggles warning/error detail expansion for a sync run history row.
    pub fn toggle_sync_run_expanded(&mut self, run_key: String, cx: &mut Context<Self>) {
        if !self.expanded_sync_runs.remove(&run_key) {
            self.expanded_sync_runs.insert(run_key);
        }
        cx.notify();
    }

    /// Clears the search box and restores the `All` task status filter.
    pub fn reset_task_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.task_filter = TaskFilter::All;
        self.state.task_search.clear();
        self.task_search_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        cx.notify();
    }

    /// Opens the Add Account modal dialog.
    pub fn open_add_account_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        open_add_account_dialog(self, window, cx);
    }

    /// Opens the Add Sync Link modal dialog.
    pub fn open_add_link_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        open_add_link_dialog(self, window, cx);
    }

    /// Opens the Edit Sync Link modal dialog for `group_id`.
    pub fn open_edit_link_dialog(
        &mut self,
        group_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        open_edit_link_dialog(self, group_id, window, cx);
    }

    /// Opens the Import `client_secret.json` dialog for `account`.
    pub fn open_import_client_secret_dialog(
        &mut self,
        account: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        open_import_client_secret_dialog(self, &account, window, cx);
    }

    /// Navigates to `route`, loading route-specific metadata on demand.
    pub(crate) fn open_route(&mut self, route: Route, cx: &mut Context<Self>) {
        self.navigate(route, None, cx);
    }

    /// Navigates to `route` with window access so persistent settings inputs can sync immediately.
    pub(crate) fn open_route_with_window(
        &mut self,
        route: Route,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.navigate(route, Some(window), cx);
    }

    /// Opens the `⌘K` command palette modal using the persistent workspace input state.
    pub fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        open_command_palette(self, window, cx);
    }

    /// Executes the full structured `doctor` audit on the background Tokio runtime.
    pub fn run_doctor_diagnostics(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.start_doctor_diagnostics(cx);
    }

    fn start_doctor_diagnostics(&mut self, cx: &mut Context<Self>) {
        if matches!(self.doctor_state, DoctorViewState::Running) {
            return;
        }
        self.doctor_generation = self.doctor_generation.wrapping_add(1);
        let generation = self.doctor_generation;
        self.doctor_state = DoctorViewState::Running;
        let paths = self.state.paths.clone();
        let (rx, _handle) = self
            .runtime
            .spawn_future(async move { run_doctor(&paths, DoctorRuntimeContext::Gui).await });

        self._doctor_task = Some(cx.spawn(async move |this, cx| {
            let outcome = rx.recv().await.ok();
            let _ = this.update(cx, |view, cx| {
                if view.doctor_generation != generation {
                    return;
                }
                if let Some(report) = outcome {
                    view.doctor_state = DoctorViewState::Ready(report);
                } else {
                    view.doctor_state = DoctorViewState::Idle;
                    view.state.error_banner =
                        Some("Diagnostics task terminated unexpectedly.".to_string());
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Loads background service status, resolved daemon binary path, and log tails locally.
    pub fn reload_service_status_and_logs(&mut self, cx: &mut Context<Self>) {
        self.service_logs_generation = self.service_logs_generation.wrapping_add(1);
        let generation = self.service_logs_generation;
        if !matches!(self.service_logs_state, ServiceLogsState::Ready { .. }) {
            self.service_logs_state = ServiceLogsState::Loading;
        }
        let explicit_config = self.state.explicit_config.clone();
        let log_dir = self.state.paths.log_dir.clone();
        let max_lines = self.service_log_lines;
        let supports_service = self.state.capabilities.supports_background_service;

        let (rx, _handle) = self.runtime.spawn_blocking(move || {
            let (status, status_error) = if supports_service {
                match service_status(explicit_config.as_deref()) {
                    Ok(info) => (Some(info), None),
                    Err(err) => (None, Some(err.to_string())),
                }
            } else {
                (None, None)
            };
            let daemon_binary = supports_service
                .then(|| platform::resolve_daemon_binary(None).ok())
                .flatten();
            let logs = read_service_logs(&log_dir, max_lines);
            (status, status_error, daemon_binary, logs)
        });

        self._service_logs_task = Some(cx.spawn(async move |this, cx| {
            let outcome = rx.recv().await.ok();
            let _ = this.update(cx, |view, cx| {
                if view.service_logs_generation != generation {
                    return;
                }
                match outcome {
                    Some((status, status_error, daemon_binary, Ok(logs))) => {
                        view.service_logs_state = ServiceLogsState::Ready {
                            status,
                            status_error,
                            daemon_binary,
                            logs,
                        };
                    }
                    Some((_, _, _, Err(err))) => {
                        view.service_logs_state = ServiceLogsState::Error(err.to_string());
                    }
                    None => {
                        view.service_logs_state = ServiceLogsState::Error(
                            "Log reader task terminated unexpectedly.".to_string(),
                        );
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Runs a platform-gated background service lifecycle command on the Tokio blocking pool.
    pub fn perform_service_action(
        &mut self,
        action: ServiceControlAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.state.capabilities.supports_background_service {
            window.push_notification(
                Notification::warning("Background service management is not supported here."),
                cx,
            );
            return;
        }
        if self.service_action_busy {
            return;
        }
        self.service_action_busy = true;
        cx.notify();

        let explicit_config = self.state.explicit_config.clone();
        let (rx, _handle) = self.runtime.spawn_blocking(move || match action {
            ServiceControlAction::Install => service_install(explicit_config.as_deref(), None)
                .map(|path| format!("Installed and started service ({}).", path.display())),
            ServiceControlAction::Start => service_start(explicit_config.as_deref())
                .map(|()| "Background service started.".to_string()),
            ServiceControlAction::Restart => service_start(explicit_config.as_deref())
                .map(|()| "Background service restarted.".to_string()),
            ServiceControlAction::Stop => service_stop(explicit_config.as_deref())
                .map(|()| "Background service stopped.".to_string()),
            ServiceControlAction::Uninstall => service_uninstall(explicit_config.as_deref())
                .map(|()| "Background service uninstalled.".to_string()),
        });

        self._service_action_task = Some(cx.spawn_in(window, async move |this, cx| {
            let outcome = rx.recv().await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.service_action_busy = false;
                match outcome {
                    Ok(Ok(message)) => {
                        window.push_notification(Notification::success(message), cx);
                        view.reload_service_status_and_logs(cx);
                        view.request_full_refresh(cx);
                    }
                    Ok(Err(err)) => {
                        window.push_notification(
                            Notification::error(format!("Service action failed: {err}")),
                            cx,
                        );
                    }
                    Err(_) => {
                        window.push_notification(
                            Notification::error("Service action task terminated unexpectedly."),
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        }));
    }

    /// Asks for confirmation before uninstalling the background service definition.
    pub fn confirm_uninstall_service(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view_weak = cx.entity().downgrade();
        let service_name = self.state.capabilities.service_manager_name;
        window.open_alert_dialog(cx, move |alert, _, _| {
            let view_weak = view_weak.clone();
            alert
                .title(format!("Uninstall {service_name}?"))
                .description(
                    "The background service definition will be stopped and removed. Configuration and state files stay intact.",
                )
                .button_props(
                    DialogButtonProps::default()
                        .show_cancel(true)
                        .cancel_text("Cancel")
                        .ok_text("Uninstall")
                        .ok_variant(ButtonVariant::Danger)
                        .on_ok(move |_, window, cx| {
                            if let Some(view) = view_weak.upgrade() {
                                view.update(cx, |ws, cx| {
                                    ws.perform_service_action(
                                        ServiceControlAction::Uninstall,
                                        window,
                                        cx,
                                    );
                                });
                            }
                            true
                        }),
                )
        });
    }

    /// Loads saved settings from `config.toml` into the persistent Settings form controls.
    pub fn load_settings_from_disk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.state.paths.config_path.exists() {
            self.settings_sync_state.mark_load_failed(None);
            self.request_full_refresh(cx);
            cx.notify();
            return;
        }
        let config = match AppConfig::load_from_path(&self.state.paths.config_path) {
            Ok(config) => config,
            Err(err) => {
                self.settings_sync_state
                    .mark_load_failed(Some(format!("config.toml is invalid: {err}")));
                self.request_full_refresh(cx);
                cx.notify();
                return;
            }
        };
        let draft = SettingsDraft::from_config(&config);
        self.apply_settings_draft(&draft, window, cx);
        self.settings_sync_state.mark_loaded();
        cx.notify();
    }

    fn apply_settings_draft(
        &mut self,
        draft: &SettingsDraft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings_poll_input.update(cx, |input, cx| {
            input.set_value(draft.poll_interval_secs.clone(), window, cx);
        });
        self.settings_full_sync_input.update(cx, |input, cx| {
            input.set_value(draft.full_sync_interval_hours.clone(), window, cx);
        });
        self.settings_debounce_input.update(cx, |input, cx| {
            input.set_value(draft.debounce_ms.clone(), window, cx);
        });
        self.settings_max_deletes_input.update(cx, |input, cx| {
            input.set_value(draft.max_deletes_per_cycle.clone(), window, cx);
        });
        self.settings_max_ratio_input.update(cx, |input, cx| {
            input.set_value(draft.max_delete_ratio.clone(), window, cx);
        });
        self.settings_conflict_select.update(cx, |select, cx| {
            select.set_selected_value(&draft.conflict_policy, window, cx);
        });
        self.settings_delete_select.update(cx, |select, cx| {
            select.set_selected_value(&draft.delete_policy, window, cx);
        });
        self.settings_snooze_select.update(cx, |select, cx| {
            select.set_selected_value(&draft.snooze_sync_mode, window, cx);
        });
        let token_store_value = if self.state.capabilities.supports_system_secret_store {
            draft.token_store
        } else {
            TokenStoreKind::File
        };
        self.settings_token_store_select.update(cx, |select, cx| {
            select.set_selected_value(&token_store_value, window, cx);
        });
        self.settings_subtasks_select.update(cx, |select, cx| {
            select.set_selected_value(&draft.subtasks_sqlite, window, cx);
        });
    }

    /// Validates all Settings inputs and saves valid changes atomically without overwriting corrupt configs.
    pub fn save_settings_from_ui(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(snapshot) = self.state.snapshot.as_ref() else {
            return;
        };
        let has_config_error = snapshot.config_error.is_some();
        if self
            .settings_sync_state
            .is_read_only(true, snapshot.config_exists, has_config_error)
        {
            if !self.settings_sync_state.saving {
                let message = if self.settings_sync_state.needs_reload(
                    true,
                    snapshot.config_exists,
                    has_config_error,
                ) {
                    "Reload config.toml before saving settings."
                } else {
                    "Settings are read-only while config.toml is missing or invalid."
                };
                window.push_notification(Notification::warning(message), cx);
            }
            return;
        }

        let draft = SettingsDraft {
            poll_interval_secs: self.settings_poll_input.read(cx).value().to_string(),
            full_sync_interval_hours: self.settings_full_sync_input.read(cx).value().to_string(),
            debounce_ms: self.settings_debounce_input.read(cx).value().to_string(),
            conflict_policy: self
                .settings_conflict_select
                .read(cx)
                .selected_value()
                .copied()
                .unwrap_or_default(),
            delete_policy: self
                .settings_delete_select
                .read(cx)
                .selected_value()
                .copied()
                .unwrap_or_default(),
            max_deletes_per_cycle: self.settings_max_deletes_input.read(cx).value().to_string(),
            max_delete_ratio: self.settings_max_ratio_input.read(cx).value().to_string(),
            snooze_sync_mode: self
                .settings_snooze_select
                .read(cx)
                .selected_value()
                .copied()
                .unwrap_or_default(),
            token_store: if self.state.capabilities.supports_system_secret_store {
                self.settings_token_store_select
                    .read(cx)
                    .selected_value()
                    .copied()
                    .unwrap_or_else(platform::default_token_store_kind)
            } else {
                TokenStoreKind::File
            },
            subtasks_sqlite: self
                .settings_subtasks_select
                .read(cx)
                .selected_value()
                .copied()
                .unwrap_or_default(),
        };

        let (sync, security, apple) = match parse_and_validate_settings_draft(&draft) {
            Ok(parsed) => parsed,
            Err(err) => {
                self.settings_sync_state.validation_error = Some(err.clone());
                window.push_notification(Notification::error(err), cx);
                cx.notify();
                return;
            }
        };

        self.settings_sync_state.validation_error = None;
        self.settings_sync_state.saving = true;
        let paths = self.state.paths.clone();
        let apple_opt = self
            .state
            .capabilities
            .supports_apple_reminders
            .then_some(apple);
        let (rx, _handle) = self
            .runtime
            .spawn_blocking(move || save_settings(&paths, sync, security, apple_opt));

        self._settings_save_task = Some(cx.spawn_in(window, async move |this, cx| {
            let outcome = rx.recv().await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.settings_sync_state.saving = false;
                match outcome {
                    Ok(Ok(_)) => {
                        view.notify_config_changed("Settings saved.", window, cx);
                        view.request_full_refresh(cx);
                    }
                    Ok(Err(err)) => {
                        let detail = err.to_string();
                        view.settings_sync_state.validation_error = Some(detail.clone());
                        window.push_notification(
                            Notification::error(format!("Failed to save settings: {detail}")),
                            cx,
                        );
                    }
                    Err(_) => {
                        let detail = "Settings save task terminated unexpectedly.".to_string();
                        view.settings_sync_state.validation_error = Some(detail.clone());
                        window.push_notification(Notification::error(detail), cx);
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Loads code-signing metadata lazily for the Setup Wizard's first step.
    pub fn load_onboarding_signing_status(&mut self, cx: &mut Context<Self>) {
        if !self.state.capabilities.supports_code_signing_checks {
            return;
        }
        self.onboarding_signing_generation = self.onboarding_signing_generation.wrapping_add(1);
        let generation = self.onboarding_signing_generation;

        let (rx, _handle) = self.runtime.spawn_blocking(|| {
            let exe = std::env::current_exe().ok();
            let gui_signing = exe
                .as_deref()
                .map(platform::inspect_binary_signing)
                .unwrap_or(platform::BinarySigningInfo::Unknown(
                    "executable path unavailable".to_string(),
                ));
            let bundle_path = exe
                .as_deref()
                .and_then(platform::enclosing_app_bundle)
                .map(|p| p.display().to_string());
            let daemon_bin = platform::resolve_daemon_binary(None).ok();
            let daemon_found = daemon_bin.is_some();
            let daemon_signing = daemon_bin.as_deref().map(platform::inspect_binary_signing);
            OnboardingSigningStatus {
                gui_signing,
                daemon_signing,
                daemon_found,
                bundle_path,
            }
        });

        self._onboarding_signing_task = Some(cx.spawn(async move |this, cx| {
            let outcome = rx.recv().await.ok();
            let _ = this.update(cx, |view, cx| {
                if view.onboarding_signing_generation != generation {
                    return;
                }
                if let Some(status) = outcome {
                    view.onboarding_signing_status = Some(status);
                    cx.notify();
                }
            });
        }));
    }

    /// Creates initial `config.toml` and workspace directories from Step 1 of the Setup Wizard.
    pub fn initialize_workspace_from_onboarding(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.onboarding_initializing {
            return;
        }
        self.onboarding_initializing = true;
        cx.notify();

        let paths = self.state.paths.clone();
        let (rx, _handle) = self.runtime.spawn_blocking(move || {
            init_workspace(&paths, DEFAULT_GOOGLE_ACCOUNT, None, false, true)
        });

        self._onboarding_init_task = Some(cx.spawn_in(window, async move |this, cx| {
            let outcome = rx.recv().await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.onboarding_initializing = false;
                match outcome {
                    Ok(Ok(info)) => {
                        let msg = if info.config_created {
                            format!("Initialized workspace at {}.", info.config_path.display())
                        } else {
                            format!(
                                "Workspace already exists at {}.",
                                info.config_path.display()
                            )
                        };
                        window.push_notification(Notification::success(msg), cx);
                        view.load_settings_from_disk(window, cx);
                        view.request_full_refresh(cx);
                    }
                    Ok(Err(err)) => {
                        window.push_notification(
                            Notification::error(format!("Failed to initialize workspace: {err}")),
                            cx,
                        );
                    }
                    Err(_) => {
                        window.push_notification(
                            Notification::error(
                                "Workspace initialization task terminated unexpectedly.",
                            ),
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        }));
    }

    /// Loads non-secret credential, token expiry, and endpoint metadata for `account`.
    pub fn reload_google_account_details(&mut self, account: String, cx: &mut Context<Self>) {
        self.account_details_generation = self.account_details_generation.wrapping_add(1);
        let generation = self.account_details_generation;
        let paths = self.state.paths.clone();
        let account_task = account.clone();
        let (rx, _handle) = self
            .runtime
            .spawn_blocking(move || load_google_account_details(&paths, &account_task));

        self._account_details_task = Some(cx.spawn(async move |this, cx| {
            let result = rx.recv().await.ok();
            let _ = this.update(cx, |view, cx| {
                if view.account_details_generation != generation {
                    return;
                }
                if let Some(details) = result {
                    view.google_account_details.insert(account, details);
                    cx.notify();
                }
            });
        }));
    }

    /// Launches non-blocking Google OAuth 2.0 PKCE authorization on the background Tokio runtime.
    pub fn start_google_oauth(
        &mut self,
        account: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.oauth_pending.is_some() {
            window.push_notification(
                Notification::warning("Another Google sign-in is already waiting for completion."),
                cx,
            );
            return;
        }

        self.oauth_generation = self.oauth_generation.wrapping_add(1);
        let generation = self.oauth_generation;
        let paths = self.state.paths.clone();
        let account_task = account.clone();
        let (url_tx, url_rx) = async_channel::bounded::<String>(1);

        let (result_rx, handle) = self.runtime.spawn_future(async move {
            authorize_google_account(&paths, &account_task, OAUTH_LOGIN_TIMEOUT, move |url| {
                let _ = url_tx.try_send(url.to_string());
                Ok(())
            })
            .await
        });

        self.runtime.set_active_oauth(Some(handle.clone()));
        self.state.oauth_pending = Some(OAuthPendingState {
            account: account.clone(),
            authorization_url: None,
            started_at: Utc::now(),
            handle,
        });
        self.state.error_banner = None;

        self._oauth_url_task = Some(cx.spawn(async move |this, cx| {
            if let Ok(url) = url_rx.recv().await {
                let _ = this.update(cx, |view, cx| {
                    if view.oauth_generation != generation {
                        return;
                    }
                    if let Some(pending) = view.state.oauth_pending.as_mut() {
                        pending.authorization_url = Some(url.clone());
                    }
                    cx.open_url(&url);
                    cx.notify();
                });
            }
        }));

        let account_done = account.clone();
        self._oauth_task = Some(cx.spawn_in(window, async move |this, cx| {
            let outcome = result_rx.recv().await;
            let _ = this.update_in(cx, |view, window, cx| {
                if view.oauth_generation != generation {
                    return;
                }
                view.state.oauth_pending = None;
                view.runtime.set_active_oauth(None);
                view._oauth_url_task = None;

                match outcome {
                    Ok(Ok(summary)) => {
                        let refresh_note = if summary.has_refresh_token {
                            "refresh token stored"
                        } else {
                            "no refresh token returned"
                        };
                        window.push_notification(
                            Notification::success(format!(
                                "Authorized google:{} ({refresh_note}).",
                                summary.account
                            )),
                            cx,
                        );
                        view.reload_google_account_details(summary.account, cx);
                        view.request_full_refresh(cx);
                    }
                    Ok(Err(err)) => {
                        let detail = err.to_string();
                        view.state.error_banner = Some(detail.clone());
                        window.push_notification(
                            Notification::error(format!(
                                "OAuth sign-in failed for google:{account_done}: {detail}"
                            )),
                            cx,
                        );
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        }));

        cx.notify();
    }

    fn cancel_active_oauth_internal(&mut self) {
        self.oauth_generation = self.oauth_generation.wrapping_add(1);
        self.state.oauth_pending = None;
        self._oauth_task = None;
        self._oauth_url_task = None;
        self.runtime.cancel_active_oauth();
    }

    /// Cancels an active Google OAuth authorization flow and aborts its background Tokio task.
    pub fn cancel_google_oauth(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_active_oauth_internal();
        window.push_notification(Notification::info("Google sign-in cancelled."), cx);
        cx.notify();
    }

    /// Copies only the pending OAuth authorization URL to the system clipboard.
    pub fn copy_oauth_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(url) = self
            .state
            .oauth_pending
            .as_ref()
            .and_then(|pending| pending.authorization_url.clone())
        else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(url));
        window.push_notification(Notification::info("Authorization URL copied."), cx);
    }

    /// Fetches remote Google Tasks lists for `account` on the background Tokio runtime.
    pub fn load_google_remote_lists(
        &mut self,
        account: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.google_remote_lists
            .insert(account.clone(), RemoteListsState::Loading);
        cx.notify();

        let paths = self.state.paths.clone();
        let account_task = account.clone();
        let (rx, _handle) = self
            .runtime
            .spawn_future(async move { list_google_containers(&paths, &account_task).await });

        cx.spawn_in(window, async move |this, cx| {
            let outcome = rx.recv().await;
            let _ = this.update_in(cx, |view, window, cx| {
                match outcome {
                    Ok(Ok(lists)) => {
                        let count = lists.len();
                        view.google_remote_lists
                            .insert(account.clone(), RemoteListsState::Loaded(lists));
                        window.push_notification(
                            Notification::info(format!(
                                "Loaded {count} list{} for google:{account}.",
                                if count == 1 { "" } else { "s" }
                            )),
                            cx,
                        );
                    }
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        view.google_remote_lists
                            .insert(account.clone(), RemoteListsState::Error(msg.clone()));
                        window.push_notification(
                            Notification::error(format!(
                                "Failed to load lists for google:{account}: {msg}"
                            )),
                            cx,
                        );
                    }
                    Err(_) => {
                        view.google_remote_lists.insert(
                            account,
                            RemoteListsState::Error(
                                "Remote list loading task terminated unexpectedly.".to_string(),
                            ),
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Confirms and deletes the stored OAuth token for `account`.
    pub fn confirm_logout_google_account(
        &mut self,
        account: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths = self.state.paths.clone();
        let runtime = self.runtime.clone();
        let view_weak = cx.entity().downgrade();

        window.open_alert_dialog(cx, move |alert, _, _| {
            let account_title = account.clone();
            let account_ok = account.clone();
            let paths = paths.clone();
            let runtime = runtime.clone();
            let view_weak = view_weak.clone();

            alert
                .title(format!("Log out of google:{account_title}?"))
                .description(
                    "The stored OAuth token will be deleted. Client credentials and sync links remain unchanged.",
                )
                .button_props(
                    DialogButtonProps::default()
                        .show_cancel(true)
                        .cancel_text("Cancel")
                        .ok_text("Log out")
                        .ok_variant(ButtonVariant::Danger)
                        .on_ok(move |_, window, cx| {
                    let paths = paths.clone();
                    let account_task = account_ok.clone();
                    let (rx, _handle) =
                        runtime.spawn_blocking(move || logout_google_account(&paths, &account_task));
                    let view_weak = view_weak.clone();
                    let account_done = account_ok.clone();

                    window
                        .spawn(cx, async move |cx| {
                            let outcome = rx.recv().await;
                            let _ = cx.update(|window, cx| match outcome {
                                Ok(Ok(())) => {
                                    if let Some(view) = view_weak.upgrade() {
                                        view.update(cx, |ws, cx| {
                                            ws.notify_config_changed(
                                                format!("Logged out of google:{account_done}."),
                                                window,
                                                cx,
                                            );
                                            ws.reload_google_account_details(account_done, cx);
                                            ws.request_full_refresh(cx);
                                        });
                                    }
                                }
                                Ok(Err(err)) => {
                                    window.push_notification(
                                        Notification::error(format!("Log out failed: {err}")),
                                        cx,
                                    );
                                }
                                Err(_) => {
                                    window.push_notification(
                                        Notification::error(
                                            "Log out task terminated unexpectedly.",
                                        ),
                                        cx,
                                    );
                                }
                            });
                        })
                        .detach();
                    true
                }))
        });
    }

    /// Opens the confirmation dialog to remove a Google account with optional credential purging.
    pub fn confirm_remove_google_account(
        &mut self,
        account: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let linking_groups: Vec<String> = self
            .state
            .snapshot
            .as_ref()
            .map(|s| {
                let prefix = format!("google:{account} [");
                s.links
                    .iter()
                    .filter(|link| link.endpoints.iter().any(|ep| ep.starts_with(&prefix)))
                    .map(|link| link.id.clone())
                    .collect()
            })
            .unwrap_or_default();
        let other_accounts_exist = self.state.snapshot.as_ref().is_some_and(|s| {
            s.google_accounts
                .iter()
                .any(|entry| entry.account != account)
        });

        let palette = self.palette;
        let paths = self.state.paths.clone();
        let runtime = self.runtime.clone();
        let view_weak = cx.entity().downgrade();
        let body = cx.new(|_| RemoveAccountDialogBody {
            palette,
            account: account.clone(),
            linking_groups: linking_groups.clone(),
            other_accounts_exist,
            purge_secrets: false,
            submitting: false,
            error: None,
        });
        let dialog_id_slot: Rc<Cell<Option<DialogId>>> = Rc::new(Cell::new(None));
        let title_account = account.clone();
        let blocked_by_links = !linking_groups.is_empty();
        let body_submit = body.clone();
        let dialog_id_for_ok = dialog_id_slot.clone();
        let on_ok: DialogSubmitFn = Rc::new(move |_, window, cx| {
            if blocked_by_links {
                body_submit.update(cx, |state, cx| {
                    state.error =
                        Some("Remove or edit the sync links using this account first.".to_string());
                    cx.notify();
                });
                return false;
            }
            let (submitting, purge_secrets, account) = {
                let state = body_submit.read(cx);
                (state.submitting, state.purge_secrets, state.account.clone())
            };
            if submitting {
                return false;
            }
            body_submit.update(cx, |state, cx| {
                state.submitting = true;
                state.error = None;
                cx.notify();
            });

            let dialog_id_done = dialog_id_for_ok.clone();
            let paths = paths.clone();
            let account_task = account.clone();
            let (rx, _handle) = runtime.spawn_blocking(move || {
                remove_google_account(&paths, &account_task, purge_secrets)
            });
            let body_done = body_submit.clone();
            let view_weak = view_weak.clone();

            window
                .spawn(cx, async move |cx| {
                    let outcome = rx.recv().await;
                    let _ = cx.update(|window, cx| match outcome {
                        Ok(Ok(result)) => {
                            close_dialog_by_slot(&dialog_id_done, window, cx);
                            let mut notes = Vec::new();
                            if result.removed_token {
                                notes.push("token removed");
                            }
                            if result.removed_client_credentials {
                                notes.push("client credentials purged");
                            }
                            if result.preserved_shared_default {
                                notes.push("shared 'default' credentials preserved");
                            }
                            let detail = if notes.is_empty() {
                                format!("Removed google:{account}.")
                            } else {
                                format!("Removed google:{account} ({}).", notes.join(", "))
                            };
                            if let Some(view) = view_weak.upgrade() {
                                view.update(cx, |ws, cx| {
                                    if ws
                                        .state
                                        .oauth_pending
                                        .as_ref()
                                        .is_some_and(|pending| pending.account == account)
                                    {
                                        ws.cancel_active_oauth_internal();
                                    }
                                    ws.google_account_details.remove(&account);
                                    ws.google_remote_lists.remove(&account);
                                    ws.notify_config_changed(detail, window, cx);
                                    ws.request_full_refresh(cx);
                                });
                            }
                        }
                        Ok(Err(err)) => {
                            body_done.update(cx, |state, cx| {
                                state.submitting = false;
                                state.error = Some(err.to_string());
                                cx.notify();
                            });
                        }
                        Err(_) => {
                            body_done.update(cx, |state, cx| {
                                state.submitting = false;
                                state.error = Some(
                                    "Remove account task terminated unexpectedly.".to_string(),
                                );
                                cx.notify();
                            });
                        }
                    });
                })
                .detach();
            false
        });
        let footer = cx.new(|cx| {
            ModalFooter::new(
                body.clone(),
                dialog_id_slot.clone(),
                "remove-acct-cancel",
                "remove-acct-confirm",
                ButtonVariant::Danger,
                |state| {
                    let blocked = !state.linking_groups.is_empty();
                    let label = if state.submitting {
                        "Removing…"
                    } else {
                        "Remove account"
                    };
                    (SharedString::from(label), blocked || state.submitting)
                },
                on_ok.clone(),
                None,
                cx,
            )
        });
        let body_for_render = body.clone();
        let footer_for_render = footer.clone();

        let dialog_id = window.open_dialog(cx, move |dialog, _window, _cx| {
            let on_ok = on_ok.clone();
            dialog
                .width(px(460.))
                .overlay_closable(false)
                .title(format!("Remove google:{title_account}?"))
                .child(body_for_render.clone())
                .footer(footer_for_render.clone())
                .on_ok(move |ev, window, cx| on_ok(ev, window, cx))
        });
        dialog_id_slot.set(Some(dialog_id));
    }

    /// Requests Reminders access if needed and loads Apple Reminders lists.
    pub fn load_apple_remote_lists(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.state.capabilities.supports_apple_reminders {
            return;
        }
        self.apple_remote_lists = RemoteListsState::Loading;
        cx.notify();

        let paths = self.state.paths.clone();
        let (rx, _handle) = self.runtime.spawn_future(async move {
            let config = load_or_init_empty(&paths.config_path).ok();
            let (subtasks, snooze) = config
                .map(|cfg| {
                    (
                        cfg.providers.apple.subtasks_sqlite,
                        cfg.sync.snooze_sync_mode,
                    )
                })
                .unwrap_or((SubtasksSqliteMode::default(), SnoozeSyncMode::default()));
            let local = platform::build_local_provider(subtasks, snooze).ok_or_else(|| {
                tasktwine_core::error::TaskTwineError::Internal(
                    "Apple Reminders is unavailable on this platform".to_string(),
                )
            })?;
            local.as_task_provider().list_containers().await
        });

        cx.spawn_in(window, async move |this, cx| {
            let outcome = rx.recv().await;
            let _ = this.update_in(cx, |view, window, cx| {
                match outcome {
                    Ok(Ok(lists)) => {
                        let count = lists.len();
                        view.apple_remote_lists = RemoteListsState::Loaded(lists);
                        window.push_notification(
                            Notification::info(format!(
                                "Loaded {count} Apple Reminders list{}.",
                                if count == 1 { "" } else { "s" }
                            )),
                            cx,
                        );
                        view.request_full_refresh(cx);
                    }
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        view.apple_remote_lists = RemoteListsState::Error(msg.clone());
                        window.push_notification(
                            Notification::error(format!(
                                "Failed to load Apple Reminders lists: {msg}"
                            )),
                            cx,
                        );
                        view.request_full_refresh(cx);
                    }
                    Err(_) => {
                        view.apple_remote_lists = RemoteListsState::Error(
                            "Apple Reminders list loading task terminated unexpectedly."
                                .to_string(),
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens the OS privacy settings pane for `target`.
    pub fn open_permission_settings_action(
        &mut self,
        target: PermissionTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(err) = platform::open_permission_settings(target) {
            window.push_notification(
                Notification::error(format!("Could not open System Settings: {err}")),
                cx,
            );
        }
    }

    /// Reveals the enclosing `TaskTwine.app` bundle in the platform file manager when bundled.
    pub fn reveal_app_bundle_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let exe = match std::env::current_exe() {
            Ok(path) => path,
            Err(err) => {
                window.push_notification(
                    Notification::error(format!("Could not locate executable path: {err}")),
                    cx,
                );
                return;
            }
        };
        let Some(bundle) = platform::enclosing_app_bundle(&exe) else {
            window.push_notification(
                Notification::info(
                    "TaskTwine is not running from an .app bundle; showing the executable instead.",
                ),
                cx,
            );
            if let Err(err) = platform::reveal_in_file_manager(&exe) {
                window.push_notification(
                    Notification::error(format!("Could not reveal executable: {err}")),
                    cx,
                );
            }
            return;
        };
        if let Err(err) = platform::reveal_in_file_manager(&bundle) {
            window.push_notification(
                Notification::error(format!("Could not reveal TaskTwine.app: {err}")),
                cx,
            );
        }
    }

    /// Reveals the resolved `tasktwine` CLI/daemon binary in the platform file manager.
    pub fn reveal_cli_binary_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match platform::resolve_daemon_binary(None) {
            Ok(path) => {
                if let Err(err) = platform::reveal_in_file_manager(&path) {
                    window.push_notification(
                        Notification::error(format!("Could not reveal tasktwine CLI: {err}")),
                        cx,
                    );
                }
            }
            Err(err) => {
                window.push_notification(
                    Notification::warning(format!("tasktwine CLI not found: {err}")),
                    cx,
                );
            }
        }
    }

    /// Restarts the installed background service on the Tokio runtime.
    pub fn restart_background_service(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.perform_service_action(ServiceControlAction::Restart, window, cx);
    }

    /// Shows a success notification and adds a `Restart service` action when the daemon is loaded.
    pub fn notify_config_changed(
        &mut self,
        message: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let message = message.into();
        let daemon_loaded = self.state.snapshot.as_ref().is_some_and(|snap| {
            matches!(snap.service, ServiceSnapshot::Status { loaded: true, .. })
        });
        if daemon_loaded {
            let view_weak = cx.entity().downgrade();
            window.push_notification(
                Notification::success(message)
                    .title("Restart background service to apply changes")
                    .action(move |_, _, cx| {
                        let view_weak = view_weak.clone();
                        let note_weak = cx.entity().downgrade();
                        Button::new("toast-restart-service")
                            .outline()
                            .xsmall()
                            .label("Restart service")
                            .on_click(move |_, window, cx| {
                                let _ = note_weak.update(cx, |note, cx| {
                                    note.dismiss(window, cx);
                                });
                                if let Some(view) = view_weak.upgrade() {
                                    view.update(cx, |ws, cx| {
                                        ws.restart_background_service(window, cx);
                                    });
                                }
                            })
                    }),
                cx,
            );
        } else {
            window.push_notification(Notification::success(message), cx);
        }
    }

    /// Launches a background sync (or read-only dry run) with live `SyncEvent` streaming.
    pub fn trigger_sync(
        &mut self,
        request: SyncRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.sync_progress.is_some() {
            window.push_notification(
                Notification::warning("A synchronization is already running."),
                cx,
            );
            return;
        }

        let scope = request.group_filter.as_deref().unwrap_or("all links");
        let label = if request.dry_run {
            format!("Dry run ({scope})…")
        } else if request.full {
            format!("Full sync ({scope})…")
        } else if request.allow_mass_delete {
            format!("Syncing ({scope}, mass delete allowed once)…")
        } else {
            format!("Syncing ({scope})…")
        };

        self.state.error_banner = None;
        self.state.status_banner = None;
        if request.dry_run {
            self.state.last_dry_run_report = None;
            self.last_dry_run_group_filter = request.group_filter.clone();
        }
        self.state.sync_progress = Some(SyncProgressState {
            label,
            group_filter: request.group_filter.clone(),
            dry_run: request.dry_run,
            full: request.full,
            ..Default::default()
        });

        let (ui_event_tx, ui_event_rx) = async_channel::unbounded::<SyncEvent>();
        let paths = self.state.paths.clone();
        let req_for_task = request.clone();
        let req_group_filter = request.group_filter.clone();
        let req_dry_run = request.dry_run;

        let (result_rx, handle) = self.runtime.spawn_future(async move {
            let (event_tx, mut tokio_event_rx) = tokio::sync::mpsc::unbounded_channel();
            let forwarder = tokio::spawn(async move {
                while let Some(event) = tokio_event_rx.recv().await {
                    if ui_event_tx.send(event).await.is_err() {
                        break;
                    }
                }
            });

            let result = run_sync(&paths, req_for_task, Some(event_tx)).await;
            let _ = forwarder.await;
            result
        });
        self.state.sync_handle = Some(handle);

        self._sync_events_task = Some(cx.spawn(async move |this, cx| {
            while let Ok(event) = ui_event_rx.recv().await {
                let alive = this
                    .update(cx, |view, cx| {
                        if let Some(progress) = view.state.sync_progress.as_mut() {
                            apply_sync_event(progress, &event);
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        }));

        self._sync_task = Some(cx.spawn_in(window, async move |this, cx| {
            let outcome = result_rx.recv().await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.state.sync_progress = None;
                view.state.sync_handle = None;
                view._sync_events_task = None;

                match outcome {
                    Ok(Ok(report)) => {
                        view.handle_sync_success(report, req_group_filter.clone(), window, cx);
                    }
                    Ok(Err(err)) => {
                        if is_sync_busy_error(&err) {
                            let msg =
                                "Another sync is already running. Try again after it finishes.";
                            view.state.status_banner = Some(msg.to_string());
                            window.push_notification(Notification::warning(msg), cx);
                        } else {
                            let detail = err.to_string();
                            view.state.error_banner = Some(detail.clone());
                            window.push_notification(
                                Notification::error(format!("Sync failed: {detail}")),
                                cx,
                            );
                        }
                    }
                    Err(_) => {
                        let msg = if req_dry_run {
                            "Dry run task terminated unexpectedly."
                        } else {
                            "Sync task terminated unexpectedly."
                        };
                        view.state.error_banner = Some(msg.to_string());
                        window.push_notification(Notification::error(msg), cx);
                    }
                }
                cx.notify();
            });
        }));

        cx.notify();
    }

    fn handle_sync_success(
        &mut self,
        report: SyncReport,
        request_group_filter: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if report.dry_run {
            self.last_dry_run_group_filter = request_group_filter;
            let summary = format!(
                "Dry run finished: {} created, {} updated, {} deleted.",
                report.created, report.updated, report.deleted
            );
            let note = if report.deletes_blocked {
                Notification::warning(format!(
                    "{summary} Mass delete guard would block deletions."
                ))
            } else {
                Notification::info(summary)
            };
            self.state.last_dry_run_report = Some(report);
            window.push_notification(note, cx);
            return;
        }

        self.state.last_dry_run_report = None;
        self.last_dry_run_group_filter = None;

        if let Some(selection) = blocked_selection_from_report(&report) {
            if let Some(group_id) = selection.preselected_group {
                self.state.blocked_group_id = Some(group_id);
                self.state.blocked_group_recorded_at = Some(report.finished_at);
                self.state.blocked_group_warnings = selection.warnings;
            } else {
                // Multiple groups were blocked; clear single-link banner state so the global
                // banner surfaces all warnings and requires explicit target selection.
                self.state.blocked_group_id = None;
                self.state.blocked_group_recorded_at = None;
                self.state.blocked_group_warnings.clear();
            }
        } else if request_group_filter.is_none()
            || request_group_filter.as_deref() == self.state.blocked_group_id.as_deref()
        {
            self.state.blocked_group_id = None;
            self.state.blocked_group_recorded_at = None;
            self.state.blocked_group_warnings.clear();
        }

        let summary = format!(
            "Sync complete: {} created, {} updated, {} deleted.",
            report.created, report.updated, report.deleted
        );
        let note = if report.deletes_blocked {
            Notification::warning(format!(
                "{summary} Mass deletes were blocked pending confirmation."
            ))
        } else if !report.warnings.is_empty() {
            Notification::warning(format!(
                "{summary} ({} warning{})",
                report.warnings.len(),
                if report.warnings.len() == 1 { "" } else { "s" }
            ))
        } else {
            Notification::success(summary)
        };
        window.push_notification(note, cx);

        self.reload_active_link_tasks(cx);
        self.request_full_refresh(cx);
    }

    /// Opens the confirmation dialog requiring explicit link selection before running a one-time
    /// sync with `allow_mass_delete = true`.
    pub fn open_mass_delete_confirm_dialog(
        &mut self,
        preselected_group: Option<String>,
        warnings: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut items = vec![MassDeleteTargetItem {
            label: "All sync links".into(),
            value: MassDeleteTarget::All,
        }];
        let mut seen_groups = HashSet::new();
        if let Some(snapshot) = &self.state.snapshot {
            for link in &snapshot.links {
                seen_groups.insert(link.id.clone());
                items.push(MassDeleteTargetItem {
                    label: SharedString::from(format!("Link: {}", link.id)),
                    value: MassDeleteTarget::Group(link.id.clone()),
                });
            }
        }
        if let Some(ref group_id) = preselected_group
            && !seen_groups.contains(group_id)
        {
            items.push(MassDeleteTargetItem {
                label: SharedString::from(format!("Link: {group_id}")),
                value: MassDeleteTarget::Group(group_id.clone()),
            });
        }

        self.mass_delete_target_select.update(cx, |select, cx| {
            select.set_items(SearchableVec::new(items), window, cx);
            if let Some(group_id) = preselected_group.as_deref() {
                select.set_selected_value(
                    &MassDeleteTarget::Group(group_id.to_string()),
                    window,
                    cx,
                );
            } else {
                select.set_selected_index(None, window, cx);
            }
        });

        let view_weak = cx.entity().downgrade();
        let select_entity = self.mass_delete_target_select.clone();
        let select_for_confirm = self.mass_delete_target_select.clone();
        let dialog_id_slot: Rc<Cell<Option<DialogId>>> = Rc::new(Cell::new(None));
        let on_ok: DialogSubmitFn = Rc::new(move |_, window, cx| {
            let selected = select_for_confirm.read(cx).selected_value().cloned();
            let Some(target) = selected else {
                window.push_notification(
                    Notification::warning(
                        "Select a sync link or All sync links before continuing.",
                    ),
                    cx,
                );
                return false;
            };
            let group_filter = match target {
                MassDeleteTarget::All => None,
                MassDeleteTarget::Group(id) => Some(id),
            };
            if let Some(view) = view_weak.upgrade() {
                view.update(cx, |this, cx| {
                    this.trigger_sync(
                        SyncRequest {
                            full: false,
                            dry_run: false,
                            allow_mass_delete: true,
                            group_filter,
                            trigger: TriggerKind::Manual,
                        },
                        window,
                        cx,
                    );
                });
            }
            true
        });
        let palette = self.palette;
        let dialog_id_for_builder = dialog_id_slot.clone();

        let dialog_id = window.open_dialog(cx, move |dialog, _window, _cx| {
            let body = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(palette.text_muted_color())
                        .child(
                            "Select the exact sync link (or All sync links) to allow large deletions for a single manual sync run.",
                        ),
                )
                .when(!warnings.is_empty(), |this| {
                    this.child(
                        div()
                            .id("mass-delete-warnings-scroll")
                            .w_full()
                            .max_h(px(140.))
                            .overflow_y_scroll()
                            .p(px(10.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(palette.status_warn_color().opacity(0.35))
                            .bg(palette.status_warn_bg_color())
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .children(warnings.iter().map(|warning| {
                                div()
                                    .text_size(px(11.5))
                                    .text_color(palette.text_color())
                                    .child(format!("• {warning}"))
                            })),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(5.))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(palette.text_color())
                                .child("Target scope"),
                        )
                        .child(
                            Select::new(&select_entity)
                                .small()
                                .placeholder("Choose a sync link or All sync links…"),
                        ),
                );

            let on_ok_dialog = on_ok.clone();
            let on_ok_button = on_ok.clone();
            let cancel_slot = dialog_id_for_builder.clone();
            let ok_slot = dialog_id_for_builder.clone();
            dialog
                .width(px(480.))
                .overlay_closable(false)
                .title("Allow mass delete once?")
                .child(body)
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("mass-delete-cancel")
                                .with_variant(ButtonVariant::default())
                                .label("Cancel")
                                .on_click(move |_, window, cx| {
                                    close_dialog_by_slot(&cancel_slot, window, cx);
                                }),
                        )
                        .child(
                            Button::new("mass-delete-confirm")
                                .with_variant(ButtonVariant::Danger)
                                .label("Allow mass delete once")
                                .on_click(move |ev, window, cx| {
                                    if on_ok_button(ev, window, cx) {
                                        close_dialog_by_slot(&ok_slot, window, cx);
                                    }
                                }),
                        ),
                )
                .on_ok(move |ev, window, cx| on_ok_dialog(ev, window, cx))
        });
        dialog_id_slot.set(Some(dialog_id));
    }

    fn navigate(&mut self, route: Route, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let link_changed = match (&self.state.route, &route) {
            (Route::Link { group_id: old }, Route::Link { group_id: new }) => old != new,
            (_, Route::Link { .. }) => true,
            _ => false,
        };
        let account_to_load = match &route {
            Route::GoogleAccount { account } => Some(account.clone()),
            _ => None,
        };
        let enter_diagnostics = matches!(route, Route::Diagnostics)
            && matches!(self.doctor_state, DoctorViewState::Idle);
        let enter_service_logs = matches!(route, Route::ServiceLogs)
            && matches!(self.service_logs_state, ServiceLogsState::Idle);
        let enter_settings = matches!(route, Route::Settings);
        let enter_onboarding = matches!(route, Route::Onboarding)
            && self.onboarding_signing_status.is_none()
            && self.state.capabilities.supports_code_signing_checks;

        self.state.route = route;
        self.state.status_banner = None;
        if link_changed {
            self.state.selected_task_id = None;
            self.state.link_tasks = None;
            self.reload_active_link_tasks(cx);
        }
        if let Some(account) = account_to_load {
            self.reload_google_account_details(account, cx);
        }
        if enter_diagnostics {
            self.start_doctor_diagnostics(cx);
        }
        if enter_service_logs {
            self.reload_service_status_and_logs(cx);
        }
        if enter_onboarding {
            self.load_onboarding_signing_status(cx);
        }
        if enter_settings && let Some(window) = window {
            self.load_settings_from_disk(window, cx);
        }
        cx.notify();
    }

    fn render_title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let route_title = self.state.route.title();
        let (status_label, status_tone) = self.titlebar_status();

        TitleBar::new()
            .bg(palette.surface_color())
            .border_color(palette.border_color())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .pr(px(12.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                Icon::default()
                                    .data(BRAND_MARK_SVG)
                                    .size(px(16.))
                                    .text_color(palette.text_color()),
                            )
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(palette.text_color())
                                    .child("TaskTwine"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(palette.text_subtle_color())
                                    .child("·"),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.5))
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(palette.text_muted_color())
                                    .child(route_title),
                            ),
                    )
                    .child(
                        div()
                            .id("titlebar-daemon-status")
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .px(px(8.))
                            .py(px(3.))
                            .rounded(px(4.))
                            .bg(status_tone.bg(palette))
                            .text_color(status_tone.fg(palette))
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_size(px(11.))
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                                window.prevent_default();
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.navigate(Route::ServiceLogs, Some(window), cx);
                            }))
                            .child(
                                div()
                                    .size(px(6.))
                                    .rounded(px(999.))
                                    .bg(status_tone.dot(palette)),
                            )
                            .child(status_label),
                    ),
            )
    }

    fn titlebar_status(&self) -> (String, StatusTone) {
        if self.state.sync_progress.is_some() {
            return ("Syncing…".to_string(), StatusTone::Accent);
        }
        let Some(snapshot) = &self.state.snapshot else {
            return ("Loading…".to_string(), StatusTone::Subtle);
        };
        match &snapshot.service {
            ServiceSnapshot::Status {
                installed: true,
                loaded: true,
                ..
            } => {
                let label = match &snapshot.last_run {
                    Some(run) => format!(
                        "Daemon running · {}",
                        format_relative_time(snapshot.now, run.finished_at)
                    ),
                    None => "Daemon running".to_string(),
                };
                (label, StatusTone::Ok)
            }
            ServiceSnapshot::Status {
                installed: false,
                loaded: true,
                ..
            } => ("Daemon loaded".to_string(), StatusTone::Ok),
            ServiceSnapshot::Status {
                installed: true,
                loaded: false,
                ..
            } => ("Daemon stopped".to_string(), StatusTone::Warn),
            ServiceSnapshot::Status {
                installed: false,
                loaded: false,
                ..
            } => ("Daemon not installed".to_string(), StatusTone::Subtle),
            ServiceSnapshot::Unavailable => ("Service unavailable".to_string(), StatusTone::Subtle),
            ServiceSnapshot::Error(_) => ("Service error".to_string(), StatusTone::Err),
        }
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let mono_font = cx.theme().mono_font_family.clone();
        let snapshot = self.state.snapshot.as_ref();
        let supports_apple = self.state.capabilities.supports_apple_reminders;

        let mut account_items: Vec<AnyElement> = Vec::new();
        if let Some(snap) = snapshot {
            for acct in &snap.google_accounts {
                let (meta, tone) = google_account_status_meta(acct);
                let active = matches!(
                    &self.state.route,
                    Route::GoogleAccount { account } if account == &acct.account
                );
                let target_account = acct.account.clone();
                let label = format!("google:{}", acct.account);
                account_items.push(
                    self.sidebar_row(
                        SharedString::from(format!("sidebar-google-{}", acct.account)),
                        label,
                        meta,
                        tone,
                        false,
                        active,
                        mono_font.clone(),
                        cx.listener(move |this, _, window, cx| {
                            this.navigate(
                                Route::GoogleAccount {
                                    account: target_account.clone(),
                                },
                                Some(window),
                                cx,
                            );
                        }),
                    )
                    .into_any_element(),
                );
            }
            if supports_apple
                && should_show_apple_account(snap.apple.used_by_groups, snap.apple.reminders_auth)
            {
                let (meta, tone) = apple_account_status_meta(&snap.apple);
                let active = self.state.route == Route::AppleAccount;
                account_items.push(
                    self.sidebar_row(
                        "sidebar-apple-reminders".into(),
                        "apple:reminders".to_string(),
                        meta,
                        tone,
                        false,
                        active,
                        mono_font.clone(),
                        cx.listener(|this, _, window, cx| {
                            this.navigate(Route::AppleAccount, Some(window), cx);
                        }),
                    )
                    .into_any_element(),
                );
            }
        }
        if account_items.is_empty() {
            account_items.push(
                div()
                    .px(px(8.))
                    .py(px(4.))
                    .text_size(px(12.))
                    .text_color(palette.text_subtle_color())
                    .child(if snapshot.is_some() {
                        "No accounts yet"
                    } else {
                        "Loading…"
                    })
                    .into_any_element(),
            );
        }

        let mut link_items: Vec<AnyElement> = Vec::new();
        if let Some(snap) = snapshot {
            for link in &snap.links {
                let meta = link_metadata_label(link);
                let has_warning = link.warning.is_some();
                let active = matches!(
                    &self.state.route,
                    Route::Link { group_id } if group_id == &link.id
                );
                let group_id = link.id.clone();
                link_items.push(
                    self.sidebar_row(
                        SharedString::from(format!("sidebar-link-{}", link.id)),
                        link.id.clone(),
                        meta,
                        if has_warning {
                            StatusTone::Warn
                        } else {
                            StatusTone::Subtle
                        },
                        has_warning,
                        active,
                        mono_font.clone(),
                        cx.listener(move |this, _, window, cx| {
                            this.navigate(
                                Route::Link {
                                    group_id: group_id.clone(),
                                },
                                Some(window),
                                cx,
                            );
                        }),
                    )
                    .into_any_element(),
                );
            }
        }
        if link_items.is_empty() {
            link_items.push(
                div()
                    .px(px(8.))
                    .py(px(4.))
                    .text_size(px(12.))
                    .text_color(palette.text_subtle_color())
                    .child(if snapshot.is_some() {
                        "No sync links"
                    } else {
                        "Loading…"
                    })
                    .into_any_element(),
            );
        }

        div()
            .id("workspace-sidebar")
            .w(px(SIDEBAR_WIDTH))
            .flex_shrink_0()
            .h_full()
            .bg(palette.surface_color())
            .border_r_1()
            .border_color(palette.border_color())
            .px(px(10.))
            .py(px(12.))
            .flex()
            .flex_col()
            .gap(px(16.))
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(self.sidebar_heading("Accounts", Some("sidebar-add-account"), cx))
                    .children(account_items),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(self.sidebar_heading("Sync links", Some("sidebar-add-link"), cx))
                    .children(link_items),
            )
            .child(div().flex_1())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(palette.border_color())
                    .child(self.sidebar_heading("System", None, cx))
                    .child(self.sidebar_nav_item(
                        "sidebar-system-diagnostics".into(),
                        IconName::Info,
                        "Diagnostics",
                        self.state.route == Route::Diagnostics,
                        cx.listener(|this, _, window, cx| {
                            this.navigate(Route::Diagnostics, Some(window), cx);
                        }),
                    ))
                    .child(self.sidebar_nav_item(
                        "sidebar-system-service".into(),
                        IconName::SquareTerminal,
                        "Service & Logs",
                        self.state.route == Route::ServiceLogs,
                        cx.listener(|this, _, window, cx| {
                            this.navigate(Route::ServiceLogs, Some(window), cx);
                        }),
                    ))
                    .child(self.sidebar_nav_item(
                        "sidebar-system-settings".into(),
                        IconName::Settings,
                        "Settings",
                        self.state.route == Route::Settings,
                        cx.listener(|this, _, window, cx| {
                            this.navigate(Route::Settings, Some(window), cx);
                        }),
                    ))
                    .child(self.sidebar_nav_item(
                        "sidebar-system-onboarding".into(),
                        IconName::BookOpen,
                        "Setup Wizard",
                        self.state.route == Route::Onboarding,
                        cx.listener(|this, _, window, cx| {
                            this.navigate(Route::Onboarding, Some(window), cx);
                        }),
                    )),
            )
    }

    fn sidebar_heading(
        &self,
        title: &'static str,
        add_id: Option<&'static str>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.palette;
        let mono_font = cx.theme().mono_font_family.clone();

        div()
            .px(px(7.))
            .pb(px(4.))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .font_family(mono_font)
                    .text_size(px(10.5))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(palette.text_subtle_color())
                    .child(title.to_uppercase()),
            )
            .when_some(add_id, |this, id| {
                this.child(
                    Button::new(id)
                        .ghost()
                        .xsmall()
                        .icon(IconName::Plus)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if id == "sidebar-add-account" {
                                this.open_add_account_dialog(window, cx);
                            } else {
                                this.open_add_link_dialog(window, cx);
                            }
                        })),
                )
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn sidebar_row(
        &self,
        id: SharedString,
        label: String,
        meta: String,
        meta_tone: StatusTone,
        show_warning_icon: bool,
        active: bool,
        mono_font: SharedString,
        on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        let palette = self.palette;
        div()
            .id(id)
            .w_full()
            .px(px(8.))
            .py(px(5.5))
            .rounded(px(6.))
            .border_1()
            .border_color(if active {
                palette.border_variant_color()
            } else {
                gpui_kit::transparent_black()
            })
            .bg(if active {
                palette.element_bg_color()
            } else {
                gpui_kit::transparent_black()
            })
            .hover(move |style| {
                if active {
                    style
                } else {
                    style.bg(palette.element_hover_color())
                }
            })
            .cursor_pointer()
            .on_click(on_click)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .when(show_warning_icon, |this| {
                        this.child(
                            Icon::new(IconName::TriangleAlert)
                                .size(px(12.))
                                .text_color(palette.status_warn_color()),
                        )
                    })
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.5))
                            .font_weight(if active {
                                gpui_kit::FontWeight::MEDIUM
                            } else {
                                gpui_kit::FontWeight::NORMAL
                            })
                            .text_color(if active {
                                palette.text_color()
                            } else {
                                palette.text_muted_color()
                            })
                            .child(label),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .font_family(mono_font)
                    .text_size(px(10.5))
                    .text_color(meta_tone.fg(palette))
                    .child(meta),
            )
    }

    fn sidebar_nav_item(
        &self,
        id: SharedString,
        icon: IconName,
        label: &'static str,
        active: bool,
        on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        let palette = self.palette;
        div()
            .id(id)
            .w_full()
            .px(px(8.))
            .py(px(5.5))
            .rounded(px(6.))
            .border_1()
            .border_color(if active {
                palette.border_variant_color()
            } else {
                gpui_kit::transparent_black()
            })
            .bg(if active {
                palette.element_bg_color()
            } else {
                gpui_kit::transparent_black()
            })
            .hover(move |style| {
                if active {
                    style
                } else {
                    style.bg(palette.element_hover_color())
                }
            })
            .cursor_pointer()
            .on_click(on_click)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .child(Icon::new(icon).size(px(13.5)).text_color(if active {
                palette.text_color()
            } else {
                palette.text_subtle_color()
            }))
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(if active {
                        gpui_kit::FontWeight::MEDIUM
                    } else {
                        gpui_kit::FontWeight::NORMAL
                    })
                    .text_color(if active {
                        palette.text_color()
                    } else {
                        palette.text_muted_color()
                    })
                    .child(label),
            )
    }

    fn render_blocked_run_banner(
        &self,
        run: &SyncRunRecord,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.palette;
        let sync_busy = self.state.sync_progress.is_some();
        let (heading, fallback_warning) = blocked_run_banner_copy(run);
        let warnings_text = if run.warnings.is_empty() {
            fallback_warning.to_string()
        } else {
            run.warnings.join(" · ")
        };
        let warnings_for_dialog = run.warnings.clone();

        div()
            .w_full()
            .px(px(16.))
            .py(px(10.))
            .border_b_1()
            .border_color(palette.status_warn_color().opacity(0.35))
            .bg(palette.status_warn_bg_color())
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(8.))
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .size(px(15.))
                            .text_color(palette.status_warn_color()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(palette.text_color())
                                    .child(heading),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(palette.text_muted_color())
                                    .child(warnings_text),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        Button::new("banner-preview-dry-run")
                            .outline()
                            .xsmall()
                            .disabled(sync_busy)
                            .label("Preview dry run (all)")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.trigger_sync(
                                    SyncRequest {
                                        full: false,
                                        dry_run: true,
                                        allow_mass_delete: false,
                                        group_filter: None,
                                        trigger: TriggerKind::Manual,
                                    },
                                    window,
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new("banner-allow-mass-delete")
                            .warning()
                            .xsmall()
                            .disabled(sync_busy)
                            .label("Allow mass delete once…")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_mass_delete_confirm_dialog(
                                    None,
                                    warnings_for_dialog.clone(),
                                    window,
                                    cx,
                                );
                            })),
                    ),
            )
    }

    fn render_content(&self, cx: &mut Context<Self>) -> AnyElement {
        match &self.state.route {
            Route::Link { group_id } => render_link_workspace(self, group_id, cx),
            Route::GoogleAccount { account } => render_google_account_view(self, account, cx),
            Route::AppleAccount => render_apple_account_view(self, cx),
            Route::Diagnostics => render_doctor_view(self, cx),
            Route::ServiceLogs => render_service_logs_view(self, cx),
            Route::Settings => render_settings_view(self, cx),
            Route::Onboarding => render_onboarding_view(self, cx),
        }
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let mono_font = cx.theme().mono_font_family.clone();
        let snapshot = self.state.snapshot.as_ref();

        let (service_text, service_tone) = match snapshot {
            Some(snap) => {
                let text = status_bar_service_label(snap);
                let tone = match snap.service {
                    ServiceSnapshot::Status { loaded: true, .. } => StatusTone::Ok,
                    ServiceSnapshot::Status {
                        installed: true,
                        loaded: false,
                        ..
                    } => StatusTone::Warn,
                    ServiceSnapshot::Error(_) => StatusTone::Err,
                    _ => StatusTone::Subtle,
                };
                (text, tone)
            }
            None => (
                format!("{} loading…", self.state.capabilities.service_manager_name),
                StatusTone::Subtle,
            ),
        };

        let db_text = match snapshot {
            Some(snap) if snap.state_db_exists => match snap.schema_version {
                Some(version) => format!("SQLite v{version}"),
                None => "SQLite".to_string(),
            },
            Some(_) => "No state DB".to_string(),
            None => "—".to_string(),
        };

        let store_text = match snapshot.and_then(|s| s.token_store_kind) {
            Some(TokenStoreKind::Keychain) => {
                self.state.capabilities.system_secret_store_name.to_string()
            }
            Some(TokenStoreKind::File) => "File store".to_string(),
            None => "—".to_string(),
        };

        let (poll_text, debounce_text) = match snapshot.and_then(|s| s.sync_config.as_ref()) {
            Some(cfg) => (
                format!("Poll {}", format_poll_interval(cfg.poll_interval_secs)),
                format!("Debounce {}", format_debounce(cfg.debounce_ms)),
            ),
            None => ("Poll —".to_string(), "Debounce —".to_string()),
        };

        StatusBar::new()
            .h(px(STATUS_BAR_HEIGHT))
            .py_0()
            .px(px(12.))
            .flex_shrink_0()
            .bg(palette.surface_color())
            .border_color(palette.border_color())
            .font_family(mono_font.clone())
            .text_size(px(11.))
            .text_color(palette.text_subtle_color())
            .left(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .text_color(palette.text_muted_color())
                            .child(
                                div()
                                    .size(px(6.))
                                    .rounded(px(999.))
                                    .bg(service_tone.dot(palette)),
                            )
                            .child(service_text),
                    )
                    .child(div().text_color(palette.border_variant_color()).child("·"))
                    .child(db_text)
                    .child(div().text_color(palette.border_variant_color()).child("·"))
                    .child(store_text),
            )
            .right(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(poll_text)
                    .child(div().text_color(palette.border_variant_color()).child("·"))
                    .child(debounce_text)
                    .child(div().text_color(palette.border_variant_color()).child("·"))
                    .child(
                        div()
                            .id("statusbar-cmd-k")
                            .px(px(5.))
                            .py(px(1.5))
                            .rounded(px(4.))
                            .border_1()
                            .border_color(palette.border_variant_color())
                            .bg(palette.elevated_surface_color())
                            .text_color(palette.text_muted_color())
                            .text_size(px(10.5))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_command_palette(window, cx);
                            }))
                            .child("⌘K"),
                    ),
            )
    }
}

impl Render for WorkspaceView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let mono_font = self.mono_font(cx);
        let blocked_run = self
            .state
            .snapshot
            .as_ref()
            .and_then(|snap| snap.latest_blocked_run.clone())
            .filter(|run| {
                should_show_global_blocked_banner(
                    Some(run),
                    &self.state.route,
                    self.state.blocked_group_id.as_deref(),
                    self.state.blocked_group_recorded_at,
                )
            });
        let config_error = self
            .state
            .snapshot
            .as_ref()
            .and_then(|snap| snap.config_error.clone());
        let state_db_error = self
            .state
            .snapshot
            .as_ref()
            .and_then(|snap| snap.state_db_error.clone());
        let error_banner = self.state.error_banner.clone();
        let status_banner = self.state.status_banner.clone();
        let sync_progress = self.state.sync_progress.clone();
        let sync_busy = sync_progress.is_some();
        let dry_run_report = self.state.last_dry_run_report.clone();
        let dry_run_group_filter = self.last_dry_run_group_filter.clone();

        div()
            .key_context("TaskTwineWorkspace")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &Quit, _, cx| {
                this.runtime.cancel_active_oauth();
                cx.quit();
            }))
            .on_action(cx.listener(|this, _: &CloseWindow, window, _| {
                this.runtime.cancel_active_oauth();
                window.remove_window();
            }))
            .on_action(cx.listener(|this, _: &Refresh, _, cx| {
                this.request_full_refresh(cx);
            }))
            .on_action(cx.listener(|this, _: &SyncNow, window, cx| {
                let group_filter = match &this.state.route {
                    Route::Link { group_id } => Some(group_id.clone()),
                    _ => None,
                };
                this.trigger_sync(
                    SyncRequest {
                        full: false,
                        dry_run: false,
                        allow_mass_delete: false,
                        group_filter,
                        trigger: TriggerKind::Manual,
                    },
                    window,
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &OpenCommandPalette, window, cx| {
                this.open_command_palette(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.navigate(Route::Settings, Some(window), cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(palette.elevated_surface_color())
            .text_color(palette.text_color())
            .child(self.render_title_bar(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .child(self.render_sidebar(cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .bg(palette.elevated_surface_color())
                            .when_some(blocked_run, |this, run| {
                                this.child(self.render_blocked_run_banner(&run, cx))
                            })
                            .when_some(
                                config_error.filter(|_| self.state.route != Route::Settings),
                                |this, err| {
                                    this.child(
                                        div()
                                            .w_full()
                                            .px(px(16.))
                                            .py(px(8.))
                                            .border_b_1()
                                            .border_color(palette.status_err_color().opacity(0.35))
                                            .bg(palette.status_err_bg_color())
                                            .text_size(px(12.))
                                            .text_color(palette.status_err_color())
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.))
                                            .child(
                                                Icon::new(IconName::CircleAlert)
                                                    .size(px(13.))
                                                    .text_color(palette.status_err_color()),
                                            )
                                            .child(format!("Config error: {err}")),
                                    )
                                },
                            )
                            .when_some(state_db_error, |this, err| {
                                this.child(
                                    div()
                                        .w_full()
                                        .px(px(16.))
                                        .py(px(8.))
                                        .border_b_1()
                                        .border_color(palette.status_err_color().opacity(0.35))
                                        .bg(palette.status_err_bg_color())
                                        .text_size(px(12.))
                                        .text_color(palette.status_err_color())
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(
                                            Icon::new(IconName::CircleAlert)
                                                .size(px(13.))
                                                .text_color(palette.status_err_color()),
                                        )
                                        .child(format!("State DB error: {err}")),
                                )
                            })
                            .when_some(error_banner, |this, err| {
                                this.child(
                                    div()
                                        .w_full()
                                        .px(px(16.))
                                        .py(px(8.))
                                        .border_b_1()
                                        .border_color(palette.status_err_color().opacity(0.35))
                                        .bg(palette.status_err_bg_color())
                                        .text_size(px(12.))
                                        .text_color(palette.status_err_color())
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .flex_1()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(6.))
                                                .child(
                                                    Icon::new(IconName::CircleAlert)
                                                        .size(px(13.))
                                                        .text_color(palette.status_err_color()),
                                                )
                                                .child(err),
                                        )
                                        .child(
                                            Button::new("dismiss-error-banner")
                                                .ghost()
                                                .xsmall()
                                                .label("Dismiss")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.state.error_banner = None;
                                                    cx.notify();
                                                })),
                                        ),
                                )
                            })
                            .when_some(status_banner, |this, notice| {
                                this.child(
                                    div()
                                        .w_full()
                                        .px(px(16.))
                                        .py(px(7.))
                                        .border_b_1()
                                        .border_color(palette.border_color())
                                        .bg(palette.element_bg_color())
                                        .text_size(px(12.))
                                        .text_color(palette.text_muted_color())
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .child(notice)
                                        .child(
                                            Button::new("dismiss-status-banner")
                                                .ghost()
                                                .xsmall()
                                                .label("Dismiss")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.state.status_banner = None;
                                                    cx.notify();
                                                })),
                                        ),
                                )
                            })
                            .when_some(sync_progress, |this, progress| {
                                this.child(render_sync_progress_banner(
                                    palette,
                                    mono_font.clone(),
                                    &progress,
                                ))
                            })
                            .when_some(dry_run_report, |this, report| {
                                this.child(render_dry_run_card(
                                    palette,
                                    mono_font.clone(),
                                    &report,
                                    dry_run_group_filter.clone(),
                                    sync_busy,
                                    cx,
                                ))
                            })
                            .child(self.render_content(cx)),
                    ),
            )
            .child(self.render_status_bar(cx))
    }
}

pub(crate) type DialogSubmitFn = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App) -> bool + 'static>;
type ModalFooterButtonStateFn<B> = Box<dyn Fn(&B) -> (SharedString, bool) + 'static>;

/// Closes the dialog tracked in `slot`, falling back to closing the active dialog.
pub(crate) fn close_dialog_by_slot(
    slot: &Rc<Cell<Option<DialogId>>>,
    window: &mut Window,
    cx: &mut App,
) {
    if let Some(id) = slot.get() {
        window.close_dialog_by_id(id, cx);
    } else {
        window.close_dialog(cx);
    }
}

/// Reactive dialog footer pinned outside the scroll region that updates whenever `body` notifies.
pub(crate) struct ModalFooter<B: 'static> {
    body: Entity<B>,
    dialog_id_slot: Rc<Cell<Option<DialogId>>>,
    cancel_id: &'static str,
    ok_id: &'static str,
    ok_variant: ButtonVariant,
    button_state: ModalFooterButtonStateFn<B>,
    on_ok: DialogSubmitFn,
    on_cancel_click: Option<Rc<dyn Fn() + 'static>>,
    _subscription: Subscription,
}

impl<B: 'static> ModalFooter<B> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        body: Entity<B>,
        dialog_id_slot: Rc<Cell<Option<DialogId>>>,
        cancel_id: &'static str,
        ok_id: &'static str,
        ok_variant: ButtonVariant,
        button_state: impl Fn(&B) -> (SharedString, bool) + 'static,
        on_ok: DialogSubmitFn,
        on_cancel_click: Option<Rc<dyn Fn() + 'static>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscription = cx.observe(&body, |_, _, cx| cx.notify());
        Self {
            body,
            dialog_id_slot,
            cancel_id,
            ok_id,
            ok_variant,
            button_state: Box::new(button_state),
            on_ok,
            on_cancel_click,
            _subscription: subscription,
        }
    }
}

impl<B: 'static> Render for ModalFooter<B> {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (ok_label, ok_disabled) = (self.button_state)(self.body.read(cx));
        let cancel_slot = self.dialog_id_slot.clone();
        let on_cancel_click = self.on_cancel_click.clone();
        let ok_slot = self.dialog_id_slot.clone();
        let on_ok = self.on_ok.clone();

        DialogFooter::new()
            .child(
                Button::new(self.cancel_id)
                    .with_variant(ButtonVariant::default())
                    .label("Cancel")
                    .on_click(move |_, window, cx| {
                        if let Some(cb) = &on_cancel_click {
                            cb();
                        }
                        close_dialog_by_slot(&cancel_slot, window, cx);
                    }),
            )
            .child(
                Button::new(self.ok_id)
                    .with_variant(self.ok_variant)
                    .disabled(ok_disabled)
                    .label(ok_label)
                    .on_click(move |ev, window, cx| {
                        if on_ok(ev, window, cx) {
                            close_dialog_by_slot(&ok_slot, window, cx);
                        }
                    }),
            )
    }
}

struct RemoveAccountDialogBody {
    palette: TaskTwinePalette,
    account: String,
    linking_groups: Vec<String>,
    other_accounts_exist: bool,
    purge_secrets: bool,
    submitting: bool,
    error: Option<String>,
}

impl Render for RemoveAccountDialogBody {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let blocked = !self.linking_groups.is_empty();
        let shared_note = if self.account == DEFAULT_GOOGLE_ACCOUNT && self.other_accounts_exist {
            "Other Google accounts remain configured, so shared 'default' client credentials will be preserved."
        } else if self.other_accounts_exist {
            "Shared 'default' client credentials are preserved while other Google accounts remain configured."
        } else {
            "This is the last Google account. Checking Purge client credentials also removes orphaned 'default' credentials."
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(palette.text_muted_color())
                    .child(format!(
                        "Remove google:{} from config.toml and delete its stored OAuth token. Remote Google Tasks are never deleted.",
                        self.account
                    )),
            )
            .when(blocked, |this| {
                this.child(
                    div()
                        .p(px(10.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(palette.status_warn_color().opacity(0.35))
                        .bg(palette.status_warn_bg_color())
                        .text_size(px(12.))
                        .text_color(palette.text_color())
                        .child(format!(
                            "This account is still used by sync link(s): {}. Remove or edit those links before deleting the account.",
                            self.linking_groups.join(", ")
                        )),
                )
            })
            .child(
                Checkbox::new("remove-acct-purge-secrets")
                    .checked(self.purge_secrets)
                    .disabled(blocked || self.submitting)
                    .label("Purge client credentials")
                    .on_click(cx.listener(|this, checked, _, cx| {
                        this.purge_secrets = *checked;
                        cx.notify();
                    })),
            )
            .when(self.purge_secrets && !blocked, |this| {
                this.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(palette.text_subtle_color())
                        .child(shared_note),
                )
            })
            .when_some(self.error.clone(), |this, err| {
                this.child(
                    div()
                        .p(px(9.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(palette.status_err_color().opacity(0.35))
                        .bg(palette.status_err_bg_color())
                        .text_size(px(12.))
                        .text_color(palette.status_err_color())
                        .child(err),
                )
            })
    }
}

pub(crate) fn google_account_status_meta(acct: &GoogleAccountSnapshot) -> (String, StatusTone) {
    if acct.error.is_some() {
        ("err".to_string(), StatusTone::Err)
    } else if !acct.has_client_credentials {
        ("no secret".to_string(), StatusTone::Warn)
    } else if !acct.has_token {
        ("no token".to_string(), StatusTone::Warn)
    } else if acct.token_expired_without_refresh {
        ("expired".to_string(), StatusTone::Warn)
    } else {
        ("ok".to_string(), StatusTone::Ok)
    }
}

fn apple_account_status_meta(apple: &AppleAccountSnapshot) -> (String, StatusTone) {
    match (apple.reminders_auth, &apple.subtasks_probe) {
        (
            RemindersAccessState::Denied
            | RemindersAccessState::Restricted
            | RemindersAccessState::WriteOnly,
            _,
        ) => ("denied".to_string(), StatusTone::Warn),
        (RemindersAccessState::NotDetermined, _) => ("not set".to_string(), StatusTone::Subtle),
        (_, Some(SubtasksProbeState::Available { readable_dbs })) => {
            (format!("{readable_dbs} db"), StatusTone::Subtle)
        }
        (RemindersAccessState::FullAccess, _) => ("flat".to_string(), StatusTone::Subtle),
        _ => ("n/a".to_string(), StatusTone::Subtle),
    }
}

fn link_metadata_label(link: &LinkSnapshot) -> String {
    match (link.only_scheduled, link.include_completed) {
        (true, false) => "sched · no done".to_string(),
        (true, true) => "scheduled".to_string(),
        (false, false) => "no done".to_string(),
        (false, true) => {
            if link.endpoints.len() >= 2
                && link
                    .endpoints
                    .iter()
                    .all(|endpoint| endpoint.starts_with("google:"))
            {
                format!("{} google", link.endpoints.len())
            } else {
                format!("{} lists", link.endpoints.len())
            }
        }
    }
}

fn status_bar_service_label(snapshot: &DashboardSnapshot) -> String {
    let name = snapshot.capabilities.service_manager_name;
    match &snapshot.service {
        ServiceSnapshot::Status { loaded: true, .. } => format!("{name} active"),
        ServiceSnapshot::Status {
            installed: true,
            loaded: false,
            ..
        } => format!("{name} stopped"),
        ServiceSnapshot::Status {
            installed: false,
            loaded: false,
            ..
        } => format!("{name} not installed"),
        ServiceSnapshot::Unavailable => format!("{name} unavailable"),
        ServiceSnapshot::Error(_) => format!("{name} error"),
    }
}

pub(crate) fn format_conflict_policy(policy: ConflictPolicy) -> &'static str {
    match policy {
        ConflictPolicy::NewestWins => "newest_wins",
        ConflictPolicy::GoogleWins => "google_wins",
        ConflictPolicy::AppleWins => "apple_wins",
    }
}

pub(crate) fn format_snooze_sync_mode(mode: SnoozeSyncMode) -> &'static str {
    match mode {
        SnoozeSyncMode::Reschedule => "reschedule",
        SnoozeSyncMode::LocalOnly => "local_only",
    }
}

fn format_poll_interval(secs: u64) -> String {
    if secs >= 3600 && secs.is_multiple_of(3600) {
        format!("{}h", secs / 3600)
    } else if secs >= 60 && secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockedSelection {
    pub(crate) preselected_group: Option<String>,
    pub(crate) warnings: Vec<String>,
}

/// Resolves the dialog target scope and scoped warnings for a blocked [`SyncReport`].
///
/// Single-group blocks preselect that link with only its own warnings; multi-group blocks (or
/// reports lacking a specific blocked group flag) leave the selection unset and surface the full
/// report warnings so the user explicitly chooses the target scope.
pub(crate) fn blocked_selection_from_report(report: &SyncReport) -> Option<BlockedSelection> {
    if !report.deletes_blocked {
        return None;
    }
    let blocked_groups: Vec<_> = report
        .groups
        .iter()
        .filter(|group| group.deletes_blocked)
        .collect();
    match blocked_groups.as_slice() {
        [single] => Some(BlockedSelection {
            preselected_group: Some(single.group_id.clone()),
            warnings: single.warnings.clone(),
        }),
        _ => Some(BlockedSelection {
            preselected_group: None,
            warnings: report.warnings.clone(),
        }),
    }
}

/// Returns the heading and fallback message matching the trigger of a blocked sync run.
pub(crate) fn blocked_run_banner_copy(run: &SyncRunRecord) -> (&'static str, &'static str) {
    match run.trigger {
        TriggerKind::Manual => (
            "Mass deletes blocked by manual sync",
            "A recent manual sync blocked mass deletions.",
        ),
        TriggerKind::Poll
        | TriggerKind::FullReconcile
        | TriggerKind::AppleChanged
        | TriggerKind::SystemWake => (
            "Mass deletes blocked by daemon",
            "A recent background sync blocked mass deletions.",
        ),
    }
}

/// Suppresses the global blocked banner when the active link already displays the targeted
/// per-link blocked banner for that same block event.
pub(crate) fn should_show_global_blocked_banner(
    latest_blocked_run: Option<&SyncRunRecord>,
    route: &Route,
    blocked_group_id: Option<&str>,
    blocked_recorded_at: Option<DateTime<Utc>>,
) -> bool {
    let Some(run) = latest_blocked_run else {
        return false;
    };
    if let Some(recorded_at) = blocked_recorded_at
        && run.finished_at > recorded_at
    {
        return true;
    }
    !matches!(
        (route, blocked_group_id),
        (Route::Link { group_id }, Some(blocked_id)) if group_id == blocked_id
    )
}

fn format_debounce(ms: u64) -> String {
    if ms >= 1000 {
        if ms.is_multiple_of(1000) {
            format!("{}s", ms / 1000)
        } else {
            format!("{:.1}s", ms as f64 / 1000.0)
        }
    } else {
        format!("{ms}ms")
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use tasktwine_core::model::{GroupSyncReport, SyncReport, TriggerKind};
    use tasktwine_core::store::SyncRunRecord;

    use crate::state::Route;

    use super::{
        BlockedSelection, blocked_run_banner_copy, blocked_selection_from_report,
        should_show_global_blocked_banner,
    };

    fn make_run(trigger: TriggerKind, deletes_blocked: bool) -> SyncRunRecord {
        let now = Utc::now();
        SyncRunRecord {
            id: Some(1),
            trigger,
            started_at: now,
            finished_at: now,
            dry_run: false,
            success: true,
            created: 0,
            updated: 0,
            completed: 0,
            reopened: 0,
            deleted: 0,
            conflicts: 0,
            skipped: 0,
            deletes_blocked,
            elicitation_blocked: false,
            warnings: Vec::new(),
            error_message: None,
        }
    }

    #[test]
    fn blocked_run_banner_copy_matches_trigger_and_deduplicates_active_link() {
        let manual = make_run(TriggerKind::Manual, true);
        let poll = make_run(TriggerKind::Poll, true);
        assert_eq!(
            blocked_run_banner_copy(&manual).0,
            "Mass deletes blocked by manual sync"
        );
        assert_eq!(
            blocked_run_banner_copy(&poll).0,
            "Mass deletes blocked by daemon"
        );

        let personal = Route::Link {
            group_id: "personal".to_string(),
        };
        let work = Route::Link {
            group_id: "work".to_string(),
        };
        assert!(!should_show_global_blocked_banner(
            Some(&manual),
            &personal,
            Some("personal"),
            Some(manual.finished_at),
        ));
        let older_manual = SyncRunRecord {
            finished_at: manual.finished_at - chrono::Duration::seconds(5),
            ..manual.clone()
        };
        assert!(!should_show_global_blocked_banner(
            Some(&older_manual),
            &personal,
            Some("personal"),
            Some(manual.finished_at),
        ));
        let newer_daemon = SyncRunRecord {
            id: Some(2),
            trigger: TriggerKind::Poll,
            finished_at: manual.finished_at + chrono::Duration::seconds(5),
            ..manual.clone()
        };
        assert!(should_show_global_blocked_banner(
            Some(&newer_daemon),
            &personal,
            Some("personal"),
            Some(manual.finished_at),
        ));
        assert!(should_show_global_blocked_banner(
            Some(&manual),
            &work,
            Some("personal"),
            Some(manual.finished_at),
        ));
        assert!(should_show_global_blocked_banner(
            Some(&poll),
            &Route::Diagnostics,
            Some("personal"),
            Some(poll.finished_at),
        ));
        assert!(!should_show_global_blocked_banner(
            None,
            &Route::Diagnostics,
            Some("personal"),
            None,
        ));
    }

    #[test]
    fn blocked_selection_from_report_scopes_single_group_and_requires_choice_for_multiple() {
        let now = Utc::now();
        let unblocked = SyncReport::from_groups(TriggerKind::Manual, now, now, true, Vec::new());
        assert_eq!(blocked_selection_from_report(&unblocked), None);

        let single_blocked = SyncReport::from_groups(
            TriggerKind::Manual,
            now,
            now,
            true,
            vec![
                GroupSyncReport {
                    group_id: "personal".to_string(),
                    deletes_blocked: true,
                    warnings: vec!["personal warning".to_string()],
                    ..Default::default()
                },
                GroupSyncReport {
                    group_id: "work".to_string(),
                    deletes_blocked: false,
                    warnings: vec!["work warning".to_string()],
                    ..Default::default()
                },
            ],
        );
        assert_eq!(
            blocked_selection_from_report(&single_blocked),
            Some(BlockedSelection {
                preselected_group: Some("personal".to_string()),
                warnings: vec!["personal warning".to_string()],
            })
        );

        let multi_blocked = SyncReport::from_groups(
            TriggerKind::Manual,
            now,
            now,
            false,
            vec![
                GroupSyncReport {
                    group_id: "personal".to_string(),
                    deletes_blocked: true,
                    warnings: vec!["personal warning".to_string()],
                    ..Default::default()
                },
                GroupSyncReport {
                    group_id: "work".to_string(),
                    deletes_blocked: true,
                    warnings: vec!["work warning".to_string()],
                    ..Default::default()
                },
            ],
        );
        assert_eq!(
            blocked_selection_from_report(&multi_blocked),
            Some(BlockedSelection {
                preselected_group: None,
                warnings: vec!["personal warning".to_string(), "work warning".to_string()],
            })
        );
    }
}
