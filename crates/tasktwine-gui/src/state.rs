//! Pure GUI workspace state model, routing rules, and task filtering logic.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use tasktwine_core::model::{SyncReport, TaskSchedule};
use tasktwine_service::dashboard::DashboardSnapshot;
use tasktwine_service::paths::AppPaths;
use tasktwine_service::platform::{self, PlatformCapabilities};
use tasktwine_service::tasks::{LinkTasksState, TaskRowView};

use crate::runtime::CancellableHandle;

/// Active view routed inside the workspace content pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Link { group_id: String },
    GoogleAccount { account: String },
    AppleAccount,
    Diagnostics,
    ServiceLogs,
    Settings,
    Onboarding,
}

impl Route {
    /// Returns the window header label for this route.
    pub fn title(&self) -> String {
        match self {
            Self::Link { group_id } => format!("{group_id} · Link"),
            Self::GoogleAccount { account } => format!("google:{account}"),
            Self::AppleAccount => "apple:reminders".to_string(),
            Self::Diagnostics => "Diagnostics".to_string(),
            Self::ServiceLogs => "Service & Logs".to_string(),
            Self::Settings => "Settings".to_string(),
            Self::Onboarding => "Setup Wizard".to_string(),
        }
    }
}

/// Active tab within a sync link view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LinkTab {
    #[default]
    Tasks,
    SyncRuns,
}

/// Status filter applied to cached tasks in a sync link view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(dead_code)]
pub enum TaskFilter {
    #[default]
    All,
    Open,
    Scheduled,
    Completed,
}

/// Live progress counters tracked while a manual sync runs from the GUI.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub struct SyncProgressState {
    pub label: String,
    pub group_filter: Option<String>,
    pub dry_run: bool,
    pub full: bool,
    pub active_group: Option<String>,
    pub events_seen: usize,
    pub created: usize,
    pub updated: usize,
    pub completed: usize,
    pub deleted: usize,
    pub conflicts: usize,
    pub warnings: Vec<String>,
    pub last_message: Option<String>,
}

/// Pending Google OAuth browser authorization wait state.
#[derive(Clone)]
#[allow(dead_code)]
pub struct OAuthPendingState {
    pub account: String,
    pub authorization_url: Option<String>,
    pub started_at: DateTime<Utc>,
    pub handle: CancellableHandle,
}

impl fmt::Debug for OAuthPendingState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthPendingState")
            .field("account", &self.account)
            .field(
                "authorization_url",
                &self.authorization_url.as_ref().map(|_| "[REDACTED]"),
            )
            .field("started_at", &self.started_at)
            .finish()
    }
}

/// Mutable state backing the main workspace window.
#[allow(dead_code)]
pub struct WorkspaceState {
    pub paths: AppPaths,
    pub explicit_config: Option<PathBuf>,
    pub capabilities: PlatformCapabilities,
    pub snapshot: Option<DashboardSnapshot>,
    pub is_loading_snapshot: bool,
    pub route: Route,
    pub link_tab: LinkTab,
    pub task_filter: TaskFilter,
    pub task_search: String,
    pub selected_task_id: Option<String>,
    pub link_tasks: Option<LinkTasksState>,
    pub sync_progress: Option<SyncProgressState>,
    pub sync_handle: Option<CancellableHandle>,
    pub oauth_pending: Option<OAuthPendingState>,
    pub last_dry_run_report: Option<SyncReport>,
    pub blocked_group_id: Option<String>,
    pub blocked_group_warnings: Vec<String>,
    pub status_banner: Option<String>,
    pub error_banner: Option<String>,
}

impl WorkspaceState {
    /// Creates initial shell state before the first background snapshot resolves.
    pub fn new(paths: AppPaths, explicit_config: Option<PathBuf>) -> Self {
        Self {
            paths,
            explicit_config,
            capabilities: platform::capabilities(),
            snapshot: None,
            is_loading_snapshot: true,
            route: Route::Diagnostics,
            link_tab: LinkTab::Tasks,
            task_filter: TaskFilter::All,
            task_search: String::new(),
            selected_task_id: None,
            link_tasks: None,
            sync_progress: None,
            sync_handle: None,
            oauth_pending: None,
            last_dry_run_report: None,
            blocked_group_id: None,
            blocked_group_warnings: Vec::new(),
            status_banner: None,
            error_banner: None,
        }
    }

    /// Reconciles the current route when a refreshed snapshot removes the selected link or account.
    pub fn reconcile_route(&mut self, snapshot: &DashboardSnapshot) {
        let valid = match &self.route {
            Route::Link { group_id } => snapshot.links.iter().any(|link| link.id == *group_id),
            Route::GoogleAccount { account } => snapshot
                .google_accounts
                .iter()
                .any(|entry| entry.account == *account),
            Route::AppleAccount => snapshot.capabilities.supports_apple_reminders,
            Route::Diagnostics | Route::ServiceLogs | Route::Settings | Route::Onboarding => true,
        };
        if !valid {
            self.route = default_route_for_snapshot(snapshot);
        }
    }
}

/// Picks the initial workspace route for a freshly loaded dashboard snapshot.
pub fn default_route_for_snapshot(snapshot: &DashboardSnapshot) -> Route {
    if !snapshot.config_exists {
        return Route::Onboarding;
    }
    if snapshot.config_error.is_some() {
        return Route::Settings;
    }
    if let Some(first_link) = snapshot.links.first() {
        return Route::Link {
            group_id: first_link.id.clone(),
        };
    }
    Route::Onboarding
}

/// Filters cached task rows by status and case-insensitive search query across titles, notes,
/// chips, and subtasks.
///
/// When a non-empty search query matches a subtask, its ancestor chain is included so the row
/// keeps its tree context without pulling unmatched parents into empty-query status views.
#[allow(dead_code)]
pub fn filter_task_rows<'a>(
    rows: &'a [TaskRowView],
    filter: TaskFilter,
    query: &str,
) -> Vec<&'a TaskRowView> {
    let needle = query.trim().to_lowercase();
    let index_by_id: HashMap<&str, usize> = rows
        .iter()
        .enumerate()
        .map(|(idx, row)| (row.task.id.as_str(), idx))
        .collect();
    let mut include = vec![false; rows.len()];

    for (idx, row) in rows.iter().enumerate() {
        if !matches_task_filter(row, filter) {
            continue;
        }
        if needle.is_empty() || matches_task_query(row, &needle) {
            include[idx] = true;
            if !needle.is_empty() {
                let mut visited = HashSet::new();
                visited.insert(row.task.id.as_str());
                let mut parent = row.task.parent_id.as_deref();
                while let Some(parent_id) = parent {
                    if !visited.insert(parent_id) {
                        break;
                    }
                    let Some(&parent_idx) = index_by_id.get(parent_id) else {
                        break;
                    };
                    include[parent_idx] = true;
                    parent = rows[parent_idx].task.parent_id.as_deref();
                }
            }
        }
    }

    rows.iter()
        .enumerate()
        .filter_map(|(idx, row)| include[idx].then_some(row))
        .collect()
}

#[allow(dead_code)]
fn matches_task_filter(row: &TaskRowView, filter: TaskFilter) -> bool {
    match filter {
        TaskFilter::All => true,
        TaskFilter::Open => !row.task.completed,
        TaskFilter::Scheduled => !matches!(row.task.schedule, TaskSchedule::Unscheduled),
        TaskFilter::Completed => row.task.completed,
    }
}

#[allow(dead_code)]
fn matches_task_query(row: &TaskRowView, needle: &str) -> bool {
    row.task.title.to_lowercase().contains(needle)
        || row
            .task
            .notes
            .as_deref()
            .is_some_and(|notes| notes.to_lowercase().contains(needle))
        || row
            .schedule_chip
            .as_deref()
            .is_some_and(|chip| chip.to_lowercase().contains(needle))
        || row
            .recurrence_chip
            .as_deref()
            .is_some_and(|chip| chip.to_lowercase().contains(needle))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use chrono::{NaiveDate, NaiveTime, Utc};
    use tasktwine_core::model::{CanonicalTask, TaskSchedule};
    use tasktwine_service::dashboard::{
        AppleAccountSnapshot, DashboardSnapshot, LinkSnapshot, ServiceSnapshot,
    };
    use tasktwine_service::platform::{self, RemindersAccessState};
    use tasktwine_service::tasks::TaskRowView;

    use super::{Route, TaskFilter, default_route_for_snapshot, filter_task_rows};

    fn make_snapshot(config_exists: bool, links: Vec<LinkSnapshot>) -> DashboardSnapshot {
        DashboardSnapshot {
            now: Utc::now(),
            config_path: PathBuf::from("/tmp/config.toml"),
            config_exists,
            config_error: None,
            state_db_path: PathBuf::from("/tmp/state.sqlite3"),
            state_db_exists: false,
            state_db_error: None,
            schema_version: None,
            sync_config: None,
            token_store_kind: None,
            subtasks_sqlite_mode: None,
            latest_blocked_run: None,
            capabilities: platform::capabilities(),
            service: ServiceSnapshot::Unavailable,
            last_run: None,
            recent_runs: Vec::new(),
            google_accounts: Vec::new(),
            apple: AppleAccountSnapshot {
                used_by_groups: false,
                reminders_auth: RemindersAccessState::NotDetermined,
                subtasks_probe: None,
            },
            links,
        }
    }

    fn make_row(
        id: &str,
        title: &str,
        notes: Option<&str>,
        completed: bool,
        schedule: TaskSchedule,
        parent_id: Option<&str>,
        depth: usize,
    ) -> TaskRowView {
        TaskRowView {
            task: CanonicalTask {
                id: id.to_string(),
                group_id: "personal".to_string(),
                title: title.to_string(),
                notes: notes.map(str::to_string),
                completed,
                completed_at: None,
                schedule,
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
    fn default_route_selects_onboarding_when_config_missing_and_first_link_when_present() {
        let missing = make_snapshot(false, Vec::new());
        assert_eq!(default_route_for_snapshot(&missing), Route::Onboarding);

        let present_no_links = make_snapshot(true, Vec::new());
        assert_eq!(
            default_route_for_snapshot(&present_no_links),
            Route::Onboarding
        );

        let mut broken = make_snapshot(true, Vec::new());
        broken.config_error = Some("invalid TOML".to_string());
        assert_eq!(default_route_for_snapshot(&broken), Route::Settings);

        let with_links = make_snapshot(
            true,
            vec![
                LinkSnapshot {
                    id: "personal".to_string(),
                    endpoints: vec!["google:personal [~default]".to_string()],
                    only_scheduled: false,
                    include_completed: true,
                    last_successful_sync_at: None,
                    warning: None,
                },
                LinkSnapshot {
                    id: "work".to_string(),
                    endpoints: vec!["google:work [~default]".to_string()],
                    only_scheduled: true,
                    include_completed: false,
                    last_successful_sync_at: None,
                    warning: None,
                },
            ],
        );
        assert_eq!(
            default_route_for_snapshot(&with_links),
            Route::Link {
                group_id: "personal".to_string(),
            }
        );
    }

    #[test]
    fn filter_task_rows_filters_by_status_and_matches_title_notes_and_subtasks() {
        let timed = TaskSchedule::Timed {
            date: NaiveDate::from_ymd_opt(2026, 12, 27).unwrap(),
            time: NaiveTime::from_hms_opt(14, 30, 0).unwrap(),
            timezone: "UTC".to_string(),
        };
        let all_day = TaskSchedule::AllDay {
            date: NaiveDate::from_ymd_opt(2026, 12, 28).unwrap(),
        };

        let mut parent = make_row(
            "p1",
            "Prepare trip",
            Some("Check passports"),
            false,
            timed,
            None,
            0,
        );
        parent.subtask_count = 1;
        let child = make_row(
            "c1",
            "Book train tickets",
            Some("Express morning seat"),
            false,
            TaskSchedule::Unscheduled,
            Some("p1"),
            1,
        );
        let done = make_row(
            "d1",
            "Submit tax confirmation",
            Some("Filed online"),
            true,
            all_day,
            None,
            0,
        );

        let rows = vec![parent, child, done];
        fn ids(items: Vec<&TaskRowView>) -> Vec<&str> {
            items.into_iter().map(|row| row.task.id.as_str()).collect()
        }

        assert_eq!(
            ids(filter_task_rows(&rows, TaskFilter::All, "")),
            vec!["p1", "c1", "d1"]
        );
        assert_eq!(
            ids(filter_task_rows(&rows, TaskFilter::Open, "")),
            vec!["p1", "c1"]
        );
        assert_eq!(
            ids(filter_task_rows(&rows, TaskFilter::Scheduled, "")),
            vec!["p1", "d1"]
        );
        assert_eq!(
            ids(filter_task_rows(&rows, TaskFilter::Completed, "")),
            vec!["d1"]
        );

        assert_eq!(
            ids(filter_task_rows(&rows, TaskFilter::All, "PREPARE")),
            vec!["p1"]
        );
        assert_eq!(
            ids(filter_task_rows(&rows, TaskFilter::All, "passports")),
            vec!["p1"]
        );
        assert_eq!(
            ids(filter_task_rows(&rows, TaskFilter::All, "train")),
            vec!["p1", "c1"]
        );
        assert_eq!(
            ids(filter_task_rows(&rows, TaskFilter::Open, "express")),
            vec!["p1", "c1"]
        );
        assert_eq!(
            ids(filter_task_rows(&rows, TaskFilter::Completed, "express")),
            Vec::<&str>::new()
        );
        assert_eq!(
            ids(filter_task_rows(&rows, TaskFilter::Completed, "filed")),
            vec!["d1"]
        );
    }
}
