//! Global `Sync Runs (All)` history view displaying recent persisted run records.

use chrono::{DateTime, Utc};
use gpui_kit::component::{Icon, IconName, StyledExt as _};
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use tasktwine_core::store::SyncRunRecord;
use tasktwine_service::dashboard::{GUI_RECENT_RUNS_LIMIT, format_relative_time};

use crate::theme::TaskTwinePalette;
use crate::workspace::{StatusTone, WorkspaceView};

/// Formats elapsed run duration as milliseconds, seconds, or minutes and seconds.
pub fn format_run_duration(started_at: DateTime<Utc>, finished_at: DateTime<Utc>) -> String {
    let elapsed_ms = (finished_at - started_at).num_milliseconds().max(0);
    if elapsed_ms < 1000 {
        format!("{elapsed_ms}ms")
    } else {
        // Round to tenths of a second before choosing seconds vs minutes so 59_950..=59_999ms
        // format as "1m" instead of "60.0s".
        let tenths = (elapsed_ms + 50) / 100;
        if tenths < 600 {
            if tenths % 10 == 0 {
                format!("{}s", tenths / 10)
            } else {
                format!("{:.1}s", tenths as f64 / 10.0)
            }
        } else {
            let total_secs = (tenths + 5) / 10;
            let mins = total_secs / 60;
            let secs = total_secs % 60;
            if secs == 0 {
                format!("{mins}m")
            } else {
                format!("{mins}m {secs}s")
            }
        }
    }
}

/// Formats a run's persisted counters in display order.
pub fn format_run_counters(run: &SyncRunRecord) -> String {
    format!(
        "{} created · {} updated · {} completed · {} reopened · {} deleted · {} conflicts · {} skipped",
        run.created,
        run.updated,
        run.completed,
        run.reopened,
        run.deleted,
        run.conflicts,
        run.skipped
    )
}

/// Formats duration and persisted counters for a single sync run history row.
pub fn format_run_duration_and_counters(run: &SyncRunRecord) -> String {
    format!(
        "{} · {}",
        format_run_duration(run.started_at, run.finished_at),
        format_run_counters(run)
    )
}

/// Returns a stable UI expansion key for a run record.
pub fn run_row_key(run: &SyncRunRecord) -> String {
    run.id
        .map(|id| format!("id:{id}"))
        .unwrap_or_else(|| format!("ts:{}", run.started_at.timestamp_nanos_opt().unwrap_or(0)))
}

/// Renders the scrollable `Sync Runs (All)` list from the dashboard snapshot.
pub fn render_sync_runs(view: &WorkspaceView, cx: &mut Context<WorkspaceView>) -> AnyElement {
    let palette = view.palette;
    let mono_font = view.mono_font(cx);

    let Some(snapshot) = view.state.snapshot.as_ref() else {
        return render_empty_runs(
            palette,
            "Loading sync history…",
            "Reading recent run summaries from state.sqlite3.",
        );
    };

    if let Some(err) = snapshot.state_db_error.as_deref() {
        return render_empty_runs(palette, "Could not read sync history", err);
    }

    if !snapshot.state_db_exists {
        return render_empty_runs(
            palette,
            "No state database yet",
            "Sync history is recorded in state.sqlite3 after a live sync completes.",
        );
    }

    if snapshot.recent_runs.is_empty() {
        return render_empty_runs(
            palette,
            "No sync runs recorded yet",
            "Run Sync now or start the background daemon to record synchronization history.",
        );
    }

    let now = snapshot.now;
    let runs_count = snapshot.recent_runs.len();
    let header = div()
        .w_full()
        .px(px(16.))
        .py(px(10.))
        .border_b_1()
        .border_color(palette.border_color())
        .bg(palette.surface_color().opacity(0.4))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(
            div()
                .text_size(px(12.))
                .text_color(palette.text_muted_color())
                .child(format!(
                    "Showing {runs_count} recent run{} across all sync links (up to {GUI_RECENT_RUNS_LIMIT}).",
                    if runs_count == 1 { "" } else { "s" }
                )),
        )
        .child(
            div()
                .font_family(mono_font.clone())
                .text_size(px(11.))
                .text_color(palette.text_subtle_color())
                .child("state.sqlite3 · sync_runs"),
        );

    let mut rows = Vec::with_capacity(runs_count);
    for (idx, run) in snapshot.recent_runs.iter().enumerate() {
        let key = run_row_key(run);
        let has_details = !run.warnings.is_empty() || run.error_message.is_some();
        let is_expanded = has_details && view.expanded_sync_runs.contains(&key);
        let (outcome_label, outcome_tone) = run_outcome_badge(run);
        let relative = format_relative_time(now, run.finished_at);
        let exact_ts = run.finished_at.format("%Y-%m-%d %H:%M:%S UTC").to_string();
        let summary_line = format_run_duration_and_counters(run);
        let warning_count = run.warnings.len();
        let has_error = run.error_message.is_some();

        let toggle_key = key.clone();
        let row = div()
            .w_full()
            .border_b_1()
            .border_color(palette.border_color())
            .flex()
            .flex_col()
            .child(
                div()
                    .id(SharedString::from(format!("sync-run-row-{idx}")))
                    .w_full()
                    .px(px(16.))
                    .py(px(10.))
                    .when(has_details, |this| {
                        this.cursor_pointer()
                            .hover(move |style| style.bg(palette.surface_color().opacity(0.65)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_sync_run_expanded(toggle_key.clone(), cx);
                            }))
                    })
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(render_badge(
                                        palette,
                                        mono_font.clone(),
                                        outcome_label,
                                        outcome_tone,
                                    ))
                                    .child(render_badge(
                                        palette,
                                        mono_font.clone(),
                                        run.trigger.as_str(),
                                        StatusTone::Subtle,
                                    ))
                                    .when(run.deletes_blocked, |this| {
                                        this.child(render_badge(
                                            palette,
                                            mono_font.clone(),
                                            "deletes blocked",
                                            StatusTone::Warn,
                                        ))
                                    })
                                    .when(run.elicitation_blocked, |this| {
                                        this.child(render_badge(
                                            palette,
                                            mono_font.clone(),
                                            "elicitation blocked",
                                            StatusTone::Warn,
                                        ))
                                    })
                                    .when(warning_count > 0, |this| {
                                        let label = if warning_count == 1 {
                                            "1 warning".to_string()
                                        } else {
                                            format!("{warning_count} warnings")
                                        };
                                        this.child(
                                            div()
                                                .font_family(mono_font.clone())
                                                .text_size(px(10.5))
                                                .text_color(palette.status_warn_color())
                                                .child(label),
                                        )
                                    })
                                    .when(has_error, |this| {
                                        this.child(
                                            div()
                                                .font_family(mono_font.clone())
                                                .text_size(px(10.5))
                                                .text_color(palette.status_err_color())
                                                .child("error"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .font_family(mono_font.clone())
                                            .text_size(px(11.))
                                            .text_color(palette.text_muted_color())
                                            .child(relative),
                                    )
                                    .child(
                                        div()
                                            .font_family(mono_font.clone())
                                            .text_size(px(10.5))
                                            .text_color(palette.text_subtle_color())
                                            .child(exact_ts),
                                    )
                                    .when(has_details, |this| {
                                        this.child(
                                            Icon::new(if is_expanded {
                                                IconName::ChevronDown
                                            } else {
                                                IconName::ChevronRight
                                            })
                                            .size(px(13.))
                                            .text_color(palette.text_subtle_color()),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .font_family(mono_font.clone())
                            .text_size(px(11.))
                            .text_color(palette.text_muted_color())
                            .child(summary_line),
                    ),
            )
            .when(is_expanded, |this| {
                this.child(
                    div()
                        .w_full()
                        .px(px(16.))
                        .pb(px(12.))
                        .pt(px(2.))
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .when_some(run.error_message.as_ref(), |this, err| {
                            this.child(
                                div()
                                    .w_full()
                                    .p(px(10.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(palette.status_err_color().opacity(0.35))
                                    .bg(palette.status_err_bg_color())
                                    .flex()
                                    .flex_col()
                                    .gap(px(3.))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_semibold()
                                            .text_color(palette.status_err_color())
                                            .child("Error"),
                                    )
                                    .child(
                                        div()
                                            .font_family(mono_font.clone())
                                            .text_size(px(11.))
                                            .text_color(palette.text_color())
                                            .child(err.clone()),
                                    ),
                            )
                        })
                        .when(!run.warnings.is_empty(), |this| {
                            this.child(
                                div()
                                    .w_full()
                                    .p(px(10.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(palette.status_warn_color().opacity(0.35))
                                    .bg(palette.status_warn_bg_color())
                                    .flex()
                                    .flex_col()
                                    .gap(px(3.))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_semibold()
                                            .text_color(palette.status_warn_color())
                                            .child("Warnings"),
                                    )
                                    .children(run.warnings.iter().map(|warning| {
                                        div()
                                            .font_family(mono_font.clone())
                                            .text_size(px(11.))
                                            .text_color(palette.text_muted_color())
                                            .child(format!("• {warning}"))
                                    })),
                            )
                        }),
                )
            });

        rows.push(row);
    }

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(header)
        .child(
            div()
                .id("sync-runs-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .children(rows),
        )
        .into_any_element()
}

fn run_outcome_badge(run: &SyncRunRecord) -> (&'static str, StatusTone) {
    match (run.dry_run, run.success) {
        (true, true) => ("dry-run", StatusTone::Accent),
        (true, false) => ("dry-run failed", StatusTone::Err),
        (false, true) => ("ok", StatusTone::Ok),
        (false, false) => ("failed", StatusTone::Err),
    }
}

fn render_badge(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    label: &str,
    tone: StatusTone,
) -> impl IntoElement {
    div()
        .px(px(6.))
        .py(px(1.5))
        .rounded(px(4.))
        .bg(tone.bg(palette))
        .font_family(mono_font)
        .text_size(px(10.5))
        .text_color(tone.fg(palette))
        .child(label.to_string())
}

fn render_empty_runs(palette: TaskTwinePalette, title: &str, detail: &str) -> AnyElement {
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
                .gap(px(6.))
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
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone, Utc};
    use tasktwine_core::model::TriggerKind;
    use tasktwine_core::store::SyncRunRecord;

    use super::format_run_duration;

    #[test]
    fn format_run_duration_and_counters() {
        let start = Utc.with_ymd_and_hms(2026, 12, 27, 10, 0, 0).unwrap();
        assert_eq!(format_run_duration(start, start), "0ms");
        assert_eq!(
            format_run_duration(start, start - Duration::milliseconds(50)),
            "0ms"
        );
        assert_eq!(
            format_run_duration(start, start + Duration::milliseconds(420)),
            "420ms"
        );
        assert_eq!(
            format_run_duration(start, start + Duration::milliseconds(2000)),
            "2s"
        );
        assert_eq!(
            format_run_duration(start, start + Duration::milliseconds(2400)),
            "2.4s"
        );
        assert_eq!(
            format_run_duration(start, start + Duration::milliseconds(59_949)),
            "59.9s"
        );
        assert_eq!(
            format_run_duration(start, start + Duration::milliseconds(59_950)),
            "1m"
        );
        assert_eq!(
            format_run_duration(start, start + Duration::milliseconds(59_999)),
            "1m"
        );
        assert_eq!(
            format_run_duration(start, start + Duration::seconds(120)),
            "2m"
        );
        assert_eq!(
            format_run_duration(start, start + Duration::seconds(125)),
            "2m 5s"
        );

        let run = SyncRunRecord {
            id: Some(7),
            trigger: TriggerKind::Poll,
            started_at: start,
            finished_at: start + Duration::milliseconds(1500),
            dry_run: false,
            success: true,
            created: 2,
            updated: 3,
            completed: 1,
            reopened: 4,
            deleted: 5,
            conflicts: 1,
            skipped: 6,
            deletes_blocked: false,
            elicitation_blocked: false,
            warnings: Vec::new(),
            error_message: None,
        };
        assert_eq!(
            super::format_run_duration_and_counters(&run),
            "1.5s · 2 created · 3 updated · 1 completed · 4 reopened · 5 deleted · 1 conflicts · 6 skipped"
        );
    }

    #[test]
    fn run_outcome_badge_distinguishes_failed_dry_run() {
        let now = Utc.with_ymd_and_hms(2026, 12, 27, 10, 0, 0).unwrap();
        let make = |dry_run, success| SyncRunRecord {
            id: Some(1),
            trigger: TriggerKind::Manual,
            started_at: now,
            finished_at: now,
            dry_run,
            success,
            created: 0,
            updated: 0,
            completed: 0,
            reopened: 0,
            deleted: 0,
            conflicts: 0,
            skipped: 0,
            deletes_blocked: false,
            elicitation_blocked: false,
            warnings: Vec::new(),
            error_message: None,
        };
        assert_eq!(
            super::run_outcome_badge(&make(true, true)),
            ("dry-run", crate::workspace::StatusTone::Accent)
        );
        assert_eq!(
            super::run_outcome_badge(&make(true, false)),
            ("dry-run failed", crate::workspace::StatusTone::Err)
        );
        assert_eq!(
            super::run_outcome_badge(&make(false, true)),
            ("ok", crate::workspace::StatusTone::Ok)
        );
        assert_eq!(
            super::run_outcome_badge(&make(false, false)),
            ("failed", crate::workspace::StatusTone::Err)
        );
    }
}
