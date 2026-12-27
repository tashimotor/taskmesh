//! Main GPUI workspace window shell, navigation sidebar, menus, and live refresh loop.

use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::status_bar::StatusBar;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, TitleBar,
};
use gpui_kit::{
    AnyElement, App, Bounds, Context, FocusHandle, InteractiveElement as _, IntoElement,
    KeyBinding, Menu, MenuItem, MouseButton, OsAction, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, SystemMenuType, Task, Window,
    WindowBounds, WindowOptions, div, prelude::FluentBuilder as _, px, size,
};
use tasktwine_core::config::{ConflictPolicy, SnoozeSyncMode, TokenStoreKind};
use tasktwine_core::store::SyncRunRecord;
use tasktwine_service::dashboard::{
    AppleAccountSnapshot, DashboardSnapshot, GUI_RECENT_RUNS_LIMIT, GoogleAccountSnapshot,
    LinkSnapshot, ServiceSnapshot, collect_snapshot_with_runs_limit, format_relative_time,
    refresh_live_state, should_show_apple_account,
};
use tasktwine_service::paths::AppPaths;
use tasktwine_service::platform::{RemindersAccessState, SubtasksProbeState};

use crate::runtime::AppRuntime;
use crate::state::{LinkTab, Route, WorkspaceState, default_route_for_snapshot};
use crate::theme::{TaskTwinePalette, apply_theme};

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
enum StatusTone {
    Ok,
    Accent,
    Warn,
    Err,
    Subtle,
}

impl StatusTone {
    fn fg(self, palette: TaskTwinePalette) -> gpui_kit::Hsla {
        match self {
            Self::Ok => palette.status_ok_color(),
            Self::Accent => palette.status_accent_color(),
            Self::Warn => palette.status_warn_color(),
            Self::Err => palette.status_err_color(),
            Self::Subtle => palette.text_subtle_color(),
        }
    }

    fn bg(self, palette: TaskTwinePalette) -> gpui_kit::Hsla {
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

/// Root workspace view hosting the titlebar, sidebar, banner slots, routed content, and statusbar.
pub struct WorkspaceView {
    pub state: WorkspaceState,
    pub runtime: AppRuntime,
    pub palette: TaskTwinePalette,
    pub focus_handle: FocusHandle,
    initial_route_applied: bool,
    is_refreshing_live: bool,
    snapshot_generation: u64,
    _appearance_subscription: Subscription,
    _snapshot_task: Option<Task<()>>,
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

        window.on_window_should_close(cx, |_window, _cx| true);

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
                            view.state.reconcile_route(&snapshot);
                            view.state.capabilities = snapshot.capabilities;
                            view.state.snapshot = Some(snapshot);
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
            initial_route_applied: false,
            is_refreshing_live: false,
            snapshot_generation: 0,
            _appearance_subscription: appearance_subscription,
            _snapshot_task: None,
            _live_refresh_task: live_refresh_task,
        };
        view.request_full_refresh(cx);
        view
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
                    view.state.capabilities = snapshot.capabilities;
                    view.state.snapshot = Some(snapshot);
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn navigate(&mut self, route: Route, cx: &mut Context<Self>) {
        self.state.route = route;
        self.state.status_banner = None;
        cx.notify();
    }

    fn show_pending_notice(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.state.status_banner = Some(message.into());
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
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.navigate(Route::ServiceLogs, cx);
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
                        cx.listener(move |this, _, _, cx| {
                            this.navigate(
                                Route::GoogleAccount {
                                    account: target_account.clone(),
                                },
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
                        cx.listener(|this, _, _, cx| {
                            this.navigate(Route::AppleAccount, cx);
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
                        cx.listener(move |this, _, _, cx| {
                            this.navigate(
                                Route::Link {
                                    group_id: group_id.clone(),
                                },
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
                        cx.listener(|this, _, _, cx| this.navigate(Route::Diagnostics, cx)),
                    ))
                    .child(self.sidebar_nav_item(
                        "sidebar-system-service".into(),
                        IconName::SquareTerminal,
                        "Service & Logs",
                        self.state.route == Route::ServiceLogs,
                        cx.listener(|this, _, _, cx| this.navigate(Route::ServiceLogs, cx)),
                    ))
                    .child(self.sidebar_nav_item(
                        "sidebar-system-settings".into(),
                        IconName::Settings,
                        "Settings",
                        self.state.route == Route::Settings,
                        cx.listener(|this, _, _, cx| this.navigate(Route::Settings, cx)),
                    ))
                    .child(self.sidebar_nav_item(
                        "sidebar-system-onboarding".into(),
                        IconName::BookOpen,
                        "Setup Wizard",
                        self.state.route == Route::Onboarding,
                        cx.listener(|this, _, _, cx| this.navigate(Route::Onboarding, cx)),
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
                let target_label = if id == "sidebar-add-account" {
                    "Add Account dialog is available in the account management workflow."
                } else {
                    "Add Sync Link dialog is available in the link management workflow."
                };
                this.child(
                    Button::new(id)
                        .ghost()
                        .xsmall()
                        .icon(IconName::Plus)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.show_pending_notice(target_label, cx);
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
        let warnings_text = if run.warnings.is_empty() {
            "A recent background sync blocked mass deletions.".to_string()
        } else {
            run.warnings.join(" · ")
        };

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
                                    .child("Mass deletes blocked by daemon"),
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
                            .label("Preview dry run (all)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_pending_notice(
                                    "Dry run preview will be triggered from the sync workflow.",
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new("banner-allow-mass-delete")
                            .warning()
                            .xsmall()
                            .label("Allow mass delete once…")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_pending_notice(
                                    "Mass delete confirmation dialog will be wired in the sync workflow.",
                                    cx,
                                );
                            })),
                    ),
            )
    }

    fn render_content(&self, cx: &mut Context<Self>) -> AnyElement {
        match &self.state.route {
            Route::Link { group_id } => self.render_link_shell(group_id, cx).into_any_element(),
            Route::GoogleAccount { account } => self
                .render_google_account_placeholder(account, cx)
                .into_any_element(),
            Route::AppleAccount => self.render_apple_account_placeholder(cx).into_any_element(),
            Route::Diagnostics => self.render_diagnostics_placeholder(cx).into_any_element(),
            Route::ServiceLogs => self.render_service_logs_placeholder(cx).into_any_element(),
            Route::Settings => self.render_settings_placeholder(cx).into_any_element(),
            Route::Onboarding => self.render_onboarding_placeholder(cx).into_any_element(),
        }
    }

    fn render_link_shell(&self, group_id: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let mono_font = cx.theme().mono_font_family.clone();
        let snapshot = self.state.snapshot.as_ref();
        let link = snapshot.and_then(|s| s.links.iter().find(|item| item.id == group_id));
        let sync_busy = self.state.sync_progress.is_some();

        let endpoints_label = link
            .map(|l| l.endpoints.join(" ↔ "))
            .unwrap_or_else(|| "No endpoints loaded".to_string());
        let conflict_label = snapshot
            .and_then(|s| s.sync_config.as_ref())
            .map(|cfg| format!("conflict: {}", format_conflict_policy(cfg.conflict_policy)))
            .unwrap_or_else(|| "conflict: —".to_string());
        let snooze_label = snapshot
            .and_then(|s| s.sync_config.as_ref())
            .map(|cfg| format!("snooze: {}", format_snooze_sync_mode(cfg.snooze_sync_mode)))
            .unwrap_or_else(|| "snooze: —".to_string());
        let last_sync_label = match (snapshot, link.and_then(|l| l.last_successful_sync_at)) {
            (Some(snap), Some(ts)) => format!("last: {}", format_relative_time(snap.now, ts)),
            _ => "last: never".to_string(),
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .px(px(0.))
                    .pr(px(12.))
                    .border_b_1()
                    .border_color(palette.border_color())
                    .bg(palette.surface_color())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_stretch()
                            .child(self.link_tab_button(
                                "tab-link-tasks".into(),
                                format!("{group_id} · Link"),
                                self.state.link_tab == LinkTab::Tasks,
                                cx.listener(|this, _, _, cx| {
                                    this.state.link_tab = LinkTab::Tasks;
                                    cx.notify();
                                }),
                            ))
                            .child(self.link_tab_button(
                                "tab-link-runs".into(),
                                "Sync Runs (All)".to_string(),
                                self.state.link_tab == LinkTab::SyncRuns,
                                cx.listener(|this, _, _, cx| {
                                    this.state.link_tab = LinkTab::SyncRuns;
                                    cx.notify();
                                }),
                            )),
                    )
                    .child(
                        div()
                            .py(px(5.))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                Button::new("link-action-edit")
                                    .outline()
                                    .xsmall()
                                    .disabled(sync_busy)
                                    .label("Edit")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_pending_notice(
                                            "Edit Sync Link dialog is wired in the link management workflow.",
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("link-action-dry-run")
                                    .outline()
                                    .xsmall()
                                    .disabled(sync_busy)
                                    .label("Dry run")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_pending_notice(
                                            "Dry run execution is wired in the sync workflow.",
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("link-action-full-sync")
                                    .outline()
                                    .xsmall()
                                    .disabled(sync_busy)
                                    .label("Full sync")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_pending_notice(
                                            "Full sync execution is wired in the sync workflow.",
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("link-action-sync-now")
                                    .primary()
                                    .xsmall()
                                    .disabled(sync_busy)
                                    .label(if sync_busy { "Syncing…" } else { "Sync now" })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_pending_notice(
                                            "Manual sync execution is wired in the sync workflow.",
                                            cx,
                                        );
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .px(px(16.))
                    .py(px(9.))
                    .border_b_1()
                    .border_color(palette.border_color())
                    .bg(palette.surface_color().opacity(0.6))
                    .font_family(mono_font.clone())
                    .text_size(px(11.5))
                    .text_color(palette.text_subtle_color())
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_color(palette.text_muted_color())
                            .child(endpoints_label),
                    )
                    .child(conflict_label)
                    .child(snooze_label)
                    .child(last_sync_label),
            )
            .when_some(link.and_then(|l| l.warning.as_ref()), |this, warning| {
                this.child(
                    div()
                        .w_full()
                        .px(px(16.))
                        .py(px(8.))
                        .border_b_1()
                        .border_color(palette.status_warn_color().opacity(0.3))
                        .bg(palette.status_warn_bg_color())
                        .text_size(px(12.))
                        .text_color(palette.status_warn_color())
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            Icon::new(IconName::TriangleAlert)
                                .size(px(13.))
                                .text_color(palette.status_warn_color()),
                        )
                        .child(warning.clone()),
                )
            })
            .child(match self.state.link_tab {
                LinkTab::Tasks => self.render_placeholder_card(
                    "Tasks",
                    &format!("Cached read-only task view for '{group_id}'."),
                    "Task filtering, subtask hierarchy, and the task inspector render here.",
                ),
                LinkTab::SyncRuns => {
                    let count = snapshot.map(|s| s.recent_runs.len()).unwrap_or(0);
                    self.render_placeholder_card(
                        "Sync Runs (All)",
                        &format!("{count} recent run(s) loaded from state.sqlite3."),
                        "Global run history with expandable warnings and counters renders here.",
                    )
                }
            })
    }

    fn link_tab_button(
        &self,
        id: SharedString,
        label: String,
        active: bool,
        on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        let palette = self.palette;
        div()
            .id(id)
            .relative()
            .px(px(14.))
            .py(px(8.5))
            .border_r_1()
            .border_color(palette.border_color())
            .when(active, |this| {
                this.bg(palette.elevated_surface_color()).child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h(px(2.))
                        .bg(palette.text_color()),
                )
            })
            .cursor_pointer()
            .on_click(on_click)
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
            .child(label)
    }

    fn render_google_account_placeholder(
        &self,
        account: &str,
        _cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let detail = self
            .state
            .snapshot
            .as_ref()
            .and_then(|s| s.google_accounts.iter().find(|a| a.account == account))
            .map(|acct| {
                format!(
                    "Credentials: {} · Token: {}",
                    if acct.has_client_credentials {
                        "present"
                    } else {
                        "missing"
                    },
                    if acct.has_token { "present" } else { "missing" }
                )
            })
            .unwrap_or_else(|| "Account status unavailable.".to_string());
        self.render_placeholder_card(
            &format!("google:{account}"),
            &detail,
            "OAuth sign-in, remote list inspection, credential import, and removal render here.",
        )
    }

    fn render_apple_account_placeholder(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        let detail = self
            .state
            .snapshot
            .as_ref()
            .map(|s| {
                let (label, _) = apple_account_status_meta(&s.apple);
                format!(
                    "EventKit access: {:?} · Subtasks SQLite: {label}",
                    s.apple.reminders_auth
                )
            })
            .unwrap_or_else(|| "Apple Reminders status unavailable.".to_string());
        self.render_placeholder_card(
            "apple:reminders",
            &detail,
            "Reminders permission controls, Full Disk Access links, and list inspection render here.",
        )
    }

    fn render_diagnostics_placeholder(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        self.render_placeholder_card(
            "Diagnostics",
            "Local config, state database, signing, token store, and provider checks.",
            "Structured doctor audit results and remediation actions render here.",
        )
    }

    fn render_service_logs_placeholder(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        let service_name = self.state.capabilities.service_manager_name;
        let detail = self
            .state
            .snapshot
            .as_ref()
            .map(|s| format!("{service_name}: {}", status_bar_service_label(s)))
            .unwrap_or_else(|| format!("{service_name}: loading…"));
        self.render_placeholder_card(
            "Service & Logs",
            &detail,
            "Background service controls and filtered log tail viewer render here.",
        )
    }

    fn render_settings_placeholder(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        let detail = self
            .state
            .snapshot
            .as_ref()
            .map(|s| {
                if let Some(err) = &s.config_error {
                    format!("Config error: {err}")
                } else {
                    format!("Config path: {}", s.config_path.display())
                }
            })
            .unwrap_or_else(|| format!("Config path: {}", self.state.paths.config_path.display()));
        self.render_placeholder_card(
            "Settings",
            &detail,
            "Structured config.toml editor for sync, security, and provider settings renders here.",
        )
    }

    fn render_onboarding_placeholder(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        let detail = if self
            .state
            .snapshot
            .as_ref()
            .is_some_and(|s| !s.config_exists)
        {
            "No config.toml found yet. Ready to guide initial setup."
        } else {
            "Walk through account setup, sync link creation, and background service installation."
        };
        self.render_placeholder_card(
            "Setup Wizard",
            detail,
            "Guided onboarding steps render here.",
        )
    }

    fn render_placeholder_card(&self, title: &str, summary: &str, hint: &str) -> gpui_kit::Div {
        let palette = self.palette;
        div().flex_1().p(px(24.)).child(
            div()
                .max_w(px(620.))
                .p(px(20.))
                .rounded(px(10.))
                .border_1()
                .border_color(palette.border_color())
                .bg(palette.surface_color().opacity(0.45))
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(15.))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(palette.text_color())
                        .child(title.to_string()),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(palette.text_muted_color())
                        .child(summary.to_string()),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(palette.text_subtle_color())
                        .child(hint.to_string()),
                ),
        )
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
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_pending_notice(
                                    "Command palette (⌘K) is available in the command workflow.",
                                    cx,
                                );
                            }))
                            .child("⌘K"),
                    ),
            )
    }
}

impl Render for WorkspaceView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let blocked_run = self
            .state
            .snapshot
            .as_ref()
            .and_then(|snap| snap.latest_blocked_run.clone());
        let config_error = self
            .state
            .snapshot
            .as_ref()
            .and_then(|snap| snap.config_error.clone());
        let status_banner = self.state.status_banner.clone();

        div()
            .key_context("TaskTwineWorkspace")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &Quit, _, cx| {
                this.runtime.cancel_active_oauth();
                cx.quit();
            }))
            .on_action(|_: &CloseWindow, window, _| {
                window.remove_window();
            })
            .on_action(cx.listener(|this, _: &Refresh, _, cx| {
                this.request_full_refresh(cx);
            }))
            .on_action(cx.listener(|this, _: &SyncNow, _, cx| {
                this.show_pending_notice(
                    "Manual sync execution is wired in the sync workflow.",
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &OpenCommandPalette, _, cx| {
                this.show_pending_notice(
                    "Command palette (⌘K) is available in the command workflow.",
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, _, cx| {
                this.navigate(Route::Settings, cx);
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
                            .child(self.render_content(cx)),
                    ),
            )
            .child(self.render_status_bar(cx))
    }
}

fn google_account_status_meta(acct: &GoogleAccountSnapshot) -> (String, StatusTone) {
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

fn format_conflict_policy(policy: ConflictPolicy) -> &'static str {
    match policy {
        ConflictPolicy::NewestWins => "newest_wins",
        ConflictPolicy::GoogleWins => "google_wins",
        ConflictPolicy::AppleWins => "apple_wins",
    }
}

fn format_snooze_sync_mode(mode: SnoozeSyncMode) -> &'static str {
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
