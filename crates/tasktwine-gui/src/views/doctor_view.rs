//! Diagnostics (`Doctor`) view presenting categorized checks and remediation actions.

use std::path::Path;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Disableable as _, IconName, Sizable as _, WindowExt as _};
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use tasktwine_service::doctor::{
    CheckSeverity, DoctorAction, DoctorCategory, DoctorCheck, DoctorReport,
};
use tasktwine_service::platform::{self, PermissionTarget};

use crate::state::Route;
use crate::theme::TaskTwinePalette;
use crate::workspace::{StatusTone, WorkspaceView};

const CATEGORY_ORDER: [DoctorCategory; 7] = [
    DoctorCategory::Config,
    DoctorCategory::StateDb,
    DoctorCategory::BinarySigning,
    DoctorCategory::TokenStore,
    DoctorCategory::SyncLinks,
    DoctorCategory::GoogleAccount,
    DoctorCategory::AppleReminders,
];

/// Background execution state for the diagnostic audit.
#[derive(Debug, Clone, Default)]
pub enum DoctorViewState {
    #[default]
    Idle,
    Running,
    Ready(DoctorReport),
}

fn severity_tone(severity: CheckSeverity) -> StatusTone {
    match severity {
        CheckSeverity::Ok => StatusTone::Ok,
        CheckSeverity::Warn => StatusTone::Warn,
        CheckSeverity::Fail => StatusTone::Err,
    }
}

fn reveal_action_label(path: &Path, file_manager_name: &str) -> String {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if path.extension().and_then(|ext| ext.to_str()) == Some("app") {
        format!("Reveal {file_name}")
    } else if file_name == "tasktwine" {
        "Reveal tasktwine CLI".to_string()
    } else if file_name == "config.toml" {
        "Reveal config.toml".to_string()
    } else if file_name == "state.sqlite3" {
        "Reveal state.sqlite3".to_string()
    } else {
        format!("Reveal in {file_manager_name}")
    }
}

fn execute_doctor_action(
    view: &mut WorkspaceView,
    action: DoctorAction,
    window: &mut Window,
    cx: &mut Context<WorkspaceView>,
) {
    match action {
        DoctorAction::OpenRemindersSettings => {
            view.open_permission_settings_action(PermissionTarget::Reminders, window, cx);
        }
        DoctorAction::OpenFullDiskAccessSettings => {
            view.open_permission_settings_action(PermissionTarget::FullDiskAccess, window, cx);
        }
        DoctorAction::RevealPath(path) => {
            if !path.exists() {
                window.push_notification(
                    Notification::warning(format!("Path does not exist yet: {}", path.display())),
                    cx,
                );
                return;
            }
            if let Err(err) = platform::reveal_in_file_manager(&path) {
                window.push_notification(
                    Notification::error(format!("Could not reveal '{}': {err}", path.display())),
                    cx,
                );
            }
        }
        DoctorAction::SignInGoogleAccount(account) => {
            view.start_google_oauth(account, window, cx);
        }
    }
}

/// Renders the categorized `Doctor` diagnostics view with contextual remediation buttons.
pub fn render_doctor_view(view: &WorkspaceView, cx: &mut Context<WorkspaceView>) -> AnyElement {
    let palette = view.palette;
    let mono_font = view.mono_font(cx);
    let running = matches!(view.doctor_state, DoctorViewState::Running);
    let summary = match &view.doctor_state {
        DoctorViewState::Idle => "Run diagnostics to check configuration, state DB, signing, token store, and provider access.".to_string(),
        DoctorViewState::Running => "Running diagnostic checks…".to_string(),
        DoctorViewState::Ready(report) => {
            let ok_count = report
                .checks
                .iter()
                .filter(|check| check.severity == CheckSeverity::Ok)
                .count();
            format!(
                "{ok_count} ok · {} warning{} · {} failure{}",
                report.warning_count,
                if report.warning_count == 1 { "" } else { "s" },
                report.failure_count,
                if report.failure_count == 1 { "" } else { "s" },
            )
        }
    };

    let body: AnyElement = match &view.doctor_state {
        DoctorViewState::Idle => render_doctor_empty_state(palette, false, cx).into_any_element(),
        DoctorViewState::Running => render_doctor_empty_state(palette, true, cx).into_any_element(),
        DoctorViewState::Ready(report) => {
            let file_manager_name = view.state.capabilities.file_manager_name;
            let sections: Vec<AnyElement> = CATEGORY_ORDER
                .iter()
                .filter_map(|category| {
                    let checks: Vec<(usize, &DoctorCheck)> = report
                        .checks
                        .iter()
                        .enumerate()
                        .filter(|(_, check)| check.category == *category)
                        .collect();
                    if checks.is_empty() {
                        return None;
                    }
                    Some(
                        render_category_section(
                            palette,
                            mono_font.clone(),
                            *category,
                            &checks,
                            file_manager_name,
                            cx,
                        )
                        .into_any_element(),
                    )
                })
                .collect();

            div()
                .id("doctor-results-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(20.))
                .py(px(16.))
                .flex()
                .flex_col()
                .gap(px(14.))
                .children(sections)
                .into_any_element()
        }
    };

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .bg(palette.elevated_surface_color())
        .child(
            div()
                .w_full()
                .px(px(20.))
                .py(px(14.))
                .border_b_1()
                .border_color(palette.border_color())
                .bg(palette.surface_color().opacity(0.45))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(
                            div()
                                .text_size(px(15.))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(palette.text_color())
                                .child("Diagnostics (Doctor)"),
                        )
                        .child(
                            div()
                                .font_family(mono_font)
                                .text_size(px(11.5))
                                .text_color(palette.text_muted_color())
                                .child(summary),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .when(running, |this| this.child(Spinner::new().small()))
                        .child(
                            Button::new("doctor-run-btn")
                                .primary()
                                .small()
                                .disabled(running)
                                .label(if running {
                                    "Running…"
                                } else {
                                    "Run diagnostics"
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.run_doctor_diagnostics(window, cx);
                                })),
                        ),
                ),
        )
        .child(body)
        .into_any_element()
}

fn render_doctor_empty_state(
    palette: TaskTwinePalette,
    running: bool,
    cx: &mut Context<WorkspaceView>,
) -> impl IntoElement {
    div().flex_1().p(px(24.)).child(
        div()
            .max_w(px(560.))
            .p(px(20.))
            .rounded(px(8.))
            .border_1()
            .border_color(palette.border_color())
            .bg(palette.surface_color().opacity(0.45))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .when(running, |this| this.child(Spinner::new().small()))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(palette.text_color())
                            .child(if running {
                                "Inspecting configuration and providers…"
                            } else {
                                "Diagnostics have not run yet"
                            }),
                    ),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(palette.text_muted_color())
                    .child(
                        "Doctor checks config.toml, SQLite state, code signing and Info.plist metadata, token store access, Google Tasks reachability, and Apple Reminders permissions.",
                    ),
            )
            .when(!running, |this| {
                this.child(
                    div().pt(px(2.)).child(
                        Button::new("doctor-empty-run-btn")
                            .outline()
                            .small()
                            .label("Run diagnostics")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.run_doctor_diagnostics(window, cx);
                            })),
                    ),
                )
            }),
    )
}

fn render_category_section(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    category: DoctorCategory,
    checks: &[(usize, &DoctorCheck)],
    file_manager_name: &str,
    cx: &mut Context<WorkspaceView>,
) -> impl IntoElement {
    div()
        .w_full()
        .max_w(px(860.))
        .rounded(px(8.))
        .border_1()
        .border_color(palette.border_color())
        .bg(palette.elevated_surface_color())
        .flex()
        .flex_col()
        .child(
            div()
                .w_full()
                .px(px(14.))
                .py(px(8.))
                .border_b_1()
                .border_color(palette.border_color())
                .bg(palette.surface_color().opacity(0.6))
                .font_family(mono_font.clone())
                .text_size(px(11.))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(palette.text_subtle_color())
                .child(category.label().to_uppercase()),
        )
        .children({
            let mut rows = Vec::with_capacity(checks.len());
            for (pos, (global_idx, check)) in checks.iter().enumerate() {
                let is_last = pos + 1 == checks.len();
                rows.push(render_check_row(
                    palette,
                    mono_font.clone(),
                    *global_idx,
                    check,
                    is_last,
                    file_manager_name,
                    cx,
                ));
            }
            rows
        })
}

fn render_check_row(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    idx: usize,
    check: &DoctorCheck,
    is_last: bool,
    file_manager_name: &str,
    cx: &mut Context<WorkspaceView>,
) -> impl IntoElement + use<> {
    let tone = severity_tone(check.severity);
    let badge_text = format!("[{}]", check.severity.as_tag());
    let detail = check.detail.trim().to_string();
    let action_opt = check.action.clone();
    let show_open_settings = (check.category == DoctorCategory::BinarySigning
        && check.title == "Ad-hoc signing with Keychain token store")
        || (check.category == DoctorCategory::TokenStore && check.severity == CheckSeverity::Fail);
    let show_add_account = check.category == DoctorCategory::GoogleAccount
        && check.title == "No Google accounts configured";
    let show_service_logs =
        check.category == DoctorCategory::BinarySigning && check.title == "Daemon binary not found";
    let show_open_links = check.category == DoctorCategory::SyncLinks;

    div()
        .w_full()
        .px(px(14.))
        .py(px(10.))
        .when(!is_last, |this| {
            this.border_b_1().border_color(palette.border_color())
        })
        .flex()
        .flex_row()
        .items_start()
        .justify_between()
        .gap(px(12.))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(10.))
                .child(
                    div()
                        .flex_shrink_0()
                        .mt(px(1.))
                        .px(px(6.))
                        .py(px(1.5))
                        .rounded(px(4.))
                        .bg(tone.bg(palette))
                        .font_family(mono_font.clone())
                        .text_size(px(10.5))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(tone.fg(palette))
                        .child(badge_text),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(palette.text_color())
                                .child(check.title.clone()),
                        )
                        .when(!detail.is_empty(), |this| {
                            this.child(
                                div()
                                    .font_family(mono_font.clone())
                                    .text_size(px(11.5))
                                    .text_color(palette.text_muted_color())
                                    .child(detail),
                            )
                        }),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_end()
                .gap(px(6.))
                .when_some(action_opt, |this, action| {
                    let label = match &action {
                        DoctorAction::OpenRemindersSettings => {
                            "Open Reminders Settings".to_string()
                        }
                        DoctorAction::OpenFullDiskAccessSettings => {
                            "Open Full Disk Access".to_string()
                        }
                        DoctorAction::RevealPath(path) => {
                            reveal_action_label(path, file_manager_name)
                        }
                        DoctorAction::SignInGoogleAccount(_) => "Sign in".to_string(),
                    };
                    let icon = match &action {
                        DoctorAction::RevealPath(_) => Some(IconName::FolderOpen),
                        DoctorAction::OpenRemindersSettings
                        | DoctorAction::OpenFullDiskAccessSettings => Some(IconName::Settings),
                        DoctorAction::SignInGoogleAccount(_) => None,
                    };
                    let mut button =
                        Button::new(SharedString::from(format!("doctor-action-{idx}")))
                            .outline()
                            .xsmall()
                            .label(label);
                    if let Some(icon_name) = icon {
                        button = button.icon(icon_name);
                    }
                    this.child(button.on_click(cx.listener(move |this, _, window, cx| {
                        execute_doctor_action(this, action.clone(), window, cx);
                    })))
                })
                .when(show_open_settings, |this| {
                    this.child(
                        Button::new(SharedString::from(format!("doctor-settings-{idx}")))
                            .outline()
                            .xsmall()
                            .icon(IconName::Settings)
                            .label("Open Settings")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_route_with_window(Route::Settings, window, cx);
                            })),
                    )
                })
                .when(show_add_account, |this| {
                    this.child(
                        Button::new(SharedString::from(format!("doctor-add-account-{idx}")))
                            .outline()
                            .xsmall()
                            .icon(IconName::Plus)
                            .label("Add account")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_add_account_dialog(window, cx);
                            })),
                    )
                })
                .when(show_service_logs, |this| {
                    this.child(
                        Button::new(SharedString::from(format!("doctor-service-logs-{idx}")))
                            .outline()
                            .xsmall()
                            .icon(IconName::SquareTerminal)
                            .label("Service & Logs")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_route_with_window(Route::ServiceLogs, window, cx);
                            })),
                    )
                })
                .when(show_open_links, |this| {
                    this.child(
                        Button::new(SharedString::from(format!("doctor-open-settings-{idx}")))
                            .outline()
                            .xsmall()
                            .icon(IconName::Settings)
                            .label("Settings")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_route_with_window(Route::Settings, window, cx);
                            })),
                    )
                }),
        )
}
