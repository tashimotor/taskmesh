//! Read-only cached task-tree projection for a configured sync link.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use tasktwine_core::model::{CanonicalTask, DayOfWeek, RecurrenceRule, TaskSchedule};
use tasktwine_core::store::{ProviderBinding, StateStore};

/// Result state of loading cached tasks for a sync link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTasksState {
    NotInitialized,
    Ready(LinkTasksSnapshot),
    Error(String),
}

/// Read-only task tree and summary counts for one sync group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkTasksSnapshot {
    pub group_id: String,
    pub total_count: usize,
    pub open_count: usize,
    pub completed_count: usize,
    pub scheduled_count: usize,
    pub rows: Vec<TaskRowView>,
}

/// Display projection of one canonical task and its subtask metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRowView {
    pub task: CanonicalTask,
    pub depth: usize,
    /// Total number of descendant subtasks nested under this row.
    pub subtask_count: usize,
    pub schedule_chip: Option<String>,
    pub recurrence_chip: Option<String>,
    pub providers: Vec<String>,
    pub bindings: Vec<ProviderBinding>,
}

/// Loads the cached read-only task tree for `group_id` without creating missing `state.sqlite3`.
pub fn load_link_tasks(state_db_path: &Path, group_id: &str) -> LinkTasksState {
    if !state_db_path.exists() {
        return LinkTasksState::NotInitialized;
    }

    let store = match StateStore::open_read_only(state_db_path) {
        Ok(store) => store,
        Err(err) => return LinkTasksState::Error(err.to_string()),
    };

    let tasks = match store.list_canonical_tasks(group_id, false) {
        Ok(tasks) => tasks,
        Err(err) => return LinkTasksState::Error(err.to_string()),
    };
    let bindings = match store.list_bindings_for_group(group_id) {
        Ok(bindings) => bindings,
        Err(err) => return LinkTasksState::Error(err.to_string()),
    };

    let rows = build_task_tree(&tasks, &bindings);
    let total_count = rows.len();
    let completed_count = rows.iter().filter(|row| row.task.completed).count();
    let open_count = total_count - completed_count;
    let scheduled_count = rows
        .iter()
        .filter(|row| !matches!(row.task.schedule, TaskSchedule::Unscheduled))
        .count();

    LinkTasksState::Ready(LinkTasksSnapshot {
        group_id: group_id.to_string(),
        total_count,
        open_count,
        completed_count,
        scheduled_count,
        rows,
    })
}

/// Builds a flat pre-order task tree, promoting orphaned and cyclic tasks to top level.
pub fn build_task_tree(tasks: &[CanonicalTask], bindings: &[ProviderBinding]) -> Vec<TaskRowView> {
    if tasks.is_empty() {
        return Vec::new();
    }

    let mut bindings_by_canonical: BTreeMap<&str, Vec<ProviderBinding>> = BTreeMap::new();
    for binding in bindings {
        bindings_by_canonical
            .entry(binding.canonical_id.as_str())
            .or_default()
            .push(binding.clone());
    }

    let mut task_by_id: BTreeMap<&str, &CanonicalTask> = BTreeMap::new();
    for task in tasks {
        task_by_id.entry(task.id.as_str()).or_insert(task);
    }

    // Classify every node iteratively so orphaned tasks, self-parents, and all members of any
    // cycle become top-level roots without dropping rows or recursing.
    let mut promoted_roots: HashSet<&str> = HashSet::new();
    let mut visit_state: HashMap<&str, u8> = HashMap::new();
    for &id in task_by_id.keys() {
        if visit_state.contains_key(id) {
            continue;
        }
        let mut path: Vec<&str> = Vec::new();
        let mut path_index: HashMap<&str, usize> = HashMap::new();
        let mut current = id;
        loop {
            if let Some(&cycle_start) = path_index.get(current) {
                for &cycle_id in &path[cycle_start..] {
                    promoted_roots.insert(cycle_id);
                }
                break;
            }
            if visit_state.get(current) == Some(&2) {
                break;
            }
            visit_state.insert(current, 1);
            path_index.insert(current, path.len());
            path.push(current);

            let Some(parent_id) = task_by_id
                .get(current)
                .and_then(|task| task.parent_id.as_deref())
            else {
                promoted_roots.insert(current);
                break;
            };
            if !task_by_id.contains_key(parent_id) {
                promoted_roots.insert(current);
                break;
            }
            current = parent_id;
        }
        for &visited_id in &path {
            visit_state.insert(visited_id, 2);
        }
    }

    let mut roots: Vec<&CanonicalTask> = Vec::new();
    let mut children_by_parent: HashMap<&str, Vec<&CanonicalTask>> = HashMap::new();
    for (&id, &task) in &task_by_id {
        if promoted_roots.contains(id) {
            roots.push(task);
        } else if let Some(parent_id) = task.parent_id.as_deref() {
            children_by_parent.entry(parent_id).or_default().push(task);
        }
    }

    sort_tasks(&mut roots);
    for children in children_by_parent.values_mut() {
        sort_tasks(children);
    }

    let mut stack: Vec<(&CanonicalTask, usize)> =
        roots.into_iter().rev().map(|task| (task, 0)).collect();
    let mut rows: Vec<TaskRowView> = Vec::with_capacity(task_by_id.len());
    while let Some((task, depth)) = stack.pop() {
        if let Some(children) = children_by_parent.get(task.id.as_str()) {
            for &child in children.iter().rev() {
                stack.push((child, depth + 1));
            }
        }

        let task_bindings = bindings_by_canonical
            .remove(task.id.as_str())
            .unwrap_or_default();
        let providers: Vec<String> = task_bindings
            .iter()
            .map(|binding| binding.provider_id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        rows.push(TaskRowView {
            schedule_chip: format_schedule_chip(&task.schedule),
            recurrence_chip: task.recurrence.as_ref().map(format_recurrence_chip),
            providers,
            bindings: task_bindings,
            task: task.clone(),
            depth,
            subtask_count: 0,
        });
    }

    // Reverse pre-order traversal visits every child before its parent.
    let mut descendants_by_id: HashMap<String, usize> = HashMap::with_capacity(rows.len());
    for row in rows.iter_mut().rev() {
        let count = descendants_by_id.get(&row.task.id).copied().unwrap_or(0);
        row.subtask_count = count;
        if !promoted_roots.contains(row.task.id.as_str())
            && let Some(parent_id) = &row.task.parent_id
        {
            *descendants_by_id.entry(parent_id.clone()).or_insert(0) += count + 1;
        }
    }

    rows
}

fn sort_tasks(tasks: &mut [&CanonicalTask]) {
    tasks.sort_by(|a, b| {
        (
            a.position.is_none(),
            a.position.as_deref().unwrap_or(""),
            a.id.as_str(),
        )
            .cmp(&(
                b.position.is_none(),
                b.position.as_deref().unwrap_or(""),
                b.id.as_str(),
            ))
    });
}

/// Formats a compact schedule label for task list chips.
pub fn format_schedule_chip(schedule: &TaskSchedule) -> Option<String> {
    match schedule {
        TaskSchedule::Unscheduled => None,
        TaskSchedule::AllDay { date } => Some(date.format("%Y-%m-%d").to_string()),
        TaskSchedule::Timed { date, time, .. } => Some(format!(
            "{} {}",
            date.format("%Y-%m-%d"),
            time.format("%H:%M")
        )),
    }
}

/// Formats a compact recurrence label for task list chips.
pub fn format_recurrence_chip(rule: &RecurrenceRule) -> String {
    let interval = rule.effective_interval();
    if rule.daily_schedule.is_some() {
        return if interval == 1 {
            "Daily".to_string()
        } else {
            format!("Every {interval}d")
        };
    }
    if let Some(weekly) = &rule.weekly_schedule {
        let base = if interval == 1 {
            "Weekly".to_string()
        } else {
            format!("Every {interval}w")
        };
        if weekly.days_of_week.is_empty() {
            return base;
        }
        let days = weekly
            .days_of_week
            .iter()
            .copied()
            .map(short_weekday)
            .collect::<Vec<_>>()
            .join(", ");
        return format!("{base} · {days}");
    }
    if let Some(monthly) = &rule.monthly_schedule {
        let base = if interval == 1 {
            "Monthly".to_string()
        } else {
            format!("Every {interval}mo")
        };
        return if let Some(day) = monthly.day_of_month {
            if day == -1 {
                format!("{base} · last day")
            } else {
                format!("{base} · day {day}")
            }
        } else if let Some(ordinal) = &monthly.monthly_day_of_week {
            let ord = match ordinal.week_of_month {
                1 => "1st".to_string(),
                2 => "2nd".to_string(),
                3 => "3rd".to_string(),
                4 => "4th".to_string(),
                5 => "5th".to_string(),
                -1 => "last".to_string(),
                other => other.to_string(),
            };
            format!("{base} · {ord} {}", short_weekday(ordinal.day_of_week))
        } else {
            base
        };
    }
    if rule.yearly_schedule.is_some() {
        return if interval == 1 {
            "Yearly".to_string()
        } else {
            format!("Every {interval}y")
        };
    }
    "Recurring".to_string()
}

fn short_weekday(day: DayOfWeek) -> &'static str {
    match day {
        DayOfWeek::Monday => "Mon",
        DayOfWeek::Tuesday => "Tue",
        DayOfWeek::Wednesday => "Wed",
        DayOfWeek::Thursday => "Thu",
        DayOfWeek::Friday => "Fri",
        DayOfWeek::Saturday => "Sat",
        DayOfWeek::Sunday => "Sun",
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use chrono::{NaiveDate, NaiveTime, Utc};
    use tasktwine_core::model::{
        CanonicalTask, DailySchedule, DayOfWeek, MonthlyDayOfWeek, MonthlySchedule, RecurrenceRule,
        TaskSchedule, WeeklySchedule, YearlySchedule,
    };
    use tasktwine_core::store::{ProviderBinding, StateStore};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tasktwine-tasks-{label}-{}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_task(id: &str, title: &str, parent_id: Option<&str>) -> CanonicalTask {
        CanonicalTask {
            id: id.to_string(),
            group_id: "personal".to_string(),
            title: title.to_string(),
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
        }
    }

    fn make_binding(canonical_id: &str, provider_id: &str, list_id: &str) -> ProviderBinding {
        ProviderBinding {
            group_id: "personal".to_string(),
            canonical_id: canonical_id.to_string(),
            provider_id: provider_id.to_string(),
            list_id: list_id.to_string(),
            remote_task_id: format!("remote-{canonical_id}-{provider_id}"),
            remote_parent_id: None,
            content_hash: None,
            remote_modified_at: None,
            last_synced_at: None,
        }
    }

    #[test]
    fn build_task_tree_handles_subtasks_orphans_and_cycles() {
        let mut parent = make_task("p", "Parent", None);
        parent.position = Some("0001".to_string());
        parent.schedule = TaskSchedule::AllDay {
            date: NaiveDate::from_ymd_opt(2026, 12, 27).unwrap(),
        };
        parent.recurrence = Some(RecurrenceRule {
            weekly_schedule: Some(WeeklySchedule {
                days_of_week: vec![DayOfWeek::Monday],
            }),
            ..Default::default()
        });

        let mut child_1 = make_task("c1", "Child 1", Some("p"));
        child_1.position = Some("0001".to_string());
        let mut child_2 = make_task("c2", "Child 2", Some("p"));
        child_2.position = Some("0002".to_string());

        let mut orphan = make_task("orphan", "Orphan", Some("missing-parent"));
        orphan.position = Some("0002".to_string());

        let mut self_parent = make_task("self", "Self Parent", Some("self"));
        self_parent.position = Some("0003".to_string());

        let mut cycle_a = make_task("cyc-a", "Cycle A", Some("cyc-b"));
        cycle_a.position = Some("0004".to_string());
        let mut cycle_b = make_task("cyc-b", "Cycle B", Some("cyc-a"));
        cycle_b.position = Some("0005".to_string());

        let tasks = vec![
            child_2.clone(),
            cycle_b.clone(),
            orphan.clone(),
            parent.clone(),
            self_parent.clone(),
            cycle_a.clone(),
            child_1.clone(),
        ];
        let bindings = vec![
            make_binding("p", "google:personal", "~default"),
            make_binding("p", "apple", "Personal"),
            make_binding("p", "google:personal", "~default"),
        ];

        let rows = build_task_tree(&tasks, &bindings);
        assert_eq!(rows.len(), 7);

        let ids: Vec<&str> = rows.iter().map(|r| r.task.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["p", "c1", "c2", "orphan", "self", "cyc-a", "cyc-b"]
        );

        let row_by_id = |id: &str| rows.iter().find(|r| r.task.id == id).unwrap();
        assert_eq!(row_by_id("p").depth, 0);
        assert_eq!(row_by_id("p").subtask_count, 2);
        assert_eq!(row_by_id("p").providers, vec!["apple", "google:personal"]);
        assert_eq!(row_by_id("p").bindings.len(), 3);
        assert_eq!(row_by_id("p").schedule_chip.as_deref(), Some("2026-12-27"));
        assert_eq!(
            row_by_id("p").recurrence_chip.as_deref(),
            Some("Weekly · Mon")
        );

        assert_eq!(row_by_id("c1").depth, 1);
        assert_eq!(row_by_id("c1").subtask_count, 0);
        assert_eq!(row_by_id("c2").depth, 1);
        assert_eq!(row_by_id("c2").subtask_count, 0);

        for promoted in ["orphan", "self", "cyc-a", "cyc-b"] {
            assert_eq!(
                row_by_id(promoted).depth,
                0,
                "expected '{promoted}' to be promoted to top level"
            );
            assert_eq!(row_by_id(promoted).subtask_count, 0);
        }
    }

    #[test]
    fn load_link_tasks_returns_not_initialized_without_creating_db() {
        let temp = TempDir::new("missing-db");
        let db_path = temp.0.join("nested").join("state.sqlite3");
        assert!(!db_path.exists());

        assert_eq!(
            load_link_tasks(&db_path, "personal"),
            LinkTasksState::NotInitialized
        );
        assert!(!db_path.exists());
        assert!(!temp.0.join("nested").exists());
    }

    #[test]
    fn load_link_tasks_reads_existing_db_and_excludes_deleted_tasks() {
        let temp = TempDir::new("ready-db");
        let db_path = temp.0.join("state.sqlite3");
        let store = StateStore::open(&db_path).unwrap();
        store.ensure_group("personal").unwrap();

        let mut open_scheduled = make_task("t1", "Scheduled open", None);
        open_scheduled.schedule = TaskSchedule::Timed {
            date: NaiveDate::from_ymd_opt(2026, 12, 27).unwrap(),
            time: NaiveTime::from_hms_opt(14, 30, 0).unwrap(),
            timezone: "UTC".to_string(),
        };

        let mut completed = make_task("t2", "Completed task", Some("t1"));
        completed.completed = true;
        completed.completed_at = Some(Utc::now());

        let mut deleted = make_task("t3", "Deleted task", None);
        deleted.deleted_at = Some(Utc::now());

        store.upsert_canonical_task(&open_scheduled).unwrap();
        store.upsert_canonical_task(&completed).unwrap();
        store.upsert_canonical_task(&deleted).unwrap();
        store
            .upsert_binding(&make_binding("t1", "google:personal", "~default"))
            .unwrap();
        store
            .upsert_binding(&make_binding("t1", "apple", "Personal"))
            .unwrap();
        drop(store);

        let state = load_link_tasks(&db_path, "personal");
        let LinkTasksState::Ready(snapshot) = state else {
            panic!("expected Ready state, got {state:?}");
        };
        assert_eq!(snapshot.group_id, "personal");
        assert_eq!(snapshot.total_count, 2);
        assert_eq!(snapshot.open_count, 1);
        assert_eq!(snapshot.completed_count, 1);
        assert_eq!(snapshot.scheduled_count, 1);
        assert_eq!(snapshot.rows[0].task.id, "t1");
        assert_eq!(snapshot.rows[0].depth, 0);
        assert_eq!(snapshot.rows[0].subtask_count, 1);
        assert_eq!(
            snapshot.rows[0].schedule_chip.as_deref(),
            Some("2026-12-27 14:30")
        );
        assert_eq!(snapshot.rows[0].providers, vec!["apple", "google:personal"]);
        assert_eq!(snapshot.rows[1].task.id, "t2");
        assert_eq!(snapshot.rows[1].depth, 1);
    }

    #[test]
    fn format_schedule_chip_and_recurrence_chip_cover_variants() {
        assert_eq!(format_schedule_chip(&TaskSchedule::Unscheduled), None);
        assert_eq!(
            format_schedule_chip(&TaskSchedule::AllDay {
                date: NaiveDate::from_ymd_opt(2026, 12, 27).unwrap(),
            }),
            Some("2026-12-27".to_string())
        );
        assert_eq!(
            format_schedule_chip(&TaskSchedule::Timed {
                date: NaiveDate::from_ymd_opt(2026, 12, 27).unwrap(),
                time: NaiveTime::from_hms_opt(9, 5, 0).unwrap(),
                timezone: "Europe/Berlin".to_string(),
            }),
            Some("2026-12-27 09:05".to_string())
        );

        assert_eq!(
            format_recurrence_chip(&RecurrenceRule {
                daily_schedule: Some(DailySchedule {}),
                ..Default::default()
            }),
            "Daily"
        );
        assert_eq!(
            format_recurrence_chip(&RecurrenceRule {
                interval: Some(3),
                daily_schedule: Some(DailySchedule {}),
                ..Default::default()
            }),
            "Every 3d"
        );
        assert_eq!(
            format_recurrence_chip(&RecurrenceRule {
                weekly_schedule: Some(WeeklySchedule {
                    days_of_week: vec![DayOfWeek::Monday, DayOfWeek::Thursday],
                }),
                ..Default::default()
            }),
            "Weekly · Mon, Thu"
        );
        assert_eq!(
            format_recurrence_chip(&RecurrenceRule {
                interval: Some(2),
                weekly_schedule: Some(WeeklySchedule::default()),
                ..Default::default()
            }),
            "Every 2w"
        );
        assert_eq!(
            format_recurrence_chip(&RecurrenceRule {
                monthly_schedule: Some(MonthlySchedule {
                    day_of_month: Some(15),
                    monthly_day_of_week: None,
                }),
                ..Default::default()
            }),
            "Monthly · day 15"
        );
        assert_eq!(
            format_recurrence_chip(&RecurrenceRule {
                monthly_schedule: Some(MonthlySchedule {
                    day_of_month: Some(-1),
                    monthly_day_of_week: None,
                }),
                ..Default::default()
            }),
            "Monthly · last day"
        );
        assert_eq!(
            format_recurrence_chip(&RecurrenceRule {
                interval: Some(2),
                monthly_schedule: Some(MonthlySchedule {
                    day_of_month: None,
                    monthly_day_of_week: Some(MonthlyDayOfWeek {
                        week_of_month: -1,
                        day_of_week: DayOfWeek::Friday,
                    }),
                }),
                ..Default::default()
            }),
            "Every 2mo · last Fri"
        );
        assert_eq!(
            format_recurrence_chip(&RecurrenceRule {
                yearly_schedule: Some(YearlySchedule {}),
                ..Default::default()
            }),
            "Yearly"
        );
        assert_eq!(
            format_recurrence_chip(&RecurrenceRule::default()),
            "Recurring"
        );
    }
}
