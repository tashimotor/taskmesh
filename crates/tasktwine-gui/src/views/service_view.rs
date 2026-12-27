//! Background service management and filtered daemon log tail viewer.

use std::path::PathBuf;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _, WindowExt as _};
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use tasktwine_service::dashboard::ServiceSnapshot;
use tasktwine_service::platform::{self, ServiceStatusInfo};
use tasktwine_service::service::{
    APP_LOG_PREFIX, LAUNCHD_STDERR_LOG, LAUNCHD_STDOUT_LOG, LogFileSnapshot,
};

use crate::theme::TaskTwinePalette;
use crate::workspace::{StatusTone, WorkspaceView};

/// Available trailing line counts offered in the log viewer toolbar.
pub const LOG_LINE_LIMITS: [usize; 4] = [50, 100, 250, 500];

/// Log file tabs exposed in the Service & Logs viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ServiceLogTab {
    #[default]
    AppLog,
    LaunchdErr,
    LaunchdOut,
}

impl ServiceLogTab {
    /// Returns the display label shown on the tab button.
    pub fn label(self) -> &'static str {
        match self {
            Self::AppLog => APP_LOG_PREFIX,
            Self::LaunchdErr => LAUNCHD_STDERR_LOG,
            Self::LaunchdOut => LAUNCHD_STDOUT_LOG,
        }
    }

    fn matches_snapshot(self, snap: &LogFileSnapshot) -> bool {
        match self {
            Self::AppLog => snap.name == APP_LOG_PREFIX || snap.name.starts_with("tasktwine.log."),
            Self::LaunchdErr => snap.name == LAUNCHD_STDERR_LOG,
            Self::LaunchdOut => snap.name == LAUNCHD_STDOUT_LOG,
        }
    }
}

/// Async loading state for background service logs and metadata.
#[derive(Debug, Clone, Default)]
pub enum ServiceLogsState {
    #[default]
    Idle,
    Loading,
    Ready {
        status: Option<ServiceStatusInfo>,
        status_error: Option<String>,
        daemon_binary: Option<PathBuf>,
        logs: Vec<LogFileSnapshot>,
    },
    Error(String),
}

/// Service lifecycle commands issued from the Service & Logs screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceControlAction {
    Install,
    Start,
    Restart,
    Stop,
    Uninstall,
}

/// Returns log lines matching `query` case-insensitively.
pub fn filter_log_lines<'a>(lines: &'a [String], query: &str) -> Vec<&'a str> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return lines.iter().map(String::as_str).collect();
    }
    lines
        .iter()
        .map(String::as_str)
        .filter(|line| line.to_lowercase().contains(&needle))
        .collect()
}

/// Renders the Service & Logs view with platform-gated lifecycle controls and filtered log tabs.
pub fn render_service_logs_view(
    view: &WorkspaceView,
    cx: &mut Context<WorkspaceView>,
) -> AnyElement {
    let palette = view.palette;
    let mono_font = view.mono_font(cx);
    let caps = view.state.capabilities;

    let (status_info, status_error, daemon_binary, logs, is_loading_logs, logs_error) =
        match &view.service_logs_state {
            ServiceLogsState::Idle => (None, None, None, &[][..], false, None),
            ServiceLogsState::Loading => (None, None, None, &[][..], true, None),
            ServiceLogsState::Ready {
                status,
                status_error,
                daemon_binary,
                logs,
            } => (
                status.as_ref(),
                status_error.as_deref(),
                daemon_binary.as_ref(),
                logs.as_slice(),
                false,
                None,
            ),
            ServiceLogsState::Error(err) => (None, None, None, &[][..], false, Some(err.as_str())),
        };

    let selected_snapshot = logs
        .iter()
        .find(|snap| view.service_log_tab.matches_snapshot(snap));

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
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(
                            div()
                                .text_size(px(15.))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(palette.text_color())
                                .child("Service & Logs"),
                        )
                        .child(
                            div()
                                .font_family(mono_font.clone())
                                .text_size(px(11.5))
                                .text_color(palette.text_muted_color())
                                .child(format!(
                                    "{} · {}",
                                    caps.service_manager_name,
                                    view.state.paths.log_dir.display()
                                )),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .when(is_loading_logs || view.service_action_busy, |this| {
                            this.child(Spinner::new().small())
                        })
                        .child(
                            Button::new("service-logs-reveal-dir")
                                .outline()
                                .small()
                                .icon(IconName::FolderOpen)
                                .label("Reveal folder")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let log_dir = this.state.paths.log_dir.clone();
                                    if !log_dir.exists() {
                                        window.push_notification(
                                            Notification::warning(format!(
                                                "Log directory does not exist yet: {}",
                                                log_dir.display()
                                            )),
                                            cx,
                                        );
                                        return;
                                    }
                                    if let Err(err) = platform::reveal_in_file_manager(&log_dir) {
                                        window.push_notification(
                                            Notification::error(format!(
                                                "Could not reveal log folder: {err}"
                                            )),
                                            cx,
                                        );
                                    }
                                })),
                        )
                        .child(
                            Button::new("service-logs-refresh")
                                .outline()
                                .small()
                                .disabled(is_loading_logs)
                                .label("Refresh")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.reload_service_status_and_logs(cx);
                                    this.request_full_refresh(cx);
                                })),
                        ),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap(px(14.))
                .px(px(20.))
                .py(px(16.))
                .child(render_service_status_card(
                    view,
                    palette,
                    mono_font.clone(),
                    status_info,
                    status_error,
                    daemon_binary,
                    cx,
                ))
                .child(render_logs_panel(
                    view,
                    palette,
                    mono_font,
                    selected_snapshot,
                    is_loading_logs,
                    logs_error,
                    cx,
                )),
        )
        .into_any_element()
}

fn render_service_status_card(
    view: &WorkspaceView,
    palette: TaskTwinePalette,
    mono_font: SharedString,
    status_info: Option<&ServiceStatusInfo>,
    status_error: Option<&str>,
    daemon_binary: Option<&PathBuf>,
    cx: &mut Context<WorkspaceView>,
) -> impl IntoElement {
    let caps = view.state.capabilities;
    let fallback_service = view.state.snapshot.as_ref().map(|snap| &snap.service);

    let (badge_label, tone, installed, loaded, label_text, service_file, program_path, detail) =
        if !caps.supports_background_service {
            (
                "Unsupported",
                StatusTone::Subtle,
                false,
                false,
                caps.service_manager_name.to_string(),
                None,
                None,
                Some(
                    "Background service management is not available on this platform yet."
                        .to_string(),
                ),
            )
        } else if let Some(info) = status_info {
            let (badge, tone) = if !info.available {
                ("Unavailable", StatusTone::Subtle)
            } else if info.loaded {
                ("Running", StatusTone::Ok)
            } else if info.installed {
                ("Stopped", StatusTone::Warn)
            } else {
                ("Not installed", StatusTone::Subtle)
            };
            (
                badge,
                tone,
                info.installed,
                info.loaded,
                info.label.clone(),
                info.service_file_path
                    .as_ref()
                    .map(|p| p.display().to_string()),
                info.program_path
                    .as_ref()
                    .or(daemon_binary)
                    .map(|p| p.display().to_string()),
                info.detail.clone(),
            )
        } else if let Some(err) = status_error {
            (
                "Error",
                StatusTone::Err,
                false,
                false,
                caps.service_manager_name.to_string(),
                None,
                daemon_binary.map(|p| p.display().to_string()),
                Some(err.to_string()),
            )
        } else {
            match fallback_service {
                Some(ServiceSnapshot::Status {
                    label,
                    installed,
                    loaded,
                }) => {
                    let (badge, tone) = if *loaded {
                        ("Running", StatusTone::Ok)
                    } else if *installed {
                        ("Stopped", StatusTone::Warn)
                    } else {
                        ("Not installed", StatusTone::Subtle)
                    };
                    (
                        badge,
                        tone,
                        *installed,
                        *loaded,
                        label.clone(),
                        None,
                        daemon_binary.map(|p| p.display().to_string()),
                        None,
                    )
                }
                Some(ServiceSnapshot::Error(err)) => (
                    "Error",
                    StatusTone::Err,
                    false,
                    false,
                    caps.service_manager_name.to_string(),
                    None,
                    None,
                    Some(err.clone()),
                ),
                Some(ServiceSnapshot::Unavailable) => (
                    "Unavailable",
                    StatusTone::Subtle,
                    false,
                    false,
                    caps.service_manager_name.to_string(),
                    None,
                    None,
                    None,
                ),
                None => (
                    "Loading",
                    StatusTone::Subtle,
                    false,
                    false,
                    caps.service_manager_name.to_string(),
                    None,
                    None,
                    None,
                ),
            }
        };

    let busy = view.service_action_busy;
    let service_file_reveal = status_info.and_then(|info| info.service_file_path.clone());

    div()
        .w_full()
        .p(px(14.))
        .rounded(px(8.))
        .border_1()
        .border_color(palette.border_color())
        .bg(palette.surface_color().opacity(0.4))
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(palette.text_color())
                                .child(caps.service_manager_name),
                        )
                        .child(
                            div()
                                .px(px(7.))
                                .py(px(2.))
                                .rounded(px(4.))
                                .bg(tone.bg(palette))
                                .font_family(mono_font.clone())
                                .text_size(px(10.5))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(tone.fg(palette))
                                .child(badge_label),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(mono_font.clone())
                                .text_size(px(11.))
                                .text_color(palette.text_subtle_color())
                                .child(label_text),
                        ),
                )
                .when(caps.supports_background_service, |this| {
                    this.child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.))
                            .when(!installed, |btns| {
                                btns.child(
                                    Button::new("service-install-btn")
                                        .primary()
                                        .xsmall()
                                        .disabled(busy)
                                        .label("Install")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.perform_service_action(
                                                ServiceControlAction::Install,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                            })
                            .when(installed && !loaded, |btns| {
                                btns.child(
                                    Button::new("service-start-btn")
                                        .primary()
                                        .xsmall()
                                        .disabled(busy)
                                        .label("Start")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.perform_service_action(
                                                ServiceControlAction::Start,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                            })
                            .when(installed && loaded, |btns| {
                                btns.child(
                                    Button::new("service-restart-btn")
                                        .outline()
                                        .xsmall()
                                        .disabled(busy)
                                        .label("Restart")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.perform_service_action(
                                                ServiceControlAction::Restart,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new("service-stop-btn")
                                        .outline()
                                        .xsmall()
                                        .disabled(busy)
                                        .label("Stop")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.perform_service_action(
                                                ServiceControlAction::Stop,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                            })
                            .when(installed, |btns| {
                                btns.child(
                                    Button::new("service-uninstall-btn")
                                        .danger()
                                        .xsmall()
                                        .disabled(busy)
                                        .label("Uninstall")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.confirm_uninstall_service(window, cx);
                                        })),
                                )
                            }),
                    )
                }),
        )
        .when(
            service_file.is_some() || program_path.is_some() || detail.is_some(),
            |this| {
                this.child(
                    div()
                        .pt(px(8.))
                        .border_t_1()
                        .border_color(palette.border_color())
                        .flex()
                        .flex_col()
                        .gap(px(5.))
                        .when_some(service_file, |col, path| {
                            col.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.))
                                    .child(meta_kv(
                                        palette,
                                        mono_font.clone(),
                                        "Service file",
                                        path,
                                    ))
                                    .when_some(service_file_reveal.clone(), |row, reveal_path| {
                                        row.child(
                                            Button::new("service-reveal-plist")
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::FolderOpen)
                                                .label("Reveal")
                                                .on_click(cx.listener(move |_, _, window, cx| {
                                                    if let Err(err) =
                                                        platform::reveal_in_file_manager(
                                                            &reveal_path,
                                                        )
                                                    {
                                                        window.push_notification(
                                                            Notification::error(format!(
                                                                "Could not reveal service file: {err}"
                                                            )),
                                                            cx,
                                                        );
                                                    }
                                                })),
                                        )
                                    }),
                            )
                        })
                        .when_some(program_path, |col, path| {
                            col.child(meta_kv(palette, mono_font.clone(), "Daemon binary", path))
                        })
                        .when_some(detail, |col, text| {
                            col.child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(palette.text_muted_color())
                                    .child(text),
                            )
                        }),
                )
            },
        )
}

fn meta_kv(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    key: &'static str,
    value: String,
) -> impl IntoElement {
    div()
        .min_w_0()
        .flex_1()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .child(
            div()
                .w(px(96.))
                .flex_shrink_0()
                .text_size(px(11.5))
                .text_color(palette.text_subtle_color())
                .child(key),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_family(mono_font)
                .text_size(px(11.5))
                .text_color(palette.text_muted_color())
                .child(value),
        )
}

fn render_logs_panel(
    view: &WorkspaceView,
    palette: TaskTwinePalette,
    mono_font: SharedString,
    selected_snapshot: Option<&LogFileSnapshot>,
    is_loading: bool,
    logs_error: Option<&str>,
    cx: &mut Context<WorkspaceView>,
) -> impl IntoElement {
    let tabs = [
        ServiceLogTab::AppLog,
        ServiceLogTab::LaunchdErr,
        ServiceLogTab::LaunchdOut,
    ];
    let total_lines = selected_snapshot.map_or(0, |snap| snap.lines.len());
    let filtered_lines: Vec<&str> = selected_snapshot
        .map(|snap| filter_log_lines(&snap.lines, &view.log_filter))
        .unwrap_or_default();
    let shown_lines = filtered_lines.len();
    let file_caption = selected_snapshot
        .map(|snap| snap.path.display().to_string())
        .unwrap_or_else(|| {
            view.state
                .paths
                .log_dir
                .join(view.service_log_tab.label())
                .display()
                .to_string()
        });

    div()
        .flex_1()
        .min_h_0()
        .rounded(px(8.))
        .border_1()
        .border_color(palette.border_color())
        .bg(palette.elevated_surface_color())
        .flex()
        .flex_col()
        .child(
            div()
                .w_full()
                .px(px(12.))
                .py(px(8.))
                .border_b_1()
                .border_color(palette.border_color())
                .bg(palette.surface_color().opacity(0.45))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(div().flex().flex_row().items_center().gap(px(4.)).children(
                    tabs.into_iter().map(|tab| {
                        let active = view.service_log_tab == tab;
                        div()
                            .id(SharedString::from(format!(
                                "service-log-tab-{}",
                                tab.label()
                            )))
                            .px(px(9.))
                            .py(px(4.))
                            .rounded(px(5.))
                            .border_1()
                            .border_color(if active {
                                palette.border_variant_color()
                            } else {
                                palette.border_color()
                            })
                            .bg(if active {
                                palette.element_bg_color()
                            } else {
                                palette.elevated_surface_color()
                            })
                            .hover(move |style| {
                                if active {
                                    style
                                } else {
                                    style.bg(palette.surface_color())
                                }
                            })
                            .cursor_pointer()
                            .font_family(mono_font.clone())
                            .text_size(px(11.5))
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
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.service_log_tab = tab;
                                cx.notify();
                            }))
                            .child(tab.label())
                    }),
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .child(div().flex().flex_row().items_center().gap(px(3.)).children(
                            LOG_LINE_LIMITS.into_iter().map(|limit| {
                                let active = view.service_log_lines == limit;
                                div()
                                    .id(SharedString::from(format!("log-lines-{limit}")))
                                    .px(px(6.5))
                                    .py(px(3.))
                                    .rounded(px(4.))
                                    .border_1()
                                    .border_color(if active {
                                        palette.border_variant_color()
                                    } else {
                                        palette.border_color()
                                    })
                                    .bg(if active {
                                        palette.element_bg_color()
                                    } else {
                                        palette.elevated_surface_color()
                                    })
                                    .cursor_pointer()
                                    .font_family(mono_font.clone())
                                    .text_size(px(11.))
                                    .text_color(if active {
                                        palette.text_color()
                                    } else {
                                        palette.text_subtle_color()
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.service_log_lines = limit;
                                        this.reload_service_status_and_logs(cx);
                                    }))
                                    .child(limit.to_string())
                            }),
                        ))
                        .child(
                            div().w(px(210.)).child(
                                Input::new(&view.log_filter_input)
                                    .small()
                                    .cleanable(true)
                                    .prefix(
                                        Icon::new(IconName::Search)
                                            .size(px(12.5))
                                            .text_color(palette.text_subtle_color()),
                                    ),
                            ),
                        ),
                ),
        )
        .child(
            div()
                .w_full()
                .px(px(12.))
                .py(px(5.))
                .border_b_1()
                .border_color(palette.border_color())
                .bg(palette.code_bg_color())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(mono_font.clone())
                        .text_size(px(10.5))
                        .text_color(palette.text_subtle_color())
                        .child(file_caption),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(mono_font.clone())
                        .text_size(px(10.5))
                        .text_color(palette.text_subtle_color())
                        .child(if view.log_filter.trim().is_empty() {
                            format!("{total_lines} lines")
                        } else {
                            format!("{shown_lines} / {total_lines} lines")
                        }),
                ),
        )
        .child(
            div()
                .id("service-logs-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .bg(palette.code_bg_color())
                .p(px(12.))
                .font_family(mono_font)
                .text_size(px(11.5))
                .when_some(logs_error, |this, err| {
                    this.child(
                        div()
                            .text_color(palette.status_err_color())
                            .child(format!("Failed to read logs: {err}")),
                    )
                })
                .when(
                    logs_error.is_none() && is_loading && selected_snapshot.is_none(),
                    |this| {
                        this.child(
                            div()
                                .text_color(palette.text_subtle_color())
                                .child("Loading logs…"),
                        )
                    },
                )
                .when(
                    logs_error.is_none() && !is_loading && selected_snapshot.is_none(),
                    |this| {
                        this.child(div().text_color(palette.text_subtle_color()).child(format!(
                            "No entries in {} yet.",
                            view.service_log_tab.label()
                        )))
                    },
                )
                .when(
                    logs_error.is_none()
                        && selected_snapshot.is_some()
                        && filtered_lines.is_empty(),
                    |this| {
                        this.child(div().text_color(palette.text_subtle_color()).child(format!(
                            "No log lines match filter '{}'.",
                            view.log_filter.trim()
                        )))
                    },
                )
                .when(logs_error.is_none() && !filtered_lines.is_empty(), |this| {
                    this.child(div().flex().flex_col().gap(px(2.)).children(
                        filtered_lines.into_iter().map(|line| {
                            div()
                                .text_color(palette.text_muted_color())
                                .child(line.to_string())
                        }),
                    ))
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::filter_log_lines;

    #[test]
    fn filter_log_lines_matches_case_insensitively() {
        let lines = vec![
            "INFO daemon started".to_string(),
            "WARN rate limit hit".to_string(),
            "ERROR sync failed".to_string(),
        ];
        assert_eq!(
            filter_log_lines(&lines, ""),
            vec![
                "INFO daemon started",
                "WARN rate limit hit",
                "ERROR sync failed",
            ]
        );
        assert_eq!(
            filter_log_lines(&lines, "warn"),
            vec!["WARN rate limit hit"]
        );
        assert_eq!(filter_log_lines(&lines, "SYNC"), vec!["ERROR sync failed"]);
        assert!(filter_log_lines(&lines, "missing").is_empty());
    }
}
