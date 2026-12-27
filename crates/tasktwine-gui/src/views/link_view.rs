//! Read-only sync link workspace view with live progress, dry-run summary, and task inspector.

use std::collections::{HashMap, HashSet};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _, StyledExt as _};
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _,
    px,
};
use tasktwine_core::model::{SyncEvent, SyncReport, TaskSchedule, TriggerKind};
use tasktwine_service::dashboard::format_relative_time;
use tasktwine_service::sync::SyncRequest;
use tasktwine_service::tasks::{LinkTasksSnapshot, LinkTasksState, TaskRowView};

use crate::state::{LinkTab, SyncProgressState, TaskFilter, filter_task_rows};
use crate::theme::TaskTwinePalette;
use crate::views::sync_runs_view::{format_run_duration, render_sync_runs};
use crate::workspace::{WorkspaceView, format_conflict_policy, format_snooze_sync_mode};

const DETAIL_PANEL_WIDTH: f32 = 300.0;
const INDENT_STEP_PX: f32 = 22.0;

const CHECKBOX_OPEN_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4"><rect x="2" y="2" width="12" height="12" rx="3"/></svg>"#;
const CHECKBOX_DONE_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5"><rect x="2" y="2" width="12" height="12" rx="3"/><path d="M5 8.2l2 2 4-4.2" stroke-linecap="round" stroke-linejoin="round"/></svg>"#;

/// Applies one streamed [`SyncEvent`] to the live progress state.
pub fn apply_sync_event(progress: &mut SyncProgressState, event: &SyncEvent) {
    progress.events_seen += 1;
    match event {
        SyncEvent::RunStarted { trigger, group_id } => {
            progress.active_group = Some(group_id.clone());
            progress.last_message = Some(format!("Starting {group_id} ({trigger})"));
        }
        SyncEvent::TaskCreated {
            group_id,
            provider_id,
            ..
        } => {
            progress.active_group = Some(group_id.clone());
            progress.created += 1;
            progress.last_message = Some(format!("Created task in {provider_id}"));
        }
        SyncEvent::TaskUpdated {
            group_id,
            provider_id,
            ..
        } => {
            progress.active_group = Some(group_id.clone());
            progress.updated += 1;
            progress.last_message = Some(format!("Updated task in {provider_id}"));
        }
        SyncEvent::TaskCompleted {
            group_id,
            provider_id,
            completed,
            ..
        } => {
            progress.active_group = Some(group_id.clone());
            if *completed {
                progress.completed += 1;
                progress.last_message = Some(format!("Completed task in {provider_id}"));
            } else {
                progress.last_message = Some(format!("Reopened task in {provider_id}"));
            }
        }
        SyncEvent::TaskDeleted {
            group_id,
            provider_id,
            ..
        } => {
            progress.active_group = Some(group_id.clone());
            progress.deleted += 1;
            progress.last_message = Some(format!("Deleted task in {provider_id}"));
        }
        SyncEvent::ConflictResolved {
            group_id,
            winner_provider_id,
            ..
        } => {
            progress.active_group = Some(group_id.clone());
            progress.conflicts += 1;
            progress.last_message =
                Some(format!("Resolved conflict (winner: {winner_provider_id})"));
        }
        SyncEvent::Warning { group_id, message } => {
            progress.active_group = Some(group_id.clone());
            progress.warnings.push(message.clone());
            progress.last_message = Some(format!("Warning in {group_id}: {message}"));
        }
        SyncEvent::RunFinished {
            group_id, success, ..
        } => {
            progress.active_group = Some(group_id.clone());
            progress.last_message = Some(if *success {
                format!("Finished {group_id}")
            } else {
                format!("Finished {group_id} with errors")
            });
        }
    }
}

/// Formats the live progress counter summary shown in the active sync banner.
pub fn sync_progress_summary(progress: &SyncProgressState) -> String {
    let mut summary = format!(
        "{} created · {} updated · {} completed · {} deleted · {} conflicts",
        progress.created,
        progress.updated,
        progress.completed,
        progress.deleted,
        progress.conflicts
    );
    let warning_count = progress.warnings.len();
    if warning_count > 0 {
        summary.push_str(&format!(
            " · {warning_count} warning{}",
            if warning_count == 1 { "" } else { "s" }
        ));
    }
    summary
}

/// Returns filtered task rows honoring collapse state when showing the unfiltered tree, plus the
/// set of parent task IDs that currently have visible children to toggle.
///
/// When filtering or searching is active, collapsing is disabled and the returned expandable set
/// is empty. Parent links are only recognized for genuine child rows (`depth > 0`) whose parent
/// exists at a strictly shallower depth, so promoted orphans, self-parents, and cyclic roots never
/// receive dead or misleading chevrons.
pub fn visible_task_rows<'a>(
    rows: &'a [TaskRowView],
    filter: TaskFilter,
    query: &str,
    collapsed_parents: &HashSet<String>,
) -> (Vec<&'a TaskRowView>, HashSet<String>) {
    let filtered = filter_task_rows(rows, filter, query);
    let allow_collapse = query.trim().is_empty() && filter == TaskFilter::All;
    if !allow_collapse {
        return (filtered, HashSet::new());
    }

    let row_by_id: HashMap<&str, &TaskRowView> = filtered
        .iter()
        .copied()
        .map(|row| (row.task.id.as_str(), row))
        .collect();

    let mut expandable = HashSet::new();
    for row in &filtered {
        if let Some(parent_id) = effective_parent_id(row, &row_by_id) {
            expandable.insert(parent_id.to_string());
        }
    }

    if collapsed_parents.is_empty() {
        return (filtered, expandable);
    }

    let visible = filtered
        .into_iter()
        .filter(|row| !has_collapsed_ancestor(row, &row_by_id, collapsed_parents))
        .collect();
    (visible, expandable)
}

fn effective_parent_id<'a>(
    row: &'a TaskRowView,
    row_by_id: &HashMap<&str, &TaskRowView>,
) -> Option<&'a str> {
    if row.depth == 0 {
        return None;
    }
    let parent_id = row.task.parent_id.as_deref()?;
    if parent_id == row.task.id {
        return None;
    }
    let parent_row = row_by_id.get(parent_id)?;
    (parent_row.depth < row.depth).then_some(parent_id)
}

fn has_collapsed_ancestor(
    row: &TaskRowView,
    row_by_id: &HashMap<&str, &TaskRowView>,
    collapsed_parents: &HashSet<String>,
) -> bool {
    let mut visited = HashSet::new();
    visited.insert(row.task.id.as_str());
    let mut current = effective_parent_id(row, row_by_id);
    while let Some(parent_id) = current {
        if !visited.insert(parent_id) {
            return false;
        }
        if collapsed_parents.contains(parent_id) {
            return true;
        }
        current = row_by_id
            .get(parent_id)
            .and_then(|parent_row| effective_parent_id(parent_row, row_by_id));
    }
    false
}

/// Renders the link workspace pane containing tabs, actions, meta strip, contextual banners, and
/// either the read-only task list with detail panel or the global sync runs view.
pub fn render_link_workspace(
    view: &WorkspaceView,
    group_id: &str,
    cx: &mut Context<WorkspaceView>,
) -> AnyElement {
    let palette = view.palette;
    let mono_font = view.mono_font(cx);
    let snapshot = view.state.snapshot.as_ref();
    let link = snapshot.and_then(|s| s.links.iter().find(|item| item.id == group_id));
    let sync_busy = view.state.sync_progress.is_some();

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
    let filter_tag = link.and_then(|l| match (l.only_scheduled, l.include_completed) {
        (true, false) => Some("filter: scheduled, no completed"),
        (true, true) => Some("filter: scheduled"),
        (false, false) => Some("filter: no completed"),
        (false, true) => None,
    });

    let blocked_for_link = (view.state.blocked_group_id.as_deref() == Some(group_id))
        .then(|| view.state.blocked_group_warnings.clone());

    let edit_group = group_id.to_string();
    let dry_run_group = group_id.to_string();
    let full_sync_group = group_id.to_string();
    let sync_now_group = group_id.to_string();

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(
            div()
                .w_full()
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
                        .child(render_tab_button(
                            palette,
                            "tab-link-tasks".into(),
                            format!("{group_id} · Link"),
                            view.state.link_tab == LinkTab::Tasks,
                            cx.listener(|this, _, _, cx| {
                                this.state.link_tab = LinkTab::Tasks;
                                cx.notify();
                            }),
                        ))
                        .child(render_tab_button(
                            palette,
                            "tab-link-runs".into(),
                            "Sync Runs (All)".to_string(),
                            view.state.link_tab == LinkTab::SyncRuns,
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
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_edit_link_dialog(&edit_group, window, cx);
                                })),
                        )
                        .child(
                            Button::new("link-action-dry-run")
                                .outline()
                                .xsmall()
                                .disabled(sync_busy)
                                .label("Dry run")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.trigger_sync(
                                        SyncRequest {
                                            full: false,
                                            dry_run: true,
                                            allow_mass_delete: false,
                                            group_filter: Some(dry_run_group.clone()),
                                            trigger: TriggerKind::Manual,
                                        },
                                        window,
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
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.trigger_sync(
                                        SyncRequest {
                                            full: true,
                                            dry_run: false,
                                            allow_mass_delete: false,
                                            group_filter: Some(full_sync_group.clone()),
                                            trigger: TriggerKind::Manual,
                                        },
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new("link-action-sync-now")
                                .primary()
                                .xsmall()
                                .disabled(sync_busy)
                                .when(sync_busy, |this| this.loading(true))
                                .label(if sync_busy { "Syncing…" } else { "Sync now" })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.trigger_sync(
                                        SyncRequest {
                                            full: false,
                                            dry_run: false,
                                            allow_mass_delete: false,
                                            group_filter: Some(sync_now_group.clone()),
                                            trigger: TriggerKind::Manual,
                                        },
                                        window,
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
                .py(px(8.5))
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
                .when_some(filter_tag, |this, tag| {
                    this.child(
                        div()
                            .px(px(5.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(palette.element_bg_color())
                            .text_color(palette.text_muted_color())
                            .child(tag),
                    )
                })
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
        .when_some(blocked_for_link, |this, warnings| {
            this.child(render_link_blocked_banner(
                palette, group_id, warnings, sync_busy, cx,
            ))
        })
        .child(match view.state.link_tab {
            LinkTab::Tasks => render_tasks_tab(view, group_id, mono_font, sync_busy, cx),
            LinkTab::SyncRuns => render_sync_runs(view, cx),
        })
        .into_any_element()
}

fn render_tab_button(
    palette: TaskTwinePalette,
    id: SharedString,
    label: String,
    active: bool,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> impl IntoElement {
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

pub(crate) fn render_sync_progress_banner(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    progress: &SyncProgressState,
) -> impl IntoElement + use<> {
    let summary = sync_progress_summary(progress);
    let active_detail = progress
        .last_message
        .clone()
        .or_else(|| progress.active_group.clone().map(|g| format!("Group: {g}")))
        .unwrap_or_else(|| "Preparing sync…".to_string());

    div()
        .w_full()
        .px(px(16.))
        .py(px(9.))
        .border_b_1()
        .border_color(palette.status_accent_color().opacity(0.3))
        .bg(palette.status_accent_bg_color())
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
                .items_center()
                .gap(px(8.))
                .child(Spinner::new().xsmall().color(palette.status_accent_color()))
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(1.5))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_semibold()
                                .text_color(palette.text_color())
                                .child(progress.label.clone()),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(11.5))
                                .text_color(palette.text_muted_color())
                                .child(active_detail),
                        ),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .font_family(mono_font)
                .text_size(px(11.))
                .text_color(palette.status_accent_color())
                .child(summary),
        )
}

fn render_link_blocked_banner(
    palette: TaskTwinePalette,
    group_id: &str,
    warnings: Vec<String>,
    sync_busy: bool,
    cx: &mut Context<WorkspaceView>,
) -> impl IntoElement + use<> {
    let message = if warnings.is_empty() {
        format!("Mass deletes were blocked for sync link '{group_id}'.")
    } else {
        warnings.join(" · ")
    };
    let dry_run_group = group_id.to_string();
    let allow_group = group_id.to_string();
    let allow_warnings = warnings;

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
                        .size(px(14.))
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
                                .font_semibold()
                                .text_color(palette.text_color())
                                .child(format!("Mass deletes blocked for '{group_id}'")),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(palette.text_muted_color())
                                .child(message),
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
                    Button::new("link-blocked-preview-dry-run")
                        .outline()
                        .xsmall()
                        .disabled(sync_busy)
                        .label("Preview dry run")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.trigger_sync(
                                SyncRequest {
                                    full: false,
                                    dry_run: true,
                                    allow_mass_delete: false,
                                    group_filter: Some(dry_run_group.clone()),
                                    trigger: TriggerKind::Manual,
                                },
                                window,
                                cx,
                            );
                        })),
                )
                .child(
                    Button::new("link-blocked-allow-mass-delete")
                        .warning()
                        .xsmall()
                        .disabled(sync_busy)
                        .label("Allow mass delete once…")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_mass_delete_confirm_dialog(
                                Some(allow_group.clone()),
                                allow_warnings.clone(),
                                window,
                                cx,
                            );
                        })),
                )
                .child(
                    Button::new("link-blocked-dismiss")
                        .ghost()
                        .xsmall()
                        .label("Dismiss")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.blocked_group_id = None;
                            this.state.blocked_group_recorded_at = None;
                            this.state.blocked_group_warnings.clear();
                            cx.notify();
                        })),
                ),
        )
}

pub(crate) fn render_dry_run_card(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    report: &SyncReport,
    group_filter: Option<String>,
    sync_busy: bool,
    cx: &mut Context<WorkspaceView>,
) -> impl IntoElement + use<> {
    let scope_label = match &group_filter {
        Some(group_id) => format!("link '{group_id}'"),
        None => "all links".to_string(),
    };
    let duration = format_run_duration(report.started_at, report.finished_at);
    let counters = format!(
        "{} · {} created · {} updated · {} completed · {} reopened · {} deleted · {} conflicts · {} skipped",
        duration,
        report.created,
        report.updated,
        report.completed,
        report.reopened,
        report.deleted,
        report.conflicts,
        report.skipped
    );

    let border_color = if report.deletes_blocked {
        palette.status_warn_color().opacity(0.4)
    } else {
        palette.border_variant_color()
    };
    let bg_color = if report.deletes_blocked {
        palette.status_warn_bg_color()
    } else {
        palette.surface_color()
    };

    let blocked_selection = crate::workspace::blocked_selection_from_report(report);
    let live_group_filter = group_filter;

    div()
        .w_full()
        .px(px(16.))
        .py(px(10.))
        .border_b_1()
        .border_color(border_color)
        .bg(bg_color)
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .w_full()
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
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_semibold()
                                        .text_color(palette.text_color())
                                        .child(format!("Dry run summary ({scope_label})")),
                                )
                                .when(report.deletes_blocked, |this| {
                                    this.child(
                                        div()
                                            .px(px(5.))
                                            .py(px(1.))
                                            .rounded(px(4.))
                                            .bg(palette.status_warn_color().opacity(0.18))
                                            .font_family(mono_font.clone())
                                            .text_size(px(10.))
                                            .text_color(palette.status_warn_color())
                                            .child("deletes blocked"),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .font_family(mono_font.clone())
                                .text_size(px(11.))
                                .text_color(palette.text_muted_color())
                                .child(counters),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .when_some(blocked_selection, |this, selection| {
                            let target = selection.preselected_group;
                            let warns = selection.warnings;
                            this.child(
                                Button::new("dry-run-allow-mass-delete")
                                    .warning()
                                    .xsmall()
                                    .disabled(sync_busy)
                                    .label("Allow mass delete once…")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_mass_delete_confirm_dialog(
                                            target.clone(),
                                            warns.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                        })
                        .child(
                            Button::new("dry-run-run-live")
                                .primary()
                                .xsmall()
                                .disabled(sync_busy)
                                .label("Run live sync")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.trigger_sync(
                                        SyncRequest {
                                            full: false,
                                            dry_run: false,
                                            allow_mass_delete: false,
                                            group_filter: live_group_filter.clone(),
                                            trigger: TriggerKind::Manual,
                                        },
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new("dry-run-dismiss")
                                .ghost()
                                .xsmall()
                                .label("Dismiss")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.last_dry_run_report = None;
                                    this.last_dry_run_group_filter = None;
                                    cx.notify();
                                })),
                        ),
                ),
        )
        .when(!report.warnings.is_empty(), |this| {
            this.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .children(report.warnings.iter().map(|warning| {
                        div()
                            .font_family(mono_font.clone())
                            .text_size(px(11.))
                            .text_color(palette.status_warn_color())
                            .child(format!("• {warning}"))
                    })),
            )
        })
}

fn render_tasks_tab(
    view: &WorkspaceView,
    group_id: &str,
    mono_font: SharedString,
    sync_busy: bool,
    cx: &mut Context<WorkspaceView>,
) -> AnyElement {
    let palette = view.palette;
    let ready_snapshot = match &view.state.link_tasks {
        Some(LinkTasksState::Ready(snap)) if snap.group_id == group_id => snap,
        Some(LinkTasksState::NotInitialized) => {
            return render_not_initialized_state(palette, group_id, sync_busy, cx);
        }
        Some(LinkTasksState::Error(err)) => {
            return render_tasks_error_state(palette, mono_font, err);
        }
        _ => {
            return div()
                .flex_1()
                .p(px(24.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .text_size(px(12.5))
                .text_color(palette.text_muted_color())
                .child(Spinner::new().xsmall().color(palette.text_muted_color()))
                .child(format!("Loading cached tasks for '{group_id}'…"))
                .into_any_element();
        }
    };

    let toolbar = render_tasks_toolbar(view, ready_snapshot, mono_font.clone(), cx);
    let (visible_rows, expandable_parents) = visible_task_rows(
        &ready_snapshot.rows,
        view.state.task_filter,
        &view.state.task_search,
        &view.collapsed_task_parents,
    );

    let selected_row = view
        .state
        .selected_task_id
        .as_deref()
        .and_then(|id| ready_snapshot.rows.iter().find(|r| r.task.id == id));

    let list_area: AnyElement = if ready_snapshot.rows.is_empty() {
        render_empty_tasks_card(
            palette,
            "No cached tasks yet",
            "Run Sync now to pull tasks from the linked providers into state.sqlite3.",
            false,
            group_id,
            sync_busy,
            cx,
        )
    } else if visible_rows.is_empty() {
        render_empty_tasks_card(
            palette,
            "No tasks match the current filter",
            "Clear the search query or switch back to All to view cached tasks.",
            true,
            group_id,
            sync_busy,
            cx,
        )
    } else {
        let mut row_elements = Vec::with_capacity(visible_rows.len());
        for (idx, row) in visible_rows.iter().enumerate() {
            let is_expandable = expandable_parents.contains(&row.task.id);
            let is_collapsed = view.collapsed_task_parents.contains(&row.task.id);
            let is_selected = view.state.selected_task_id.as_deref() == Some(row.task.id.as_str());
            row_elements.push(render_task_row(
                palette,
                mono_font.clone(),
                idx,
                row,
                is_expandable,
                is_collapsed,
                is_selected,
                cx,
            ));
        }
        div()
            .id("task-list-scroll")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .children(row_elements)
            .into_any_element()
    };

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(toolbar)
        .child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_row()
                .child(list_area)
                .when_some(selected_row, |this, row| {
                    this.child(render_task_detail_panel(
                        palette,
                        mono_font.clone(),
                        row,
                        cx,
                    ))
                }),
        )
        .into_any_element()
}

fn render_tasks_toolbar(
    view: &WorkspaceView,
    snapshot: &LinkTasksSnapshot,
    mono_font: SharedString,
    cx: &mut Context<WorkspaceView>,
) -> impl IntoElement + use<> {
    let palette = view.palette;
    let filters = [
        (TaskFilter::All, "All", snapshot.total_count),
        (TaskFilter::Open, "Open", snapshot.open_count),
        (TaskFilter::Scheduled, "Scheduled", snapshot.scheduled_count),
        (TaskFilter::Completed, "Completed", snapshot.completed_count),
    ];

    div()
        .w_full()
        .px(px(12.))
        .py(px(8.))
        .border_b_1()
        .border_color(palette.border_color())
        .bg(palette.elevated_surface_color())
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div().w(px(280.)).max_w_full().child(
                Input::new(&view.task_search_input)
                    .small()
                    .cleanable(true)
                    .prefix(
                        Icon::new(IconName::Search)
                            .size(px(13.))
                            .text_color(palette.text_subtle_color()),
                    ),
            ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(4.))
                .children(filters.into_iter().map(|(filter, label, count)| {
                    let active = view.state.task_filter == filter;
                    div()
                        .id(SharedString::from(format!("task-filter-{label}")))
                        .px(px(8.))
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
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state.task_filter = filter;
                            cx.notify();
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .child(
                            div()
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
                                .child(label),
                        )
                        .child(
                            div()
                                .font_family(mono_font.clone())
                                .text_size(px(10.5))
                                .text_color(palette.text_subtle_color())
                                .child(count.to_string()),
                        )
                })),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_task_row(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    idx: usize,
    row: &TaskRowView,
    is_expandable: bool,
    is_collapsed: bool,
    is_selected: bool,
    cx: &mut Context<WorkspaceView>,
) -> impl IntoElement + use<> {
    let task_id_select = row.task.id.clone();
    let task_id_toggle = row.task.id.clone();
    let completed = row.task.completed;
    let indent_px = (row.depth.min(6) as f32) * INDENT_STEP_PX;

    let badge_text = if completed {
        "Completed".to_string()
    } else if row.subtask_count > 0 {
        format!(
            "{} subtask{}",
            row.subtask_count,
            if row.subtask_count == 1 { "" } else { "s" }
        )
    } else if !row.providers.is_empty() {
        "Synced".to_string()
    } else {
        "Local".to_string()
    };
    let badge_is_ok = !completed && row.subtask_count == 0 && !row.providers.is_empty();

    div()
        .id(SharedString::from(format!("task-row-{idx}")))
        .w_full()
        .pl(px(14. + indent_px))
        .pr(px(14.))
        .py(px(9.5))
        .border_b_1()
        .border_color(palette.border_color())
        .bg(if is_selected {
            palette.element_bg_color()
        } else {
            palette.elevated_surface_color()
        })
        .hover(move |style| {
            if is_selected {
                style
            } else {
                style.bg(palette.surface_color().opacity(0.65))
            }
        })
        .cursor_pointer()
        .on_click(cx.listener(move |this, _, _, cx| {
            this.state.selected_task_id = Some(task_id_select.clone());
            cx.notify();
        }))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .child(if is_expandable {
            div()
                .id(SharedString::from(format!("task-toggle-{idx}")))
                .size(px(18.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |style| style.bg(palette.element_hover_color()))
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_task_parent_expanded(task_id_toggle.clone(), cx);
                }))
                .child(
                    Icon::new(if is_collapsed {
                        IconName::ChevronRight
                    } else {
                        IconName::ChevronDown
                    })
                    .size(px(12.5))
                    .text_color(palette.text_subtle_color()),
                )
                .into_any_element()
        } else {
            div().size(px(18.)).flex_shrink_0().into_any_element()
        })
        .child(
            Icon::default()
                .data(if completed {
                    CHECKBOX_DONE_SVG
                } else {
                    CHECKBOX_OPEN_SVG
                })
                .size(px(14.))
                .flex_shrink_0()
                .text_color(if completed {
                    palette.status_ok_color()
                } else {
                    palette.text_subtle_color()
                }),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(13.))
                        .when(completed, |this| this.line_through())
                        .text_color(if completed {
                            palette.text_subtle_color()
                        } else {
                            palette.text_color()
                        })
                        .child(row.task.title.clone()),
                )
                .when(row.task.starred, |this| {
                    this.child(
                        Icon::new(IconName::StarFill)
                            .size(px(11.5))
                            .flex_shrink_0()
                            .text_color(palette.status_warn_color()),
                    )
                }),
        )
        .when_some(row.schedule_chip.as_ref(), |this, chip| {
            this.child(
                div()
                    .flex_shrink_0()
                    .px(px(6.))
                    .py(px(1.5))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(palette.border_color())
                    .bg(palette.surface_color())
                    .font_family(mono_font.clone())
                    .text_size(px(10.5))
                    .text_color(palette.text_muted_color())
                    .child(chip.clone()),
            )
        })
        .when_some(row.recurrence_chip.as_ref(), |this, chip| {
            this.child(
                div()
                    .flex_shrink_0()
                    .px(px(6.))
                    .py(px(1.5))
                    .rounded(px(4.))
                    .bg(palette.status_accent_bg_color())
                    .font_family(mono_font.clone())
                    .text_size(px(10.5))
                    .text_color(palette.status_accent_color())
                    .child(chip.clone()),
            )
        })
        .child(
            div()
                .flex_shrink_0()
                .font_family(mono_font)
                .text_size(px(10.5))
                .text_color(if badge_is_ok {
                    palette.status_ok_color()
                } else {
                    palette.text_subtle_color()
                })
                .child(badge_text),
        )
}

fn render_task_detail_panel(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    row: &TaskRowView,
    cx: &mut Context<WorkspaceView>,
) -> impl IntoElement + use<> {
    let task = &row.task;
    let schedule_text = format_detailed_schedule(&task.schedule);
    let deadline_text = task.deadline_date.map(|d| d.format("%Y-%m-%d").to_string());
    let recurrence_text = format_detailed_recurrence(row);
    let priority_text = task.priority.map(|p| p.to_string());
    let completed_at_text = task
        .completed_at
        .map(|ts| ts.format("%Y-%m-%d %H:%M UTC").to_string());
    let modified_at_text = task
        .modified_at
        .map(|ts| ts.format("%Y-%m-%d %H:%M UTC").to_string());

    div()
        .id("task-detail-panel")
        .w(px(DETAIL_PANEL_WIDTH))
        .flex_shrink_0()
        .h_full()
        .overflow_y_scroll()
        .border_l_1()
        .border_color(palette.border_color())
        .bg(palette.surface_color().opacity(0.45))
        .p(px(14.))
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_start()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_semibold()
                                .text_color(palette.text_color())
                                .child(task.title.clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(px(4.))
                                        .bg(if task.completed {
                                            palette.status_ok_bg_color()
                                        } else {
                                            palette.element_bg_color()
                                        })
                                        .font_family(mono_font.clone())
                                        .text_size(px(10.))
                                        .text_color(if task.completed {
                                            palette.status_ok_color()
                                        } else {
                                            palette.text_muted_color()
                                        })
                                        .child(if task.completed { "Completed" } else { "Open" }),
                                )
                                .when(task.starred, |this| {
                                    this.child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(3.))
                                            .text_size(px(10.5))
                                            .text_color(palette.status_warn_color())
                                            .child(Icon::new(IconName::StarFill).size(px(10.5)))
                                            .child("Starred"),
                                    )
                                }),
                        ),
                )
                .child(
                    Button::new("task-detail-close")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.selected_task_id = None;
                            cx.notify();
                        })),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(section_label(palette, mono_font.clone(), "Notes"))
                .child(
                    div()
                        .p(px(9.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(palette.border_color())
                        .bg(palette.elevated_surface_color())
                        .text_size(px(12.))
                        .text_color(if task.notes.as_deref().is_some_and(|n| !n.is_empty()) {
                            palette.text_color()
                        } else {
                            palette.text_subtle_color()
                        })
                        .child(
                            task.notes
                                .as_deref()
                                .filter(|n| !n.is_empty())
                                .unwrap_or("No notes")
                                .to_string(),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(section_label(palette, mono_font.clone(), "Details"))
                .child(detail_meta_row(
                    palette,
                    mono_font.clone(),
                    "Schedule",
                    schedule_text,
                ))
                .when_some(deadline_text, |this, val| {
                    this.child(detail_meta_row(palette, mono_font.clone(), "Deadline", val))
                })
                .when_some(recurrence_text, |this, val| {
                    this.child(detail_meta_row(palette, mono_font.clone(), "Repeat", val))
                })
                .when_some(priority_text, |this, val| {
                    this.child(detail_meta_row(palette, mono_font.clone(), "Priority", val))
                })
                .when_some(completed_at_text, |this, val| {
                    this.child(detail_meta_row(
                        palette,
                        mono_font.clone(),
                        "Completed",
                        val,
                    ))
                })
                .when_some(modified_at_text, |this, val| {
                    this.child(detail_meta_row(palette, mono_font.clone(), "Modified", val))
                })
                .child(detail_meta_row(
                    palette,
                    mono_font.clone(),
                    "Canonical ID",
                    task.id.clone(),
                )),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(section_label(
                    palette,
                    mono_font.clone(),
                    "Provider bindings",
                ))
                .when(row.bindings.is_empty(), |this| {
                    this.child(
                        div()
                            .text_size(px(11.5))
                            .text_color(palette.text_subtle_color())
                            .child("No provider bindings recorded."),
                    )
                })
                .children(row.bindings.iter().map(|binding| {
                    div()
                        .p(px(8.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(palette.border_color())
                        .bg(palette.elevated_surface_color())
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .font_family(mono_font.clone())
                                .text_size(px(11.))
                                .font_semibold()
                                .text_color(palette.text_color())
                                .child(format!("{} [{}]", binding.provider_id, binding.list_id)),
                        )
                        .child(
                            div()
                                .font_family(mono_font.clone())
                                .text_size(px(10.5))
                                .text_color(palette.text_subtle_color())
                                .child(format!("id: {}", binding.remote_task_id)),
                        )
                        .when_some(binding.last_synced_at, |this, ts| {
                            this.child(
                                div()
                                    .font_family(mono_font.clone())
                                    .text_size(px(10.5))
                                    .text_color(palette.text_subtle_color())
                                    .child(format!("synced: {}", ts.format("%Y-%m-%d %H:%M UTC"))),
                            )
                        })
                })),
        )
        .child(
            div()
                .text_size(px(11.))
                .text_color(palette.text_subtle_color())
                .child("Read-only cache from state.sqlite3."),
        )
}

fn section_label(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    title: &'static str,
) -> impl IntoElement {
    div()
        .font_family(mono_font)
        .text_size(px(10.))
        .font_semibold()
        .text_color(palette.text_subtle_color())
        .child(title.to_uppercase())
}

fn detail_meta_row(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    label: &'static str,
    value: String,
) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap(px(1.))
        .child(
            div()
                .text_size(px(10.5))
                .text_color(palette.text_subtle_color())
                .child(label),
        )
        .child(
            div()
                .font_family(mono_font)
                .text_size(px(11.))
                .text_color(palette.text_muted_color())
                .child(value),
        )
}

fn format_detailed_schedule(schedule: &TaskSchedule) -> String {
    match schedule {
        TaskSchedule::Unscheduled => "Unscheduled".to_string(),
        TaskSchedule::AllDay { date } => format!("All day · {}", date.format("%Y-%m-%d")),
        TaskSchedule::Timed {
            date,
            time,
            timezone,
        } => format!(
            "{} {} ({timezone})",
            date.format("%Y-%m-%d"),
            time.format("%H:%M")
        ),
    }
}

fn format_detailed_recurrence(row: &TaskRowView) -> Option<String> {
    let base = row.recurrence_chip.as_deref()?;
    let rule = row.task.recurrence.as_ref()?;
    let mut parts = vec![base.to_string()];
    if let Some(end_date) = rule.end_date {
        parts.push(format!("until {}", end_date.format("%Y-%m-%d")));
    }
    if let Some(count) = rule.count_limit {
        parts.push(format!("max {count}x"));
    }
    Some(parts.join(" · "))
}

fn render_not_initialized_state(
    palette: TaskTwinePalette,
    group_id: &str,
    sync_busy: bool,
    cx: &mut Context<WorkspaceView>,
) -> AnyElement {
    let dry_group = group_id.to_string();
    let sync_group = group_id.to_string();
    div()
        .flex_1()
        .p(px(24.))
        .child(
            div()
                .max_w(px(560.))
                .p(px(20.))
                .rounded(px(10.))
                .border_1()
                .border_color(palette.border_color())
                .bg(palette.surface_color().opacity(0.45))
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(14.5))
                        .font_semibold()
                        .text_color(palette.text_color())
                        .child("State database not initialized"),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(palette.text_muted_color())
                        .child(
                            "state.sqlite3 does not exist yet. Viewing this link leaves it uncreated until you run a live sync.",
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            Button::new("empty-not-init-dry-run")
                                .outline()
                                .small()
                                .disabled(sync_busy)
                                .label("Dry run")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.trigger_sync(
                                        SyncRequest {
                                            full: false,
                                            dry_run: true,
                                            allow_mass_delete: false,
                                            group_filter: Some(dry_group.clone()),
                                            trigger: TriggerKind::Manual,
                                        },
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new("empty-not-init-sync-now")
                                .primary()
                                .small()
                                .disabled(sync_busy)
                                .label("Sync now")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.trigger_sync(
                                        SyncRequest {
                                            full: false,
                                            dry_run: false,
                                            allow_mass_delete: false,
                                            group_filter: Some(sync_group.clone()),
                                            trigger: TriggerKind::Manual,
                                        },
                                        window,
                                        cx,
                                    );
                                })),
                        ),
                ),
        )
        .into_any_element()
}

fn render_tasks_error_state(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    err: &str,
) -> AnyElement {
    div()
        .flex_1()
        .p(px(24.))
        .child(
            div()
                .max_w(px(620.))
                .p(px(18.))
                .rounded(px(10.))
                .border_1()
                .border_color(palette.status_err_color().opacity(0.35))
                .bg(palette.status_err_bg_color())
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .text_size(px(14.))
                        .font_semibold()
                        .text_color(palette.status_err_color())
                        .child("Failed to load cached tasks"),
                )
                .child(
                    div()
                        .font_family(mono_font)
                        .text_size(px(11.5))
                        .text_color(palette.text_color())
                        .child(err.to_string()),
                ),
        )
        .into_any_element()
}

fn render_empty_tasks_card(
    palette: TaskTwinePalette,
    title: &str,
    detail: &str,
    show_reset: bool,
    group_id: &str,
    sync_busy: bool,
    cx: &mut Context<WorkspaceView>,
) -> AnyElement {
    let sync_group = group_id.to_string();
    div()
        .flex_1()
        .p(px(24.))
        .child(
            div()
                .max_w(px(520.))
                .p(px(20.))
                .rounded(px(10.))
                .border_1()
                .border_color(palette.border_color())
                .bg(palette.surface_color().opacity(0.45))
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(14.))
                        .font_semibold()
                        .text_color(palette.text_color())
                        .child(title.to_string()),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(palette.text_muted_color())
                        .child(detail.to_string()),
                )
                .child(if show_reset {
                    Button::new("empty-reset-filters")
                        .outline()
                        .small()
                        .label("Reset filters")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.reset_task_filters(window, cx);
                        }))
                        .into_any_element()
                } else {
                    Button::new("empty-sync-now")
                        .primary()
                        .small()
                        .disabled(sync_busy)
                        .label("Sync now")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.trigger_sync(
                                SyncRequest {
                                    full: false,
                                    dry_run: false,
                                    allow_mass_delete: false,
                                    group_filter: Some(sync_group.clone()),
                                    trigger: TriggerKind::Manual,
                                },
                                window,
                                cx,
                            );
                        }))
                        .into_any_element()
                }),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use tasktwine_core::model::{CanonicalTask, SyncEvent, TaskSchedule, TriggerKind};
    use tasktwine_service::tasks::TaskRowView;

    use crate::state::{SyncProgressState, TaskFilter};

    use super::{apply_sync_event, sync_progress_summary, visible_task_rows};

    fn make_row(id: &str, parent_id: Option<&str>, depth: usize) -> TaskRowView {
        TaskRowView {
            task: CanonicalTask {
                id: id.to_string(),
                group_id: "personal".to_string(),
                title: id.to_string(),
                notes: None,
                completed: false,
                completed_at: None,
                schedule: TaskSchedule::Unscheduled,
                deadline_date: None,
                recurrence: None,
                starred: false,
                priority: None,
                parent_id: parent_id.map(str::to_string),
                position: None,
                modified_at: None,
                deleted_at: None,
            },
            depth,
            subtask_count: 0,
            schedule_chip: None,
            recurrence_chip: None,
            providers: Vec::new(),
            bindings: Vec::new(),
        }
    }

    #[test]
    fn sync_progress_summary_accumulates_live_events() {
        let mut progress = SyncProgressState {
            label: "Syncing personal…".to_string(),
            group_filter: Some("personal".to_string()),
            dry_run: false,
            full: false,
            ..Default::default()
        };

        let events = [
            SyncEvent::RunStarted {
                trigger: TriggerKind::Manual,
                group_id: "personal".to_string(),
            },
            SyncEvent::TaskCreated {
                group_id: "personal".to_string(),
                canonical_id: "c1".to_string(),
                provider_id: "apple".to_string(),
            },
            SyncEvent::TaskUpdated {
                group_id: "personal".to_string(),
                canonical_id: "c2".to_string(),
                provider_id: "google:personal".to_string(),
            },
            SyncEvent::TaskCompleted {
                group_id: "personal".to_string(),
                canonical_id: "c3".to_string(),
                provider_id: "apple".to_string(),
                completed: true,
            },
            SyncEvent::TaskCompleted {
                group_id: "personal".to_string(),
                canonical_id: "c4".to_string(),
                provider_id: "apple".to_string(),
                completed: false,
            },
            SyncEvent::TaskDeleted {
                group_id: "personal".to_string(),
                canonical_id: "c5".to_string(),
                provider_id: "google:personal".to_string(),
            },
            SyncEvent::ConflictResolved {
                group_id: "personal".to_string(),
                canonical_id: "c6".to_string(),
                winner_provider_id: "google:personal".to_string(),
            },
            SyncEvent::Warning {
                group_id: "personal".to_string(),
                message: "Skipped recurring alarm".to_string(),
            },
            SyncEvent::RunFinished {
                trigger: TriggerKind::Manual,
                group_id: "personal".to_string(),
                success: true,
            },
        ];

        for event in &events {
            apply_sync_event(&mut progress, event);
        }

        assert_eq!(progress.events_seen, 9);
        assert_eq!(progress.active_group.as_deref(), Some("personal"));
        assert_eq!(progress.created, 1);
        assert_eq!(progress.updated, 1);
        assert_eq!(progress.completed, 1);
        assert_eq!(progress.deleted, 1);
        assert_eq!(progress.conflicts, 1);
        assert_eq!(progress.warnings, vec!["Skipped recurring alarm"]);
        assert_eq!(progress.last_message.as_deref(), Some("Finished personal"));

        let summary = sync_progress_summary(&progress);
        assert_eq!(
            summary,
            "1 created · 1 updated · 1 completed · 1 deleted · 1 conflicts · 1 warning"
        );
    }

    #[test]
    fn visible_task_rows_collapses_descendants_only_in_unfiltered_tree() {
        let rows = vec![
            make_row("p1", None, 0),
            make_row("c1", Some("p1"), 1),
            make_row("g1", Some("c1"), 2),
            make_row("p2", None, 0),
        ];
        let mut collapsed = HashSet::new();
        collapsed.insert("p1".to_string());

        let (visible, expandable) = visible_task_rows(&rows, TaskFilter::All, "", &collapsed);
        let ids: Vec<&str> = visible.iter().map(|r| r.task.id.as_str()).collect();
        assert_eq!(ids, vec!["p1", "p2"]);
        assert!(expandable.contains("p1"));
        assert!(expandable.contains("c1"));
        assert!(!expandable.contains("p2"));

        let (filtered, filtered_expandable) =
            visible_task_rows(&rows, TaskFilter::All, "g1", &collapsed);
        let filtered_ids: Vec<&str> = filtered.iter().map(|r| r.task.id.as_str()).collect();
        assert_eq!(filtered_ids, vec!["p1", "c1", "g1"]);
        assert!(filtered_expandable.is_empty());
    }

    #[test]
    fn visible_task_rows_hides_chevrons_when_filtered_or_searched() {
        let mut parent = make_row("p1", None, 0);
        parent.subtask_count = 1;
        let child = make_row("c1", Some("p1"), 1);
        let rows = vec![parent, child];
        let mut collapsed = HashSet::new();
        collapsed.insert("p1".to_string());

        let (open_rows, open_expandable) =
            visible_task_rows(&rows, TaskFilter::Open, "", &collapsed);
        assert_eq!(
            open_rows
                .iter()
                .map(|r| r.task.id.as_str())
                .collect::<Vec<_>>(),
            vec!["p1", "c1"]
        );
        assert!(open_expandable.is_empty());

        let (search_rows, search_expandable) =
            visible_task_rows(&rows, TaskFilter::All, "c1", &collapsed);
        assert_eq!(
            search_rows
                .iter()
                .map(|r| r.task.id.as_str())
                .collect::<Vec<_>>(),
            vec!["p1", "c1"]
        );
        assert!(search_expandable.is_empty());
    }

    #[test]
    fn visible_task_rows_ignores_self_parents_and_promoted_cyclic_roots() {
        let rows = vec![
            make_row("self-root", Some("self-root"), 0),
            make_row("self-deep", Some("self-deep"), 1),
            make_row("cyc-a", Some("cyc-b"), 0),
            make_row("cyc-b", Some("cyc-a"), 0),
        ];
        let collapsed: HashSet<String> = ["self-root", "self-deep", "cyc-a", "cyc-b"]
            .into_iter()
            .map(str::to_string)
            .collect();

        let (visible, expandable) = visible_task_rows(&rows, TaskFilter::All, "", &collapsed);
        assert_eq!(
            visible
                .iter()
                .map(|r| r.task.id.as_str())
                .collect::<Vec<_>>(),
            vec!["self-root", "self-deep", "cyc-a", "cyc-b"]
        );
        assert!(expandable.is_empty());
    }
}
