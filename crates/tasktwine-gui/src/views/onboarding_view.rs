//! Guided 5-step Setup Wizard for initializing paths, accounts, sync links, first sync, and service.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _};
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use tasktwine_core::config::TokenStoreKind;
use tasktwine_core::model::TriggerKind;
use tasktwine_service::dashboard::{GoogleAccountSnapshot, ServiceSnapshot};
use tasktwine_service::platform::{
    BinarySigningInfo, PermissionTarget, RemindersAccessState, SubtasksProbeState,
};
use tasktwine_service::sync::SyncRequest;

use crate::state::Route;
use crate::theme::TaskTwinePalette;
use crate::views::service_view::ServiceControlAction;
use crate::workspace::{StatusTone, WorkspaceView, google_account_status_meta};

const STEP_TITLES: [&str; 5] = [
    "Paths & Signing",
    "Accounts",
    "Sync Link",
    "First Sync",
    "Service",
];

/// Lazy code-signing summary shown during Step 1 on platforms with signing checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnboardingSigningStatus {
    pub gui_signing: BinarySigningInfo,
    pub daemon_signing: Option<BinarySigningInfo>,
    pub daemon_found: bool,
    pub bundle_path: Option<String>,
}

impl OnboardingSigningStatus {
    fn has_ad_hoc(&self) -> bool {
        matches!(self.gui_signing, BinarySigningInfo::AdHoc)
            || matches!(self.daemon_signing, Some(BinarySigningInfo::AdHoc))
    }
}

/// Renders the guided 5-step Setup Wizard view.
pub fn render_onboarding_view(view: &WorkspaceView, cx: &mut Context<WorkspaceView>) -> AnyElement {
    let palette = view.palette;
    let mono_font = view.mono_font(cx);
    let step = view.onboarding_step.min(STEP_TITLES.len() - 1);

    let step_content: AnyElement = match step {
        0 => render_step_paths_and_signing(view, palette, mono_font.clone(), cx).into_any_element(),
        1 => render_step_accounts(view, palette, mono_font.clone(), cx).into_any_element(),
        2 => render_step_sync_link(view, palette, mono_font.clone(), cx).into_any_element(),
        3 => render_step_first_sync(view, palette, mono_font.clone(), cx).into_any_element(),
        _ => render_step_service(view, palette, mono_font.clone(), cx).into_any_element(),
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
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            div()
                                .text_size(px(15.))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(palette.text_color())
                                .child("Setup Wizard"),
                        )
                        .child(
                            div()
                                .font_family(mono_font.clone())
                                .text_size(px(11.5))
                                .text_color(palette.text_subtle_color())
                                .child(format!("Step {} of {}", step + 1, STEP_TITLES.len())),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .children(STEP_TITLES.into_iter().enumerate().map(|(idx, title)| {
                            let active = idx == step;
                            let done = idx < step;
                            div()
                                .id(SharedString::from(format!("onboarding-step-{idx}")))
                                .px(px(9.))
                                .py(px(5.))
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
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.onboarding_step = idx;
                                    cx.notify();
                                }))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .child(
                                    div()
                                        .font_family(mono_font.clone())
                                        .text_size(px(10.5))
                                        .text_color(if done {
                                            palette.status_ok_color()
                                        } else if active {
                                            palette.text_color()
                                        } else {
                                            palette.text_subtle_color()
                                        })
                                        .child(format!("{}.", idx + 1)),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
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
                                        .child(title),
                                )
                        })),
                ),
        )
        .child(
            div()
                .id("onboarding-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(20.))
                .py(px(18.))
                .child(div().max_w(px(720.)).child(step_content)),
        )
        .child(
            div()
                .w_full()
                .px(px(20.))
                .py(px(10.))
                .border_t_1()
                .border_color(palette.border_color())
                .bg(palette.surface_color().opacity(0.45))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    Button::new("onboarding-back")
                        .outline()
                        .small()
                        .disabled(step == 0)
                        .label("Back")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.onboarding_step > 0 {
                                this.onboarding_step -= 1;
                                cx.notify();
                            }
                        })),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .when(step + 1 < STEP_TITLES.len(), |this| {
                            this.child(
                                Button::new("onboarding-next")
                                    .primary()
                                    .small()
                                    .label("Next")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if this.onboarding_step + 1 < STEP_TITLES.len() {
                                            this.onboarding_step += 1;
                                            cx.notify();
                                        }
                                    })),
                            )
                        })
                        .when(step + 1 == STEP_TITLES.len(), |this| {
                            this.child(
                                Button::new("onboarding-finish")
                                    .primary()
                                    .small()
                                    .label("Finish")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let next_route = this
                                            .state
                                            .snapshot
                                            .as_ref()
                                            .and_then(|snap| snap.links.first())
                                            .map(|link| Route::Link {
                                                group_id: link.id.clone(),
                                            })
                                            .unwrap_or(Route::Diagnostics);
                                        this.open_route_with_window(next_route, window, cx);
                                    })),
                            )
                        }),
                ),
        )
        .into_any_element()
}

fn render_step_paths_and_signing(
    view: &WorkspaceView,
    palette: TaskTwinePalette,
    mono_font: SharedString,
    cx: &mut Context<WorkspaceView>,
) -> impl IntoElement {
    let caps = view.state.capabilities;
    let snapshot = view.state.snapshot.as_ref();
    let config_exists = snapshot.is_some_and(|snap| snap.config_exists);
    let token_store = snapshot.and_then(|snap| snap.token_store_kind);
    let signing = view.onboarding_signing_status.as_ref();
    let show_adhoc_warning = caps.supports_code_signing_checks
        && token_store.unwrap_or(TokenStoreKind::Keychain) == TokenStoreKind::Keychain
        && signing.is_some_and(OnboardingSigningStatus::has_ad_hoc);

    div()
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(step_card(
            palette,
            "Workspace paths",
            "TaskTwine stores configuration, local SQLite cache, and daemon logs in these locations.",
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(path_line(
                    palette,
                    mono_font.clone(),
                    "config.toml",
                    view.state.paths.config_path.display().to_string(),
                    if config_exists { "exists" } else { "missing" },
                    if config_exists {
                        StatusTone::Ok
                    } else {
                        StatusTone::Warn
                    },
                ))
                .child(path_line(
                    palette,
                    mono_font.clone(),
                    "state.sqlite3",
                    view.state.paths.state_db_path.display().to_string(),
                    if snapshot.is_some_and(|s| s.state_db_exists) {
                        "initialized"
                    } else {
                        "created on sync"
                    },
                    StatusTone::Subtle,
                ))
                .child(path_line(
                    palette,
                    mono_font.clone(),
                    "logs",
                    view.state.paths.log_dir.display().to_string(),
                    "",
                    StatusTone::Subtle,
                ))
                .when(!config_exists, |this| {
                    this.child(
                        div()
                            .pt(px(4.))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .when(view.onboarding_initializing, |row| {
                                row.child(Spinner::new().small())
                            })
                            .child(
                                Button::new("onboarding-init-workspace")
                                    .primary()
                                    .small()
                                    .disabled(view.onboarding_initializing)
                                    .label(if view.onboarding_initializing {
                                        "Initializing…"
                                    } else {
                                        "Initialize workspace"
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.initialize_workspace_from_onboarding(window, cx);
                                    })),
                            ),
                    )
                }),
        ))
        .when(caps.supports_code_signing_checks, |this| {
            let signing_summary = match signing {
                Some(info) => {
                    let gui = format_signing_info(&info.gui_signing);
                    let daemon = match &info.daemon_signing {
                        Some(sig) => format_signing_info(sig),
                        None if info.daemon_found => "unknown".to_string(),
                        None => "not found".to_string(),
                    };
                    format!("GUI: {gui} · Daemon: {daemon}")
                }
                None => "Checking code-signing status…".to_string(),
            };
            this.child(step_card(
                palette,
                "Code signing & Keychain",
                "On macOS, classic login Keychain tracks ACLs per signed Mach-O binary.",
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .font_family(mono_font)
                            .text_size(px(11.5))
                            .text_color(palette.text_muted_color())
                            .child(signing_summary),
                    )
                    .when(show_adhoc_warning, |col| {
                        col.child(
                            div()
                                .p(px(10.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(palette.status_warn_color().opacity(0.35))
                                .bg(palette.status_warn_bg_color())
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(
                                            Icon::new(IconName::TriangleAlert)
                                                .size(px(13.))
                                                .text_color(palette.status_warn_color()),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(12.))
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(palette.text_color())
                                                .child("Ad-hoc signing detected with Keychain token store"),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(palette.text_muted_color())
                                        .child(
                                            "Sign both binaries with a local certificate via TASKTWINE_SIGN_IDENTITY to share Keychain ACLs, or switch security.token_store to \"file\" in Settings.",
                                        ),
                                )
                                .child(
                                    div().child(
                                        Button::new("onboarding-signing-settings")
                                            .outline()
                                            .xsmall()
                                            .label("Open Settings")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_route_with_window(
                                                    Route::Settings,
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    ),
                                ),
                        )
                    }),
            ))
        })
}

fn render_step_accounts(
    view: &WorkspaceView,
    palette: TaskTwinePalette,
    mono_font: SharedString,
    cx: &mut Context<WorkspaceView>,
) -> impl IntoElement {
    let caps = view.state.capabilities;
    let snapshot = view.state.snapshot.as_ref();
    let google_accounts = snapshot
        .map(|snap| snap.google_accounts.as_slice())
        .unwrap_or(&[]);

    div()
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(step_card(
            palette,
            "Google Tasks accounts",
            "Add at least one Google account and authorize it via browser OAuth.",
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .when(google_accounts.is_empty(), |col| {
                    col.child(
                        div()
                            .text_size(px(12.))
                            .text_color(palette.text_subtle_color())
                            .child("No Google accounts configured yet."),
                    )
                })
                .children(google_accounts.iter().map(|acct| {
                    let (status, tone) = google_account_status_meta(acct);
                    let account_name = acct.account.clone();
                    let needs_signin = google_account_needs_signin(acct);
                    div()
                        .px(px(10.))
                        .py(px(7.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(palette.border_color())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .font_family(mono_font.clone())
                                        .text_size(px(12.))
                                        .text_color(palette.text_color())
                                        .child(format!("google:{}", acct.account)),
                                )
                                .child(status_pill(palette, mono_font.clone(), status, tone)),
                        )
                        .when(needs_signin, |row| {
                            row.child(
                                Button::new(SharedString::from(format!(
                                    "onboarding-signin-{}",
                                    acct.account
                                )))
                                .outline()
                                .xsmall()
                                .label("Sign in")
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.start_google_oauth(account_name.clone(), window, cx);
                                    },
                                )),
                            )
                        })
                }))
                .child(
                    div().pt(px(2.)).child(
                        Button::new("onboarding-add-account")
                            .primary()
                            .small()
                            .icon(IconName::Plus)
                            .label("Add account")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_add_account_dialog(window, cx);
                            })),
                    ),
                ),
        ))
        .when(caps.supports_apple_reminders, |this| {
            let auth = snapshot
                .map(|snap| snap.apple.reminders_auth)
                .unwrap_or(RemindersAccessState::NotDetermined);
            let (label, tone) = reminders_access_badge(auth);
            this.child(step_card(
                palette,
                "Apple Reminders access",
                "Grant Reminders permission so TaskTwine can list and sync Apple Reminders.",
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(status_pill(palette, mono_font, label.to_string(), tone))
                    .child(
                        Button::new("onboarding-request-apple")
                            .outline()
                            .xsmall()
                            .label("Request access / load lists")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.load_apple_remote_lists(window, cx);
                            })),
                    )
                    .child(
                        Button::new("onboarding-open-reminders-settings")
                            .outline()
                            .xsmall()
                            .label("Open Reminders Settings")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_permission_settings_action(
                                    PermissionTarget::Reminders,
                                    window,
                                    cx,
                                );
                            })),
                    ),
            ))
        })
}

fn render_step_sync_link(
    view: &WorkspaceView,
    palette: TaskTwinePalette,
    mono_font: SharedString,
    cx: &mut Context<WorkspaceView>,
) -> impl IntoElement {
    let caps = view.state.capabilities;
    let snapshot = view.state.snapshot.as_ref();
    let links = snapshot.map(|snap| snap.links.as_slice()).unwrap_or(&[]);
    let apple_used = snapshot.is_some_and(|snap| snap.apple.used_by_groups);
    let show_fda_card = caps.supports_full_disk_access && apple_used;

    div()
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(step_card(
            palette,
            "Create a sync link",
            "Connect two or more task lists from your configured accounts.",
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .when(links.is_empty(), |col| {
                    col.child(
                        div()
                            .text_size(px(12.))
                            .text_color(palette.text_subtle_color())
                            .child("No sync links configured yet."),
                    )
                })
                .children(links.iter().map(|link| {
                    div()
                        .px(px(10.))
                        .py(px(7.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(palette.border_color())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(palette.text_color())
                                .child(link.id.clone()),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(mono_font.clone())
                                .text_size(px(11.))
                                .text_color(palette.text_muted_color())
                                .child(link.endpoints.join(" ↔ ")),
                        )
                }))
                .child(
                    div().pt(px(2.)).child(
                        Button::new("onboarding-add-link")
                            .primary()
                            .small()
                            .icon(IconName::Plus)
                            .label("Add sync link")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_add_link_dialog(window, cx);
                            })),
                    ),
                ),
        ))
        .when(show_fda_card, |this| {
            let probe = snapshot.and_then(|snap| snap.apple.subtasks_probe.as_ref());
            let (probe_label, tone) = match probe {
                Some(SubtasksProbeState::Available { readable_dbs }) => {
                    (format!("Readable ({readable_dbs} db)"), StatusTone::Ok)
                }
                Some(SubtasksProbeState::PermissionDenied { .. }) => {
                    ("Full Disk Access required".to_string(), StatusTone::Warn)
                }
                Some(SubtasksProbeState::Unavailable { detail }) => {
                    (format!("Unavailable: {detail}"), StatusTone::Subtle)
                }
                Some(SubtasksProbeState::Unsupported) | None => {
                    ("Not probed yet".to_string(), StatusTone::Subtle)
                }
            };
            this.child(step_card(
                palette,
                "Optional: Full Disk Access for subtasks",
                "Grant Full Disk Access to TaskTwine.app and the tasktwine CLI binary to read Apple Reminders subtask hierarchy from local SQLite.",
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(status_pill(palette, mono_font, probe_label, tone))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                Button::new("onboarding-open-fda")
                                    .outline()
                                    .xsmall()
                                    .label("Open Full Disk Access")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_permission_settings_action(
                                            PermissionTarget::FullDiskAccess,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("onboarding-reveal-app")
                                    .outline()
                                    .xsmall()
                                    .icon(IconName::FolderOpen)
                                    .label("Reveal TaskTwine.app")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.reveal_app_bundle_action(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("onboarding-reveal-cli")
                                    .outline()
                                    .xsmall()
                                    .icon(IconName::FolderOpen)
                                    .label("Reveal tasktwine CLI")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.reveal_cli_binary_action(window, cx);
                                    })),
                            ),
                    ),
            ))
        })
}

fn render_step_first_sync(
    view: &WorkspaceView,
    palette: TaskTwinePalette,
    mono_font: SharedString,
    cx: &mut Context<WorkspaceView>,
) -> impl IntoElement {
    let sync_busy = view.state.sync_progress.is_some();
    let has_links = view
        .state
        .snapshot
        .as_ref()
        .is_some_and(|snap| !snap.links.is_empty());
    let last_run_summary = view
        .state
        .snapshot
        .as_ref()
        .and_then(|snap| snap.last_run.as_ref())
        .map(|run| {
            format!(
                "Last run: {} · +{} ~{} -{}",
                if run.success { "ok" } else { "failed" },
                run.created,
                run.updated,
                run.deleted
            )
        });

    step_card(
        palette,
        "Run your first sync",
        "Start with a read-only dry run to preview planned changes, or execute a full initial sync.",
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .when(!has_links, |col| {
                col.child(
                    div()
                        .text_size(px(12.))
                        .text_color(palette.status_warn_color())
                        .child("Create at least one sync link in Step 3 before syncing."),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        Button::new("onboarding-dry-run")
                            .outline()
                            .small()
                            .disabled(sync_busy || !has_links)
                            .label("Dry run")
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
                        Button::new("onboarding-full-sync")
                            .primary()
                            .small()
                            .disabled(sync_busy || !has_links)
                            .label("Full sync")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.trigger_sync(
                                    SyncRequest {
                                        full: true,
                                        dry_run: false,
                                        allow_mass_delete: false,
                                        group_filter: None,
                                        trigger: TriggerKind::Manual,
                                    },
                                    window,
                                    cx,
                                );
                            })),
                    ),
            )
            .when_some(last_run_summary, |col, summary| {
                col.child(
                    div()
                        .font_family(mono_font)
                        .text_size(px(11.5))
                        .text_color(palette.text_muted_color())
                        .child(summary),
                )
            }),
    )
}

fn render_step_service(
    view: &WorkspaceView,
    palette: TaskTwinePalette,
    mono_font: SharedString,
    cx: &mut Context<WorkspaceView>,
) -> impl IntoElement {
    let caps = view.state.capabilities;
    let service = view.state.snapshot.as_ref().map(|snap| &snap.service);
    let busy = view.service_action_busy;

    let (status_label, tone, installed, loaded) = match service {
        Some(ServiceSnapshot::Status {
            installed: true,
            loaded: true,
            ..
        }) => ("Running", StatusTone::Ok, true, true),
        Some(ServiceSnapshot::Status {
            installed: true,
            loaded: false,
            ..
        }) => ("Stopped", StatusTone::Warn, true, false),
        Some(ServiceSnapshot::Status {
            installed: false,
            loaded: false,
            ..
        }) => ("Not installed", StatusTone::Subtle, false, false),
        Some(ServiceSnapshot::Error(_)) => ("Error", StatusTone::Err, false, false),
        _ => ("Unavailable", StatusTone::Subtle, false, false),
    };

    step_card(
        palette,
        "Install background service",
        "Keep TaskTwine syncing in the background even when this window is closed.",
        if !caps.supports_background_service {
            div()
                .text_size(px(12.5))
                .text_color(palette.text_muted_color())
                .child("Background service installation is not supported on this platform yet.")
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(palette.text_muted_color())
                                .child(caps.service_manager_name),
                        )
                        .child(status_pill(
                            palette,
                            mono_font,
                            status_label.to_string(),
                            tone,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .when(!installed, |row| {
                            row.child(
                                Button::new("onboarding-service-install")
                                    .primary()
                                    .small()
                                    .disabled(busy)
                                    .label("Install & start service")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.perform_service_action(
                                            ServiceControlAction::Install,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                        })
                        .when(installed && !loaded, |row| {
                            row.child(
                                Button::new("onboarding-service-start")
                                    .primary()
                                    .small()
                                    .disabled(busy)
                                    .label("Start service")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.perform_service_action(
                                            ServiceControlAction::Start,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                        })
                        .when(installed && loaded, |row| {
                            row.child(
                                Button::new("onboarding-service-restart")
                                    .outline()
                                    .small()
                                    .disabled(busy)
                                    .label("Restart service")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.perform_service_action(
                                            ServiceControlAction::Restart,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                        })
                        .child(
                            Button::new("onboarding-open-service-logs")
                                .outline()
                                .small()
                                .label("Open Service & Logs")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_route_with_window(Route::ServiceLogs, window, cx);
                                })),
                        ),
                )
        },
    )
}

fn step_card(
    palette: TaskTwinePalette,
    title: &'static str,
    description: &'static str,
    body: impl IntoElement,
) -> impl IntoElement {
    div()
        .w_full()
        .p(px(16.))
        .rounded(px(8.))
        .border_1()
        .border_color(palette.border_color())
        .bg(palette.elevated_surface_color())
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(palette.text_color())
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(palette.text_muted_color())
                        .child(description),
                ),
        )
        .child(body)
}

fn path_line(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    label: &'static str,
    path: String,
    badge: &'static str,
    tone: StatusTone,
) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .w(px(90.))
                        .flex_shrink_0()
                        .font_family(mono_font.clone())
                        .text_size(px(11.5))
                        .text_color(palette.text_subtle_color())
                        .child(label),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(mono_font.clone())
                        .text_size(px(11.5))
                        .text_color(palette.text_muted_color())
                        .child(path),
                ),
        )
        .when(!badge.is_empty(), |this| {
            this.child(status_pill(palette, mono_font, badge.to_string(), tone))
        })
}

fn status_pill(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    label: String,
    tone: StatusTone,
) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .px(px(7.))
        .py(px(2.))
        .rounded(px(4.))
        .bg(tone.bg(palette))
        .font_family(mono_font)
        .text_size(px(10.5))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(tone.fg(palette))
        .child(label)
}

fn format_signing_info(info: &BinarySigningInfo) -> String {
    match info {
        BinarySigningInfo::Signed { summary } => format!("signed ({summary})"),
        BinarySigningInfo::AdHoc => "ad-hoc".to_string(),
        BinarySigningInfo::Unsigned => "unsigned".to_string(),
        BinarySigningInfo::Unknown(detail) => format!("unknown ({detail})"),
        BinarySigningInfo::Unsupported => "unsupported".to_string(),
    }
}

fn google_account_needs_signin(acct: &GoogleAccountSnapshot) -> bool {
    acct.has_client_credentials && (!acct.has_token || acct.token_expired_without_refresh)
}

fn reminders_access_badge(auth: RemindersAccessState) -> (&'static str, StatusTone) {
    match auth {
        RemindersAccessState::FullAccess => ("Full access", StatusTone::Ok),
        RemindersAccessState::Denied => ("Denied", StatusTone::Warn),
        RemindersAccessState::Restricted => ("Restricted", StatusTone::Warn),
        RemindersAccessState::WriteOnly => ("Write only", StatusTone::Warn),
        RemindersAccessState::NotDetermined => ("Not requested", StatusTone::Subtle),
        _ => ("Unknown", StatusTone::Subtle),
    }
}

#[cfg(test)]
mod tests {
    use tasktwine_service::dashboard::GoogleAccountSnapshot;
    use tasktwine_service::platform::RemindersAccessState;

    use crate::workspace::StatusTone;

    #[test]
    fn google_account_needs_signin_includes_expired_without_refresh() {
        let base = GoogleAccountSnapshot {
            account: "personal".to_string(),
            has_client_credentials: true,
            has_token: true,
            token_expired_without_refresh: false,
            error: None,
        };
        assert!(!super::google_account_needs_signin(&base));

        let no_token = GoogleAccountSnapshot {
            has_token: false,
            ..base.clone()
        };
        assert!(super::google_account_needs_signin(&no_token));

        let expired = GoogleAccountSnapshot {
            token_expired_without_refresh: true,
            ..base.clone()
        };
        assert!(super::google_account_needs_signin(&expired));

        let no_secret = GoogleAccountSnapshot {
            has_client_credentials: false,
            has_token: false,
            token_expired_without_refresh: true,
            ..base
        };
        assert!(!super::google_account_needs_signin(&no_secret));
    }

    #[test]
    fn reminders_access_badge_distinguishes_denied_and_restricted() {
        assert_eq!(
            super::reminders_access_badge(RemindersAccessState::Denied),
            ("Denied", StatusTone::Warn)
        );
        assert_eq!(
            super::reminders_access_badge(RemindersAccessState::Restricted),
            ("Restricted", StatusTone::Warn)
        );
    }
}
