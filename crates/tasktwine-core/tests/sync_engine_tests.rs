use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use tasktwine_core::config::{
    AppConfig, ConflictPolicy, DeletePolicy, GroupEndpoint, SyncConfig, SyncGroupConfig,
};
use tasktwine_core::engine::{SyncEngine, SyncOptions};
use tasktwine_core::error::{Result, TaskTwineError};
use tasktwine_core::model::{
    CanonicalTask, DailySchedule, DayOfWeek, MonthlySchedule, RecurrenceRule, RemoteList,
    RemoteTask, SyncEvent, TaskSchedule, TriggerKind, WeeklySchedule,
};
use tasktwine_core::provider::{FetchScope, ProviderCapabilities, ProviderKind, TaskProvider};
use tasktwine_core::store::StateStore;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProviderCall {
    ListContainers,
    EnsureContainer {
        name: String,
    },
    FetchTasks {
        list_id: String,
        is_full: bool,
        completed_since: Option<DateTime<Utc>>,
    },
    GetTask {
        list_id: String,
        task_id: String,
    },
    CreateTask {
        list_id: String,
        title: String,
        remote_parent_id: Option<String>,
        suppress_alarm: bool,
        remote_id: String,
    },
    UpdateTask {
        list_id: String,
        remote_task_id: String,
        title: String,
        remote_parent_id: Option<String>,
        suppress_alarm: bool,
    },
    SetCompleted {
        list_id: String,
        remote_task_id: String,
        completed: bool,
    },
    DeleteTask {
        list_id: String,
        remote_task_id: String,
    },
}

struct MockState {
    lists: Vec<RemoteList>,
    tasks: HashMap<(String, String), RemoteTask>,
    /// Optional override for `fetch_tasks(Incremental)` to simulate providers omitting unchanged/completed tasks.
    incremental_visible: Option<HashSet<(String, String)>>,
    calls: Vec<ProviderCall>,
    next_id: usize,
    id_prefix: String,
    elicitation_on_delete: bool,
    not_found_on_missing_get: bool,
    fail_set_completed: bool,
    drop_parent_on_write: bool,
    create_ignores_completed: bool,
    replace_on_recurrence_mode_change: bool,
    strip_recurrence_on_complete: bool,
    spawn_next_on_complete: bool,
}

#[derive(Clone)]
struct MockProvider {
    id: String,
    kind: ProviderKind,
    caps: ProviderCapabilities,
    state: Arc<Mutex<MockState>>,
}

impl MockProvider {
    fn new(id: &str, kind: ProviderKind, caps: ProviderCapabilities, prefix: &str) -> Self {
        Self {
            id: id.to_string(),
            kind,
            caps,
            state: Arc::new(Mutex::new(MockState {
                lists: Vec::new(),
                tasks: HashMap::new(),
                incremental_visible: None,
                calls: Vec::new(),
                next_id: 1,
                id_prefix: prefix.to_string(),
                elicitation_on_delete: false,
                not_found_on_missing_get: false,
                fail_set_completed: false,
                drop_parent_on_write: false,
                create_ignores_completed: false,
                replace_on_recurrence_mode_change: false,
                strip_recurrence_on_complete: false,
                spawn_next_on_complete: false,
            })),
        }
    }

    fn add_list(&self, id: &str, title: &str, is_default: bool) {
        let mut s = self.state.lock().unwrap();
        s.lists.push(RemoteList {
            id: id.to_string(),
            title: title.to_string(),
            is_default,
        });
    }

    fn insert_task(&self, task: RemoteTask) {
        let mut s = self.state.lock().unwrap();
        s.tasks
            .insert((task.list_id.clone(), task.remote_id.clone()), task);
    }

    fn get_stored_task(&self, list_id: &str, remote_id: &str) -> Option<RemoteTask> {
        let s = self.state.lock().unwrap();
        s.tasks
            .get(&(list_id.to_string(), remote_id.to_string()))
            .cloned()
    }

    fn tasks_in_list(&self, list_id: &str) -> Vec<RemoteTask> {
        let s = self.state.lock().unwrap();
        let mut out: Vec<_> = s
            .tasks
            .values()
            .filter(|t| t.list_id == list_id && !t.deleted)
            .cloned()
            .collect();
        out.sort_by(|a, b| a.remote_id.cmp(&b.remote_id));
        out
    }

    fn mutate_task<F>(&self, list_id: &str, remote_id: &str, f: F)
    where
        F: FnOnce(&mut RemoteTask),
    {
        let mut s = self.state.lock().unwrap();
        let task = s
            .tasks
            .get_mut(&(list_id.to_string(), remote_id.to_string()))
            .expect("task must exist");
        f(task);
    }

    fn remove_task(&self, list_id: &str, remote_id: &str) {
        let mut s = self.state.lock().unwrap();
        s.tasks
            .remove(&(list_id.to_string(), remote_id.to_string()));
    }

    fn set_incremental_visible(&self, visible: Option<HashSet<(String, String)>>) {
        let mut s = self.state.lock().unwrap();
        s.incremental_visible = visible;
    }

    fn set_elicitation_on_delete(&self, enabled: bool) {
        let mut s = self.state.lock().unwrap();
        s.elicitation_on_delete = enabled;
    }

    fn set_not_found_on_missing_get(&self, enabled: bool) {
        let mut s = self.state.lock().unwrap();
        s.not_found_on_missing_get = enabled;
    }

    fn set_fail_set_completed(&self, enabled: bool) {
        let mut s = self.state.lock().unwrap();
        s.fail_set_completed = enabled;
    }

    fn set_drop_parent_on_write(&self, enabled: bool) {
        let mut s = self.state.lock().unwrap();
        s.drop_parent_on_write = enabled;
    }

    fn set_create_ignores_completed(&self, enabled: bool) {
        let mut s = self.state.lock().unwrap();
        s.create_ignores_completed = enabled;
    }

    fn set_replace_on_recurrence_mode_change(&self, enabled: bool) {
        let mut s = self.state.lock().unwrap();
        s.replace_on_recurrence_mode_change = enabled;
    }

    fn set_strip_recurrence_on_complete(&self, enabled: bool) {
        let mut s = self.state.lock().unwrap();
        s.strip_recurrence_on_complete = enabled;
    }

    fn set_spawn_next_on_complete(&self, enabled: bool) {
        let mut s = self.state.lock().unwrap();
        s.spawn_next_on_complete = enabled;
    }

    fn replace_list(&self, old_id: &str, new_id: &str, title: &str, is_default: bool) {
        let mut s = self.state.lock().unwrap();
        s.lists.retain(|l| l.id != old_id);
        s.lists.push(RemoteList {
            id: new_id.to_string(),
            title: title.to_string(),
            is_default,
        });
    }

    fn take_calls(&self) -> Vec<ProviderCall> {
        let mut s = self.state.lock().unwrap();
        std::mem::take(&mut s.calls)
    }

    fn clear_calls(&self) {
        self.state.lock().unwrap().calls.clear();
    }
}

#[async_trait]
impl TaskProvider for MockProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> ProviderKind {
        self.kind
    }

    fn capabilities(&self) -> ProviderCapabilities {
        self.caps
    }

    async fn list_containers(&self) -> Result<Vec<RemoteList>> {
        let mut s = self.state.lock().unwrap();
        s.calls.push(ProviderCall::ListContainers);
        Ok(s.lists.clone())
    }

    async fn ensure_container(&self, name: &str) -> Result<RemoteList> {
        let mut s = self.state.lock().unwrap();
        s.calls.push(ProviderCall::EnsureContainer {
            name: name.to_string(),
        });
        if let Some(existing) = s
            .lists
            .iter()
            .find(|l| l.id == name || l.title == name || (name == "~default" && l.is_default))
        {
            return Ok(existing.clone());
        }
        let list = RemoteList {
            id: format!("list-{}", name.to_lowercase().replace(' ', "-")),
            title: name.to_string(),
            is_default: name == "~default",
        };
        s.lists.push(list.clone());
        Ok(list)
    }

    async fn fetch_tasks(&self, list_id: &str, scope: FetchScope) -> Result<Vec<RemoteTask>> {
        let mut s = self.state.lock().unwrap();
        let (is_full, completed_since) = match scope {
            FetchScope::Full => (true, None),
            FetchScope::Incremental { completed_since } => (false, Some(completed_since)),
        };
        s.calls.push(ProviderCall::FetchTasks {
            list_id: list_id.to_string(),
            is_full,
            completed_since,
        });
        let mut out = Vec::new();
        for ((l_id, r_id), task) in &s.tasks {
            if l_id != list_id {
                continue;
            }
            if !is_full
                && let Some(visible) = &s.incremental_visible
                && !visible.contains(&(l_id.clone(), r_id.clone()))
            {
                continue;
            }
            if is_full && task.deleted {
                continue;
            }
            out.push(task.clone());
        }
        out.sort_by(|a, b| a.remote_id.cmp(&b.remote_id));
        Ok(out)
    }

    async fn get_task(&self, list_id: &str, task_id: &str) -> Result<Option<RemoteTask>> {
        let mut s = self.state.lock().unwrap();
        s.calls.push(ProviderCall::GetTask {
            list_id: list_id.to_string(),
            task_id: task_id.to_string(),
        });
        match s.tasks.get(&(list_id.to_string(), task_id.to_string())) {
            Some(t) => Ok(Some(t.clone())),
            None if s.not_found_on_missing_get => {
                Err(TaskTwineError::NotFound(format!("{list_id}/{task_id}")))
            }
            None => Ok(None),
        }
    }

    async fn create_task(
        &self,
        list_id: &str,
        task: &CanonicalTask,
        remote_parent_id: Option<&str>,
        suppress_alarm: bool,
    ) -> Result<RemoteTask> {
        let mut s = self.state.lock().unwrap();
        let remote_id = loop {
            let candidate = format!("{}-{}", s.id_prefix, s.next_id);
            s.next_id += 1;
            if !s
                .tasks
                .contains_key(&(list_id.to_string(), candidate.clone()))
            {
                break candidate;
            }
        };
        s.calls.push(ProviderCall::CreateTask {
            list_id: list_id.to_string(),
            title: task.title.clone(),
            remote_parent_id: remote_parent_id.map(str::to_string),
            suppress_alarm,
            remote_id: remote_id.clone(),
        });
        let stored_schedule = if self.caps.due_time {
            task.schedule.clone()
        } else {
            match task.schedule {
                TaskSchedule::Unscheduled => TaskSchedule::Unscheduled,
                TaskSchedule::AllDay { date } | TaskSchedule::Timed { date, .. } => {
                    TaskSchedule::AllDay { date }
                }
            }
        };
        let (created_completed, created_completed_at) = if s.create_ignores_completed {
            (false, None)
        } else {
            (task.completed, task.completed_at)
        };
        let remote = RemoteTask {
            remote_id: remote_id.clone(),
            list_id: list_id.to_string(),
            title: task.title.clone(),
            notes: task.notes.clone(),
            completed: created_completed,
            completed_at: created_completed_at,
            schedule: stored_schedule,
            deadline_date: matches!(self.kind, ProviderKind::Google)
                .then_some(task.deadline_date)
                .flatten(),
            recurrence: if self.caps.recurrence_write {
                task.recurrence.clone()
            } else {
                None
            },
            starred: self.caps.starred && task.starred,
            priority: self.caps.priority.then_some(task.priority).flatten(),
            remote_parent_id: if self.caps.subtasks_write && !s.drop_parent_on_write {
                remote_parent_id.map(str::to_string)
            } else {
                None
            },
            position: task.position.clone(),
            link: None,
            modified_at: task.modified_at,
            deleted: false,
        };
        s.tasks
            .insert((list_id.to_string(), remote_id), remote.clone());
        Ok(remote)
    }

    async fn update_task(
        &self,
        list_id: &str,
        remote_task_id: &str,
        task: &CanonicalTask,
        remote_parent_id: Option<&str>,
        suppress_alarm: bool,
    ) -> Result<RemoteTask> {
        let mut s = self.state.lock().unwrap();
        s.calls.push(ProviderCall::UpdateTask {
            list_id: list_id.to_string(),
            remote_task_id: remote_task_id.to_string(),
            title: task.title.clone(),
            remote_parent_id: remote_parent_id.map(str::to_string),
            suppress_alarm,
        });
        let key = (list_id.to_string(), remote_task_id.to_string());
        let existing = s
            .tasks
            .get(&key)
            .cloned()
            .ok_or_else(|| TaskTwineError::NotFound(remote_task_id.to_string()))?;

        let stored_schedule = if self.caps.due_time {
            task.schedule.clone()
        } else {
            match task.schedule {
                TaskSchedule::Unscheduled => TaskSchedule::Unscheduled,
                TaskSchedule::AllDay { date } | TaskSchedule::Timed { date, .. } => {
                    TaskSchedule::AllDay { date }
                }
            }
        };
        let updated = RemoteTask {
            remote_id: remote_task_id.to_string(),
            list_id: list_id.to_string(),
            title: task.title.clone(),
            notes: task.notes.clone(),
            completed: existing.completed,
            completed_at: existing.completed_at,
            schedule: stored_schedule,
            deadline_date: if matches!(self.kind, ProviderKind::Google) {
                task.deadline_date
            } else {
                existing.deadline_date
            },
            recurrence: if self.caps.recurrence_write {
                task.recurrence.clone()
            } else {
                existing.recurrence
            },
            starred: if self.caps.starred {
                task.starred
            } else {
                existing.starred
            },
            priority: if self.caps.priority {
                task.priority
            } else {
                existing.priority
            },
            remote_parent_id: if self.caps.subtasks_write && !s.drop_parent_on_write {
                remote_parent_id.map(str::to_string)
            } else if s.drop_parent_on_write {
                None
            } else {
                existing.remote_parent_id
            },
            position: task.position.clone().or(existing.position),
            link: existing.link,
            modified_at: task.modified_at.or(existing.modified_at),
            deleted: false,
        };
        s.tasks.insert(key, updated.clone());
        Ok(updated)
    }

    async fn update_task_with_prev_recurrence(
        &self,
        list_id: &str,
        remote_task_id: &str,
        task: &CanonicalTask,
        prev_recurrence: Option<&RecurrenceRule>,
        remote_parent_id: Option<&str>,
        suppress_alarm: bool,
    ) -> Result<RemoteTask> {
        let replace = {
            let s = self.state.lock().unwrap();
            s.replace_on_recurrence_mode_change
                && !task.completed
                && prev_recurrence.is_some() != task.recurrence.is_some()
        };
        if !replace {
            return self
                .update_task(
                    list_id,
                    remote_task_id,
                    task,
                    remote_parent_id,
                    suppress_alarm,
                )
                .await;
        }
        let created = self
            .create_task(list_id, task, remote_parent_id, suppress_alarm)
            .await?;
        self.delete_task(list_id, remote_task_id).await?;
        Ok(created)
    }

    async fn set_completed(
        &self,
        list_id: &str,
        remote_task_id: &str,
        completed: bool,
    ) -> Result<RemoteTask> {
        let mut s = self.state.lock().unwrap();
        s.calls.push(ProviderCall::SetCompleted {
            list_id: list_id.to_string(),
            remote_task_id: remote_task_id.to_string(),
            completed,
        });
        if s.fail_set_completed {
            return Err(TaskTwineError::Provider {
                provider: self.id.clone(),
                message: "transient set_completed failure".to_string(),
            });
        }
        let spawn_next = s.spawn_next_on_complete;
        let strip_rec = s.strip_recurrence_on_complete;
        let key = (list_id.to_string(), remote_task_id.to_string());
        let (result_task, spawned) = {
            let existing = s
                .tasks
                .get_mut(&key)
                .ok_or_else(|| TaskTwineError::NotFound(remote_task_id.to_string()))?;
            let spawned = if completed
                && spawn_next
                && let Some(rule) = existing.recurrence.clone()
            {
                let next_schedule = match &existing.schedule {
                    TaskSchedule::Unscheduled => None,
                    TaskSchedule::AllDay { date } => rule
                        .next_occurrence_date(*date)
                        .map(|d| TaskSchedule::AllDay { date: d }),
                    TaskSchedule::Timed {
                        date,
                        time,
                        timezone,
                    } => rule
                        .next_occurrence_date(*date)
                        .map(|d| TaskSchedule::Timed {
                            date: d,
                            time: *time,
                            timezone: timezone.clone(),
                        }),
                };
                next_schedule.map(|schedule| RemoteTask {
                    remote_id: String::new(),
                    list_id: existing.list_id.clone(),
                    title: existing.title.clone(),
                    notes: existing.notes.clone(),
                    completed: false,
                    completed_at: None,
                    schedule,
                    deadline_date: None,
                    recurrence: Some(rule),
                    starred: existing.starred,
                    priority: existing.priority,
                    remote_parent_id: existing.remote_parent_id.clone(),
                    position: existing.position.clone(),
                    link: None,
                    modified_at: existing.modified_at,
                    deleted: false,
                })
            } else {
                None
            };
            existing.completed = completed;
            existing.completed_at = completed.then(Utc::now);
            if completed && strip_rec {
                existing.recurrence = None;
            }
            (existing.clone(), spawned)
        };
        if let Some(mut next_task) = spawned {
            let next_id = loop {
                let candidate = format!("{}-{}", s.id_prefix, s.next_id);
                s.next_id += 1;
                if !s
                    .tasks
                    .contains_key(&(list_id.to_string(), candidate.clone()))
                {
                    break candidate;
                }
            };
            next_task.remote_id = next_id.clone();
            s.tasks.insert((list_id.to_string(), next_id), next_task);
        }
        Ok(result_task)
    }

    async fn delete_task(&self, list_id: &str, remote_task_id: &str) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        s.calls.push(ProviderCall::DeleteTask {
            list_id: list_id.to_string(),
            remote_task_id: remote_task_id.to_string(),
        });
        if s.elicitation_on_delete {
            return Err(TaskTwineError::ElicitationRequired(
                "user confirmation form required".to_string(),
            ));
        }
        s.tasks
            .remove(&(list_id.to_string(), remote_task_id.to_string()));
        Ok(())
    }
}

fn google_caps() -> ProviderCapabilities {
    ProviderCapabilities {
        due_time: true,
        recurrence_read: true,
        recurrence_write: true,
        subtasks_read: true,
        subtasks_write: true,
        delete: true,
        reopen: true,
        starred: true,
        priority: false,
        completed_history: true,
        change_events: false,
    }
}

fn apple_full_caps() -> ProviderCapabilities {
    ProviderCapabilities {
        due_time: true,
        recurrence_read: true,
        recurrence_write: true,
        subtasks_read: true,
        subtasks_write: true,
        delete: true,
        reopen: true,
        starred: false,
        priority: true,
        completed_history: true,
        change_events: true,
    }
}

fn apple_limited_caps() -> ProviderCapabilities {
    ProviderCapabilities {
        due_time: true,
        recurrence_read: false,
        recurrence_write: false,
        subtasks_read: false,
        subtasks_write: false,
        delete: true,
        reopen: true,
        starred: false,
        priority: true,
        completed_history: true,
        change_events: true,
    }
}

fn make_remote(list_id: &str, remote_id: &str, title: &str) -> RemoteTask {
    RemoteTask {
        remote_id: remote_id.to_string(),
        list_id: list_id.to_string(),
        title: title.to_string(),
        notes: None,
        completed: false,
        completed_at: None,
        schedule: TaskSchedule::Unscheduled,
        deadline_date: None,
        recurrence: None,
        starred: false,
        priority: None,
        remote_parent_id: None,
        position: None,
        link: None,
        modified_at: None,
        deleted: false,
    }
}

fn ts(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap()
}

fn basic_config(sync: SyncConfig) -> AppConfig {
    AppConfig {
        sync,
        groups: vec![SyncGroupConfig {
            id: "default".to_string(),
            only_scheduled: false,
            include_completed: true,
            endpoints: vec![
                GroupEndpoint {
                    provider: ProviderKind::Google,
                    account: None,
                    list: "~default".to_string(),
                },
                GroupEndpoint {
                    provider: ProviderKind::Apple,
                    account: None,
                    list: "Google Tasks".to_string(),
                },
            ],
        }],
        ..Default::default()
    }
}

fn make_setup(
    config: AppConfig,
    google_caps: ProviderCapabilities,
    apple_caps: ProviderCapabilities,
) -> (SyncEngine, MockProvider, MockProvider) {
    let google = MockProvider::new("google:default", ProviderKind::Google, google_caps, "g");
    google.add_list("~default", "My Tasks", true);
    let apple = MockProvider::new("apple", ProviderKind::Apple, apple_caps, "a");
    apple.add_list("list-apple", "Google Tasks", false);

    let mut providers: HashMap<String, Arc<dyn TaskProvider>> = HashMap::new();
    providers.insert("google:default".to_string(), Arc::new(google.clone()));
    providers.insert("apple".to_string(), Arc::new(apple.clone()));

    let store = StateStore::open_in_memory().unwrap();
    let engine = SyncEngine::new(config, store, providers);
    (engine, google, apple)
}

fn default_opts() -> SyncOptions {
    SyncOptions::default()
}

#[tokio::test]
async fn bidirectional_create_update_complete_and_reopen() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );

    // Create task on Google and another on Apple.
    let mut g1 = make_remote("~default", "g-init", "Plan trip");
    g1.notes = Some("book flights".to_string());
    g1.schedule = TaskSchedule::AllDay {
        date: NaiveDate::from_ymd_opt(2026, 12, 30).unwrap(),
    };
    g1.modified_at = Some(ts(1_800_000_000));
    google.insert_task(g1);

    let mut a1 = make_remote("list-apple", "a-init", "Call dentist");
    a1.schedule = TaskSchedule::Timed {
        date: NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
        time: NaiveTime::from_hms_opt(14, 15, 0).unwrap(),
        timezone: "Europe/Moscow".to_string(),
    };
    a1.modified_at = Some(ts(1_800_000_005));
    apple.insert_task(a1);

    let r1 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r1.created, 2);
    assert_eq!(google.tasks_in_list("~default").len(), 2);
    assert_eq!(apple.tasks_in_list("list-apple").len(), 2);

    let apple_trip = apple
        .tasks_in_list("list-apple")
        .into_iter()
        .find(|t| t.title == "Plan trip")
        .unwrap();
    assert_eq!(apple_trip.notes.as_deref(), Some("book flights"));

    let google_dentist = google
        .tasks_in_list("~default")
        .into_iter()
        .find(|t| t.title == "Call dentist")
        .unwrap();
    assert_eq!(
        google_dentist.schedule,
        TaskSchedule::Timed {
            date: NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
            time: NaiveTime::from_hms_opt(14, 15, 0).unwrap(),
            timezone: "Europe/Moscow".to_string(),
        }
    );

    // Update title, notes, exact time, and timezone from Google -> Apple.
    google.mutate_task("~default", "g-init", |t| {
        t.title = "Plan winter trip".to_string();
        t.notes = Some("book flights and hotel".to_string());
        t.schedule = TaskSchedule::Timed {
            date: NaiveDate::from_ymd_opt(2027, 1, 2).unwrap(),
            time: NaiveTime::from_hms_opt(9, 45, 0).unwrap(),
            timezone: "America/New_York".to_string(),
        };
        t.modified_at = Some(ts(1_800_000_100));
    });
    // Complete Apple-origin task from Apple -> Google.
    apple.mutate_task("list-apple", "a-init", |t| {
        t.completed = true;
        t.completed_at = Some(ts(1_800_000_110));
        t.modified_at = Some(ts(1_800_000_110));
    });

    let r2 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r2.updated, 1);
    assert_eq!(r2.completed, 1);

    let apple_trip = apple
        .get_stored_task("list-apple", &apple_trip.remote_id)
        .unwrap();
    assert_eq!(apple_trip.title, "Plan winter trip");
    assert_eq!(apple_trip.notes.as_deref(), Some("book flights and hotel"));
    assert_eq!(
        apple_trip.schedule,
        TaskSchedule::Timed {
            date: NaiveDate::from_ymd_opt(2027, 1, 2).unwrap(),
            time: NaiveTime::from_hms_opt(9, 45, 0).unwrap(),
            timezone: "America/New_York".to_string(),
        }
    );
    assert!(
        google
            .get_stored_task("~default", &google_dentist.remote_id)
            .unwrap()
            .completed
    );

    // Reopen from Google -> Apple.
    google.mutate_task("~default", &google_dentist.remote_id, |t| {
        t.completed = false;
        t.completed_at = None;
        t.modified_at = Some(ts(1_800_000_200));
    });
    // Complete Google-origin task from Apple -> Google.
    apple.mutate_task("list-apple", &apple_trip.remote_id, |t| {
        t.completed = true;
        t.completed_at = Some(ts(1_800_000_210));
        t.modified_at = Some(ts(1_800_000_210));
    });

    let r3 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r3.reopened, 1);
    assert_eq!(r3.completed, 1);
    assert!(
        !apple
            .get_stored_task("list-apple", "a-init")
            .unwrap()
            .completed
    );
    assert!(
        google
            .get_stored_task("~default", "g-init")
            .unwrap()
            .completed
    );

    // Repeated sync performs zero writes.
    let r4 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r4.created, 0);
    assert_eq!(r4.updated, 0);
    assert_eq!(r4.completed, 0);
    assert_eq!(r4.reopened, 0);
    assert_eq!(r4.deleted, 0);
}

#[tokio::test]
async fn conflict_policies_resolve_deterministically() {
    for (policy, g_time, a_time, expected_title) in [
        (ConflictPolicy::NewestWins, 100, 200, "Apple edit"),
        (ConflictPolicy::NewestWins, 300, 200, "Google edit"),
        (ConflictPolicy::NewestWins, 200, 200, "Google edit"),
        (ConflictPolicy::GoogleWins, 100, 500, "Google edit"),
        (ConflictPolicy::AppleWins, 500, 100, "Apple edit"),
    ] {
        let cfg = basic_config(SyncConfig {
            conflict_policy: policy,
            ..Default::default()
        });
        let (engine, google, apple) = make_setup(cfg, google_caps(), apple_full_caps());

        google.insert_task(make_remote("~default", "g-1", "Original"));
        engine.sync(default_opts()).await.unwrap();
        let apple_id = apple.tasks_in_list("list-apple")[0].remote_id.clone();

        google.mutate_task("~default", "g-1", |t| {
            t.title = "Google edit".to_string();
            t.modified_at = Some(ts(1_800_000_000 + g_time));
        });
        apple.mutate_task("list-apple", &apple_id, |t| {
            t.title = "Apple edit".to_string();
            t.modified_at = Some(ts(1_800_000_000 + a_time));
        });

        let report = engine.sync(default_opts()).await.unwrap();
        assert_eq!(report.conflicts, 1, "policy={policy:?}");
        assert_eq!(
            google.get_stored_task("~default", "g-1").unwrap().title,
            expected_title,
            "policy={policy:?}"
        );
        assert_eq!(
            apple
                .get_stored_task("list-apple", &apple_id)
                .unwrap()
                .title,
            expected_title,
            "policy={policy:?}"
        );

        let repeat = engine.sync(default_opts()).await.unwrap();
        assert_eq!(repeat.updated, 0);
        assert_eq!(repeat.conflicts, 0);
    }
}

#[tokio::test]
async fn capability_aware_projection_preserves_unsupported_fields() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_limited_caps(),
    );

    let mut parent = make_remote("~default", "g-parent", "Parent");
    parent.modified_at = Some(ts(1_800_000_000));
    google.insert_task(parent);

    let rule = RecurrenceRule {
        interval: Some(1),
        daily_schedule: Some(DailySchedule {}),
        ..Default::default()
    };
    let mut child = make_remote("~default", "g-child", "Daily check-in");
    child.remote_parent_id = Some("g-parent".to_string());
    child.recurrence = Some(rule.clone());
    child.starred = true;
    child.deadline_date = NaiveDate::from_ymd_opt(2027, 2, 1);
    child.priority = Some(3);
    child.modified_at = Some(ts(1_800_000_001));
    google.insert_task(child);

    engine.sync(default_opts()).await.unwrap();
    let apple_child_id = apple
        .tasks_in_list("list-apple")
        .into_iter()
        .find(|t| t.title == "Daily check-in")
        .unwrap()
        .remote_id;

    // Apple updates title while lacking subtasks, recurrence, starred, and deadline support.
    apple.mutate_task("list-apple", &apple_child_id, |t| {
        t.title = "Daily standup".to_string();
        t.priority = Some(1);
        t.modified_at = Some(ts(1_800_000_100));
    });

    let r2 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r2.updated, 1);

    let g_child = google.get_stored_task("~default", "g-child").unwrap();
    assert_eq!(g_child.title, "Daily standup");
    assert_eq!(g_child.remote_parent_id.as_deref(), Some("g-parent"));
    assert_eq!(g_child.recurrence, Some(rule));
    assert!(g_child.starred);
    assert_eq!(g_child.deadline_date, NaiveDate::from_ymd_opt(2027, 2, 1));

    // Next sync is a clean no-op.
    let r3 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r3.updated, 0);
    assert_eq!(r3.created, 0);
}

#[tokio::test]
async fn provider_without_due_time_preserves_existing_time_and_timezone() {
    let mut no_due_time_caps = apple_limited_caps();
    no_due_time_caps.due_time = false;
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        no_due_time_caps,
    );

    let mut g1 = make_remote("~default", "g-1", "Standup");
    g1.schedule = TaskSchedule::Timed {
        date: NaiveDate::from_ymd_opt(2026, 12, 26).unwrap(),
        time: NaiveTime::from_hms_opt(10, 30, 0).unwrap(),
        timezone: "Europe/Berlin".to_string(),
    };
    google.insert_task(g1);
    engine.sync(default_opts()).await.unwrap();

    let apple_id = apple.tasks_in_list("list-apple")[0].remote_id.clone();
    apple.mutate_task("list-apple", &apple_id, |t| {
        t.title = "Team standup".to_string();
    });

    engine.sync(default_opts()).await.unwrap();
    let g_after = google.get_stored_task("~default", "g-1").unwrap();
    assert_eq!(g_after.title, "Team standup");
    assert_eq!(
        g_after.schedule,
        TaskSchedule::Timed {
            date: NaiveDate::from_ymd_opt(2026, 12, 26).unwrap(),
            time: NaiveTime::from_hms_opt(10, 30, 0).unwrap(),
            timezone: "Europe/Berlin".to_string(),
        }
    );
}

#[tokio::test]
async fn read_only_recurrence_and_subtasks_do_not_ping_pong() {
    let mut ro_caps = apple_full_caps();
    ro_caps.recurrence_write = false;
    ro_caps.subtasks_write = false;

    let (engine, google, _apple) =
        make_setup(basic_config(SyncConfig::default()), google_caps(), ro_caps);

    google.insert_task(make_remote("~default", "g-parent", "Parent"));
    let mut child = make_remote("~default", "g-child", "Child");
    child.remote_parent_id = Some("g-parent".to_string());
    child.recurrence = Some(RecurrenceRule {
        interval: Some(2),
        daily_schedule: Some(DailySchedule {}),
        ..Default::default()
    });
    google.insert_task(child);

    let r1 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r1.created, 2);

    let r2 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r2.created, 0);
    assert_eq!(r2.updated, 0);
    assert_eq!(r2.conflicts, 0);
}

#[tokio::test]
async fn delete_policies_enforce_directionality() {
    // TwoWay propagates both directions.
    {
        let (engine, google, apple) = make_setup(
            basic_config(SyncConfig {
                delete_policy: DeletePolicy::TwoWay,
                ..Default::default()
            }),
            google_caps(),
            apple_full_caps(),
        );
        google.insert_task(make_remote("~default", "g-1", "One"));
        google.insert_task(make_remote("~default", "g-2", "Two"));
        engine.sync(default_opts()).await.unwrap();

        let apple_tasks = apple.tasks_in_list("list-apple");
        let a_one = apple_tasks
            .iter()
            .find(|t| t.title == "One")
            .unwrap()
            .remote_id
            .clone();
        let a_two = apple_tasks
            .iter()
            .find(|t| t.title == "Two")
            .unwrap()
            .remote_id
            .clone();

        google.remove_task("~default", "g-1");
        apple.remove_task("list-apple", &a_two);

        let r2 = engine.sync(default_opts()).await.unwrap();
        assert_eq!(r2.deleted, 2);
        assert!(apple.get_stored_task("list-apple", &a_one).is_none());
        assert!(google.get_stored_task("~default", "g-2").is_none());
    }

    // NoDelete blocks both directions without resurrecting.
    {
        let (engine, google, apple) = make_setup(
            basic_config(SyncConfig {
                delete_policy: DeletePolicy::NoDelete,
                ..Default::default()
            }),
            google_caps(),
            apple_full_caps(),
        );
        google.insert_task(make_remote("~default", "g-1", "One"));
        google.insert_task(make_remote("~default", "g-2", "Two"));
        engine.sync(default_opts()).await.unwrap();

        let a_two = apple
            .tasks_in_list("list-apple")
            .into_iter()
            .find(|t| t.title == "Two")
            .unwrap()
            .remote_id;

        google.remove_task("~default", "g-1");
        apple.remove_task("list-apple", &a_two);

        let r2 = engine.sync(default_opts()).await.unwrap();
        assert_eq!(r2.deleted, 0);
        assert_eq!(r2.created, 0);
        assert_eq!(apple.tasks_in_list("list-apple").len(), 1);
        assert_eq!(google.tasks_in_list("~default").len(), 1);
    }

    // GoogleToApple propagates only Google -> Apple.
    {
        let (engine, google, apple) = make_setup(
            basic_config(SyncConfig {
                delete_policy: DeletePolicy::GoogleToApple,
                ..Default::default()
            }),
            google_caps(),
            apple_full_caps(),
        );
        google.insert_task(make_remote("~default", "g-1", "One"));
        google.insert_task(make_remote("~default", "g-2", "Two"));
        engine.sync(default_opts()).await.unwrap();

        let a_two = apple
            .tasks_in_list("list-apple")
            .into_iter()
            .find(|t| t.title == "Two")
            .unwrap()
            .remote_id;

        google.remove_task("~default", "g-1");
        apple.remove_task("list-apple", &a_two);

        let r2 = engine.sync(default_opts()).await.unwrap();
        assert_eq!(r2.deleted, 1);
        assert_eq!(apple.tasks_in_list("list-apple").len(), 0);
        assert_eq!(google.tasks_in_list("~default").len(), 1);
    }

    // AppleToGoogle propagates only Apple -> Google.
    {
        let (engine, google, apple) = make_setup(
            basic_config(SyncConfig {
                delete_policy: DeletePolicy::AppleToGoogle,
                ..Default::default()
            }),
            google_caps(),
            apple_full_caps(),
        );
        google.insert_task(make_remote("~default", "g-1", "One"));
        google.insert_task(make_remote("~default", "g-2", "Two"));
        engine.sync(default_opts()).await.unwrap();

        let a_two = apple
            .tasks_in_list("list-apple")
            .into_iter()
            .find(|t| t.title == "Two")
            .unwrap()
            .remote_id;

        google.remove_task("~default", "g-1");
        apple.remove_task("list-apple", &a_two);

        let r2 = engine.sync(default_opts()).await.unwrap();
        assert_eq!(r2.deleted, 1);
        assert_eq!(apple.tasks_in_list("list-apple").len(), 1);
        assert_eq!(google.tasks_in_list("~default").len(), 0);
    }
}

#[tokio::test]
async fn mass_delete_circuit_breaker_blocks_by_count_and_ratio_and_allows_override() {
    // Count guard when group_size < 10.
    {
        let cfg = basic_config(SyncConfig {
            max_deletes_per_cycle: 2,
            max_delete_ratio: 0.9,
            ..Default::default()
        });
        let (engine, google, apple) = make_setup(cfg, google_caps(), apple_full_caps());
        for i in 1..=5 {
            google.insert_task(make_remote(
                "~default",
                &format!("g-{i}"),
                &format!("Task {i}"),
            ));
        }
        engine.sync(default_opts()).await.unwrap();

        // Delete 3 (exceeds max_deletes_per_cycle = 2), update 1, create 1.
        google.remove_task("~default", "g-1");
        google.remove_task("~default", "g-2");
        google.remove_task("~default", "g-3");
        google.mutate_task("~default", "g-4", |t| {
            t.title = "Task 4 updated".to_string()
        });
        google.insert_task(make_remote("~default", "g-new", "New task"));

        let r = engine.sync(default_opts()).await.unwrap();
        assert!(r.deletes_blocked);
        assert_eq!(r.deleted, 0);
        assert_eq!(r.created, 1);
        assert_eq!(r.updated, 1);
        assert!(!r.warnings.is_empty());
        assert_eq!(apple.tasks_in_list("list-apple").len(), 6);
        assert!(
            apple
                .tasks_in_list("list-apple")
                .iter()
                .any(|t| t.title == "Task 4 updated")
        );

        // Override executes the blocked deletes.
        let r_override = engine
            .sync(SyncOptions {
                allow_mass_delete: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!r_override.deletes_blocked);
        assert_eq!(r_override.deleted, 3);
        assert_eq!(apple.tasks_in_list("list-apple").len(), 3);
    }

    // Ratio guard when group_size >= 10 (4/10 > 0.30 blocked; 3/10 == 0.30 allowed).
    {
        let cfg = basic_config(SyncConfig {
            max_deletes_per_cycle: 20,
            max_delete_ratio: 0.30,
            ..Default::default()
        });
        let (engine, google, apple) = make_setup(cfg, google_caps(), apple_full_caps());
        for i in 1..=10 {
            google.insert_task(make_remote("~default", &format!("g-{i}"), &format!("T{i}")));
        }
        engine.sync(default_opts()).await.unwrap();

        for i in 1..=4 {
            google.remove_task("~default", &format!("g-{i}"));
        }
        let r_blocked = engine.sync(default_opts()).await.unwrap();
        assert!(r_blocked.deletes_blocked);
        assert_eq!(r_blocked.deleted, 0);
        assert_eq!(apple.tasks_in_list("list-apple").len(), 10);

        // Re-insert g-4 so only 3/10 deletions remain (exact boundary 0.30).
        google.insert_task(make_remote("~default", "g-4", "T4"));
        let r_allowed = engine.sync(default_opts()).await.unwrap();
        assert!(!r_allowed.deletes_blocked);
        assert_eq!(r_allowed.deleted, 3);
        assert_eq!(apple.tasks_in_list("list-apple").len(), 7);
    }
}

#[tokio::test]
async fn elicitation_required_disables_remaining_deletes_without_failing() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );
    google.insert_task(make_remote("~default", "g-1", "One"));
    google.insert_task(make_remote("~default", "g-2", "Two"));
    google.insert_task(make_remote("~default", "g-3", "Three"));
    engine.sync(default_opts()).await.unwrap();

    let apple_tasks = apple.tasks_in_list("list-apple");
    let a1 = apple_tasks
        .iter()
        .find(|t| t.title == "One")
        .unwrap()
        .remote_id
        .clone();
    let a2 = apple_tasks
        .iter()
        .find(|t| t.title == "Two")
        .unwrap()
        .remote_id
        .clone();

    apple.remove_task("list-apple", &a1);
    apple.remove_task("list-apple", &a2);
    google.insert_task(make_remote("~default", "g-new", "Still created"));
    apple.clear_calls();
    google.clear_calls();
    google.set_elicitation_on_delete(true);

    let report = engine.sync(default_opts()).await.unwrap();
    assert!(report.elicitation_blocked);
    assert_eq!(report.deleted, 0);
    assert_eq!(report.created, 1);
    assert!(!report.warnings.is_empty());

    // Only one delete attempt was issued before switching Google deletes off for the cycle.
    let delete_calls = google
        .take_calls()
        .into_iter()
        .filter(|c| matches!(c, ProviderCall::DeleteTask { .. }))
        .count();
    assert_eq!(delete_calls, 1);
    assert_eq!(google.tasks_in_list("~default").len(), 4);
    assert!(
        apple
            .tasks_in_list("list-apple")
            .iter()
            .any(|t| t.title == "Still created")
    );
}

#[tokio::test]
async fn initial_backfill_suppresses_alarm_deduplicates_and_respects_filters() {
    let mut cfg = basic_config(SyncConfig::default());
    cfg.groups[0].only_scheduled = true;
    cfg.groups[0].include_completed = true;
    let (engine, google, apple) = make_setup(cfg, google_caps(), apple_full_caps());

    let due_date = NaiveDate::from_ymd_opt(2026, 12, 28).unwrap();
    let due_time = NaiveTime::from_hms_opt(8, 0, 0).unwrap();

    // Matching task on both sides (case and internal whitespace differ).
    let mut g_dup = make_remote("~default", "g-dup", "  Buy   Milk ");
    g_dup.schedule = TaskSchedule::Timed {
        date: due_date,
        time: due_time,
        timezone: "UTC".to_string(),
    };
    g_dup.notes = Some("2%".to_string());
    google.insert_task(g_dup);

    let mut a_dup = make_remote("list-apple", "a-dup", "buy milk");
    a_dup.schedule = TaskSchedule::Timed {
        date: due_date,
        time: due_time,
        timezone: "UTC".to_string(),
    };
    apple.insert_task(a_dup);

    // Completed task on Google must be created on Apple with suppress_alarm = true.
    let mut g_done = make_remote("~default", "g-done", "Pay rent");
    g_done.completed = true;
    g_done.completed_at = Some(ts(1_800_000_000));
    g_done.schedule = TaskSchedule::AllDay { date: due_date };
    google.insert_task(g_done);

    // Unscheduled task is ignored because only_scheduled = true.
    google.insert_task(make_remote("~default", "g-unsched", "Someday idea"));

    let report = engine.sync(default_opts()).await.unwrap();
    assert_eq!(report.created, 1);
    assert_eq!(google.tasks_in_list("~default").len(), 3);
    assert_eq!(apple.tasks_in_list("list-apple").len(), 2);

    let apple_calls = apple.take_calls();
    assert!(apple_calls.iter().any(|c| matches!(
        c,
        ProviderCall::CreateTask {
            title,
            suppress_alarm: true,
            ..
        } if title == "Pay rent"
    )));
    assert!(
        google
            .take_calls()
            .iter()
            .any(|c| matches!(c, ProviderCall::FetchTasks { is_full: true, .. }))
    );

    // Merged notes propagated to existing Apple record without duplicating it.
    assert_eq!(
        apple
            .get_stored_task("list-apple", "a-dup")
            .unwrap()
            .notes
            .as_deref(),
        Some("2%")
    );
}

#[tokio::test]
async fn incremental_sync_uses_get_task_to_distinguish_completion_deletion_and_open() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );

    google.insert_task(make_remote("~default", "g-complete", "Complete me"));
    google.insert_task(make_remote("~default", "g-delete-flag", "Delete flag"));
    google.insert_task(make_remote("~default", "g-delete-404", "Delete 404"));
    google.insert_task(make_remote("~default", "g-still-open", "Still open"));
    engine.sync(default_opts()).await.unwrap();

    // Simulate incremental fetch returning empty list while get_task reveals each outcome.
    google.set_incremental_visible(Some(HashSet::new()));
    google.set_not_found_on_missing_get(true);
    google.mutate_task("~default", "g-complete", |t| {
        t.completed = true;
        t.completed_at = Some(ts(1_800_000_500));
    });
    google.mutate_task("~default", "g-delete-flag", |t| {
        t.deleted = true;
    });
    google.remove_task("~default", "g-delete-404");

    google.clear_calls();
    let r2 = engine.sync(default_opts()).await.unwrap();
    let calls = google.take_calls();
    assert!(calls.iter().any(|c| matches!(
        c,
        ProviderCall::FetchTasks {
            is_full: false,
            completed_since: Some(_),
            ..
        }
    )));
    assert_eq!(
        calls
            .iter()
            .filter(|c| matches!(c, ProviderCall::GetTask { .. }))
            .count(),
        4
    );

    assert_eq!(r2.completed, 1);
    assert_eq!(r2.deleted, 2);

    let apple_tasks = apple.tasks_in_list("list-apple");
    assert_eq!(apple_tasks.len(), 2);
    assert!(
        apple_tasks
            .iter()
            .find(|t| t.title == "Complete me")
            .unwrap()
            .completed
    );
    assert!(
        !apple_tasks
            .iter()
            .find(|t| t.title == "Still open")
            .unwrap()
            .completed
    );
}

#[tokio::test]
async fn subtasks_are_created_in_topological_order_with_remote_parent_id() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );

    // Give child a lexicographically smaller ID than parent.
    let mut child = make_remote("~default", "a-child", "Child step");
    child.remote_parent_id = Some("z-parent".to_string());
    google.insert_task(child);
    google.insert_task(make_remote("~default", "z-parent", "Parent project"));

    let r1 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r1.created, 2);

    let create_calls: Vec<_> = apple
        .take_calls()
        .into_iter()
        .filter_map(|c| match c {
            ProviderCall::CreateTask {
                title,
                remote_parent_id,
                remote_id,
                ..
            } => Some((title, remote_parent_id, remote_id)),
            _ => None,
        })
        .collect();
    assert_eq!(create_calls.len(), 2);
    assert_eq!(create_calls[0].0, "Parent project");
    assert_eq!(create_calls[0].1, None);
    assert_eq!(create_calls[1].0, "Child step");
    assert_eq!(
        create_calls[1].1.as_deref(),
        Some(create_calls[0].2.as_str())
    );

    // Subsequent sync produces zero churn.
    let r2 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r2.created, 0);
    assert_eq!(r2.updated, 0);
}

#[tokio::test]
async fn multi_account_google_groups_isolate_identical_list_and_task_ids() {
    let cfg = AppConfig {
        groups: vec![
            SyncGroupConfig {
                id: "personal".to_string(),
                only_scheduled: false,
                include_completed: true,
                endpoints: vec![
                    GroupEndpoint {
                        provider: ProviderKind::Google,
                        account: Some("personal".to_string()),
                        list: "~default".to_string(),
                    },
                    GroupEndpoint {
                        provider: ProviderKind::Apple,
                        account: None,
                        list: "Personal".to_string(),
                    },
                ],
            },
            SyncGroupConfig {
                id: "work".to_string(),
                only_scheduled: false,
                include_completed: true,
                endpoints: vec![
                    GroupEndpoint {
                        provider: ProviderKind::Google,
                        account: Some("work".to_string()),
                        list: "~default".to_string(),
                    },
                    GroupEndpoint {
                        provider: ProviderKind::Apple,
                        account: None,
                        list: "Work".to_string(),
                    },
                ],
            },
        ],
        ..Default::default()
    };

    let personal_google =
        MockProvider::new("google:personal", ProviderKind::Google, google_caps(), "gp");
    personal_google.add_list("~default", "My Tasks", true);
    personal_google.insert_task(make_remote("~default", "t-1", "Buy groceries"));

    let work_google = MockProvider::new("google:work", ProviderKind::Google, google_caps(), "gw");
    work_google.add_list("~default", "My Tasks", true);
    work_google.insert_task(make_remote("~default", "t-1", "Prepare Q1 roadmap"));

    let apple = MockProvider::new("apple", ProviderKind::Apple, apple_full_caps(), "a");
    apple.add_list("apple-personal", "Personal", false);
    apple.add_list("apple-work", "Work", false);

    let mut providers: HashMap<String, Arc<dyn TaskProvider>> = HashMap::new();
    providers.insert("google:personal".to_string(), Arc::new(personal_google));
    providers.insert("google:work".to_string(), Arc::new(work_google));
    providers.insert("apple".to_string(), Arc::new(apple.clone()));

    let engine = SyncEngine::new(cfg, StateStore::open_in_memory().unwrap(), providers);
    let report = engine.sync(default_opts()).await.unwrap();
    assert_eq!(report.created, 2);

    let personal_items = apple.tasks_in_list("apple-personal");
    let work_items = apple.tasks_in_list("apple-work");
    assert_eq!(personal_items.len(), 1);
    assert_eq!(personal_items[0].title, "Buy groceries");
    assert_eq!(work_items.len(), 1);
    assert_eq!(work_items[0].title, "Prepare Q1 roadmap");

    // group_filter targets a single group and rejects unknown groups.
    let single = engine
        .sync(SyncOptions {
            group_filter: Some("work".to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(single.groups.len(), 1);
    assert_eq!(single.groups[0].group_id, "work");

    let missing = engine
        .sync(SyncOptions {
            group_filter: Some("unknown".to_string()),
            ..Default::default()
        })
        .await;
    assert!(matches!(missing, Err(TaskTwineError::NotFound(_))));
}

#[tokio::test]
async fn dry_run_makes_zero_provider_or_store_mutations() {
    let google = MockProvider::new("google:default", ProviderKind::Google, google_caps(), "g");
    google.add_list("~default", "My Tasks", true);
    google.insert_task(make_remote("~default", "g-1", "Preview task"));

    // Apple container "Google Tasks" does not exist yet.
    let apple = MockProvider::new("apple", ProviderKind::Apple, apple_full_caps(), "a");

    let mut providers: HashMap<String, Arc<dyn TaskProvider>> = HashMap::new();
    providers.insert("google:default".to_string(), Arc::new(google.clone()));
    providers.insert("apple".to_string(), Arc::new(apple.clone()));

    let dir = std::env::temp_dir().join(format!("tasktwine-dry-run-{}", uuid::Uuid::new_v4()));
    let db_path = dir.join("state.sqlite3");
    let store = StateStore::open(&db_path).unwrap();
    let engine = SyncEngine::new(basic_config(SyncConfig::default()), store, providers);

    let report = engine
        .sync(SyncOptions {
            dry_run: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(report.dry_run);
    assert_eq!(report.created, 1);

    for calls in [google.take_calls(), apple.take_calls()] {
        for call in calls {
            assert!(
                matches!(
                    call,
                    ProviderCall::ListContainers
                        | ProviderCall::FetchTasks { .. }
                        | ProviderCall::GetTask { .. }
                ),
                "unexpected mutating call during dry_run: {call:?}"
            );
        }
    }

    let inspect = StateStore::open(&db_path).unwrap();
    assert!(inspect.get_group_state("default").unwrap().is_none());
    assert!(
        inspect
            .list_canonical_tasks("default", true)
            .unwrap()
            .is_empty()
    );
    assert!(
        inspect
            .list_bindings_for_group("default")
            .unwrap()
            .is_empty()
    );
    assert!(inspect.list_recent_sync_runs(10).unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn broadcast_events_and_snooze_reschedule_have_zero_ping_pong() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );
    let mut rx = engine.subscribe();

    let mut g1 = make_remote("~default", "g-1", "Take medication");
    g1.schedule = TaskSchedule::Timed {
        date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
        time: NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
        timezone: "UTC".to_string(),
    };
    google.insert_task(g1);

    engine
        .sync(SyncOptions {
            trigger: TriggerKind::Poll,
            ..Default::default()
        })
        .await
        .unwrap();

    let mut seen = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        seen.push(ev);
    }
    assert!(matches!(
        seen.first(),
        Some(SyncEvent::RunStarted {
            trigger: TriggerKind::Poll,
            group_id,
        }) if group_id == "default"
    ));
    assert!(seen.iter().any(
        |e| matches!(e, SyncEvent::TaskCreated { provider_id, .. } if provider_id == "apple")
    ));
    assert!(matches!(
        seen.last(),
        Some(SyncEvent::RunFinished {
            trigger: TriggerKind::Poll,
            group_id,
            success: true,
        }) if group_id == "default"
    ));

    // User snoozes reminder on Apple by 1 hour.
    let apple_id = apple.tasks_in_list("list-apple")[0].remote_id.clone();
    apple.mutate_task("list-apple", &apple_id, |t| {
        t.schedule = TaskSchedule::Timed {
            date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
            time: NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
            timezone: "UTC".to_string(),
        };
        t.modified_at = Some(ts(1_800_000_300));
    });

    let r2 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r2.updated, 1);
    assert_eq!(
        google.get_stored_task("~default", "g-1").unwrap().schedule,
        TaskSchedule::Timed {
            date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
            time: NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
            timezone: "UTC".to_string(),
        }
    );

    // Following cycles produce zero updates or conflicts.
    let r3 = engine.sync(default_opts()).await.unwrap();
    let r4 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r3.updated, 0);
    assert_eq!(r3.conflicts, 0);
    assert_eq!(r4.updated, 0);
    assert_eq!(r4.conflicts, 0);
}

#[tokio::test]
async fn missing_provider_instance_returns_config_error() {
    let engine = SyncEngine::new(
        basic_config(SyncConfig::default()),
        StateStore::open_in_memory().unwrap(),
        HashMap::new(),
    );
    let err = engine.sync(default_opts()).await.unwrap_err();
    assert!(matches!(err, TaskTwineError::Config(_)), "got {err:?}");
}

#[tokio::test]
async fn reopen_capability_false_emits_warning_without_calling_set_completed() {
    let mut no_reopen = apple_full_caps();
    no_reopen.reopen = false;
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        no_reopen,
    );

    let mut g1 = make_remote("~default", "g-1", "Done item");
    g1.completed = true;
    g1.completed_at = Some(ts(1_800_000_000));
    google.insert_task(g1);
    engine.sync(default_opts()).await.unwrap();

    google.mutate_task("~default", "g-1", |t| {
        t.completed = false;
        t.completed_at = None;
    });
    apple.clear_calls();

    let report = engine.sync(default_opts()).await.unwrap();
    assert_eq!(report.reopened, 0);
    assert_eq!(report.skipped, 1);
    assert!(!report.warnings.is_empty());
    assert!(!apple.take_calls().iter().any(|c| matches!(
        c,
        ProviderCall::SetCompleted {
            completed: false,
            ..
        }
    )));
}

#[tokio::test]
async fn include_completed_false_skips_unlinked_completed_but_propagates_bound_completion() {
    let mut cfg = basic_config(SyncConfig::default());
    cfg.groups[0].include_completed = false;
    let (engine, google, apple) = make_setup(cfg, google_caps(), apple_full_caps());

    google.insert_task(make_remote("~default", "g-open", "Active task"));
    let mut done = make_remote("~default", "g-old-done", "Historical completed");
    done.completed = true;
    done.completed_at = Some(ts(1_800_000_000));
    google.insert_task(done);

    let r1 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r1.created, 1);
    assert_eq!(apple.tasks_in_list("list-apple").len(), 1);
    assert_eq!(apple.tasks_in_list("list-apple")[0].title, "Active task");

    // Completing the bound task still propagates completion instead of triggering a false delete.
    google.mutate_task("~default", "g-open", |t| {
        t.completed = true;
        t.completed_at = Some(ts(1_800_000_100));
    });
    let r2 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r2.completed, 1);
    assert_eq!(r2.deleted, 0);
    assert!(apple.tasks_in_list("list-apple")[0].completed);
}

#[tokio::test]
async fn cyclic_parent_references_do_not_hang_or_drop_tasks() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );

    let mut a = make_remote("~default", "g-a", "Cycle A");
    a.remote_parent_id = Some("g-b".to_string());
    let mut b = make_remote("~default", "g-b", "Cycle B");
    b.remote_parent_id = Some("g-a".to_string());
    google.insert_task(a);
    google.insert_task(b);

    let r1 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r1.created, 2);
    let apple_r1 = apple.tasks_in_list("list-apple");
    assert_eq!(apple_r1.len(), 2);
    assert!(
        apple_r1.iter().any(|t| t.remote_parent_id.is_none()),
        "target must not contain a parent cycle: {apple_r1:?}"
    );

    apple.clear_calls();
    let r2 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r2.created, 0);
    assert_eq!(r2.updated, 0);
    assert!(
        apple
            .take_calls()
            .into_iter()
            .all(|c| !matches!(c, ProviderCall::UpdateTask { .. })),
        "cycle 2 must not push updates to break or re-create a cycle"
    );
    let apple_r2 = apple.tasks_in_list("list-apple");
    assert!(
        apple_r2.iter().any(|t| t.remote_parent_id.is_none()),
        "target must remain acyclic after cycle 2: {apple_r2:?}"
    );
}

#[tokio::test]
async fn full_backfill_does_not_collapse_duplicate_titles_on_same_provider() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );

    google.insert_task(make_remote("~default", "g-1", "Check email"));
    google.insert_task(make_remote("~default", "g-2", "Check email"));
    apple.insert_task(make_remote("list-apple", "a-1", "Check email"));

    let r1 = engine.sync(default_opts()).await.unwrap();
    // One Google task matches a-1; the second Google task creates a second Apple reminder.
    assert_eq!(r1.created, 1);
    assert_eq!(google.tasks_in_list("~default").len(), 2);
    assert_eq!(apple.tasks_in_list("list-apple").len(), 2);
}

#[tokio::test]
async fn force_full_uses_full_scope_and_records_sync_run_history() {
    let google = MockProvider::new("google:default", ProviderKind::Google, google_caps(), "g");
    google.add_list("~default", "My Tasks", true);
    google.insert_task(make_remote("~default", "g-1", "Tracked"));

    let apple = MockProvider::new("apple", ProviderKind::Apple, apple_full_caps(), "a");
    apple.add_list("list-apple", "Google Tasks", false);

    let mut providers: HashMap<String, Arc<dyn TaskProvider>> = HashMap::new();
    providers.insert("google:default".to_string(), Arc::new(google.clone()));
    providers.insert("apple".to_string(), Arc::new(apple));

    let dir = std::env::temp_dir().join(format!("tasktwine-runs-{}", uuid::Uuid::new_v4()));
    let db_path = dir.join("state.sqlite3");
    let store = StateStore::open(&db_path).unwrap();
    let engine = SyncEngine::new(basic_config(SyncConfig::default()), store, providers);

    engine.sync(default_opts()).await.unwrap();
    google.clear_calls();

    engine
        .sync(SyncOptions {
            force_full: true,
            trigger: TriggerKind::FullReconcile,
            ..Default::default()
        })
        .await
        .unwrap();

    assert!(
        google
            .take_calls()
            .iter()
            .any(|c| matches!(c, ProviderCall::FetchTasks { is_full: true, .. }))
    );

    let inspect = StateStore::open(&db_path).unwrap();
    let runs = inspect.list_recent_sync_runs(10).unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].trigger, TriggerKind::FullReconcile);
    assert!(runs[0].success);
    assert_eq!(runs[1].trigger, TriggerKind::Manual);
    assert_eq!(runs[1].created, 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn delete_vs_edit_conflict_preserves_edit_when_delete_has_no_timestamp() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );

    google.insert_task(make_remote("~default", "g-1", "Original"));
    engine.sync(default_opts()).await.unwrap();
    let apple_id = apple.tasks_in_list("list-apple")[0].remote_id.clone();

    google.remove_task("~default", "g-1");
    apple.mutate_task("list-apple", &apple_id, |t| {
        t.title = "Edited before sync".to_string();
        t.modified_at = Some(ts(1_800_000_500));
    });

    let r2 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r2.conflicts, 1);
    assert_eq!(r2.deleted, 0);
    assert_eq!(r2.created, 1);
    assert_eq!(google.tasks_in_list("~default").len(), 1);
    assert_eq!(
        google.tasks_in_list("~default")[0].title,
        "Edited before sync"
    );
}

#[tokio::test]
async fn field_update_with_blocked_reopen_does_not_revert_canonical_completion() {
    let mut no_reopen = apple_full_caps();
    no_reopen.reopen = false;
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        no_reopen,
    );

    let mut g1 = make_remote("~default", "g-1", "Original");
    g1.completed = true;
    g1.completed_at = Some(ts(1_800_000_000));
    google.insert_task(g1);
    engine.sync(default_opts()).await.unwrap();

    google.mutate_task("~default", "g-1", |t| {
        t.title = "Updated and reopened".to_string();
        t.completed = false;
        t.completed_at = None;
        t.modified_at = Some(ts(1_800_000_100));
    });

    let r1 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r1.updated, 1);
    assert_eq!(r1.reopened, 0);
    assert_eq!(r1.skipped, 1);

    apple.clear_calls();
    let r2 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r2.updated, 0);
    assert_eq!(r2.skipped, 1);
    assert!(
        !google.get_stored_task("~default", "g-1").unwrap().completed,
        "source task completion must not revert on cycle 2"
    );
    assert_eq!(
        apple.tasks_in_list("list-apple")[0].title,
        "Updated and reopened"
    );
    assert!(apple.take_calls().into_iter().all(|c| !matches!(
        c,
        ProviderCall::UpdateTask { .. } | ProviderCall::SetCompleted { .. }
    )));
}

#[tokio::test]
async fn partial_failure_after_update_task_does_not_revert_completion() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );

    google.insert_task(make_remote("~default", "g-1", "Original"));
    engine.sync(default_opts()).await.unwrap();

    google.mutate_task("~default", "g-1", |t| {
        t.title = "Renamed and done".to_string();
        t.completed = true;
        t.completed_at = Some(ts(1_800_000_200));
        t.modified_at = Some(ts(1_800_000_200));
    });
    apple.set_fail_set_completed(true);
    assert!(engine.sync(default_opts()).await.is_err());

    apple.set_fail_set_completed(false);
    apple.clear_calls();
    let r2 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r2.updated, 0);
    assert_eq!(r2.completed, 1);
    assert!(
        google.get_stored_task("~default", "g-1").unwrap().completed,
        "source completion must survive partial write failure"
    );
    let apple_task = &apple.tasks_in_list("list-apple")[0];
    assert_eq!(apple_task.title, "Renamed and done");
    assert!(apple_task.completed);
    let apple_calls = apple.take_calls();
    assert!(
        apple_calls
            .iter()
            .all(|c| !matches!(c, ProviderCall::UpdateTask { .. }))
    );
    assert!(apple_calls.iter().any(|c| matches!(
        c,
        ProviderCall::SetCompleted {
            completed: true,
            ..
        }
    )));
}

#[tokio::test]
async fn delete_vs_edit_blocked_by_delete_policy_converges_without_loop() {
    for delete_policy in [DeletePolicy::NoDelete, DeletePolicy::AppleToGoogle] {
        let cfg = basic_config(SyncConfig {
            conflict_policy: ConflictPolicy::GoogleWins,
            delete_policy,
            ..Default::default()
        });
        let (engine, google, apple) = make_setup(cfg, google_caps(), apple_full_caps());

        google.insert_task(make_remote("~default", "g-1", "Original"));
        engine.sync(default_opts()).await.unwrap();
        let apple_id = apple.tasks_in_list("list-apple")[0].remote_id.clone();

        google.remove_task("~default", "g-1");
        apple.mutate_task("list-apple", &apple_id, |t| {
            t.title = "Kept live edit".to_string();
            t.modified_at = Some(ts(1_800_000_300));
        });

        let r1 = engine.sync(default_opts()).await.unwrap();
        assert_eq!(r1.conflicts, 1, "policy={delete_policy:?}");
        assert_eq!(r1.deleted, 0, "policy={delete_policy:?}");
        assert_eq!(r1.created, 1, "policy={delete_policy:?}");
        assert!(!r1.warnings.is_empty(), "policy={delete_policy:?}");
        assert_eq!(google.tasks_in_list("~default").len(), 1);
        assert_eq!(google.tasks_in_list("~default")[0].title, "Kept live edit");

        let r2 = engine.sync(default_opts()).await.unwrap();
        assert_eq!(r2.conflicts, 0, "policy={delete_policy:?}");
        assert_eq!(r2.created, 0, "policy={delete_policy:?}");
        assert_eq!(r2.updated, 0, "policy={delete_policy:?}");
        assert_eq!(r2.deleted, 0, "policy={delete_policy:?}");
    }
}

#[tokio::test]
async fn dropped_remote_parent_id_on_write_does_not_wipe_source_parent() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );
    apple.set_drop_parent_on_write(true);

    google.insert_task(make_remote("~default", "g-parent", "Parent"));
    let mut child = make_remote("~default", "g-child", "Child");
    child.remote_parent_id = Some("g-parent".to_string());
    google.insert_task(child);

    let r1 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r1.created, 2);

    let r2 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r2.conflicts, 0);
    assert_eq!(
        google
            .get_stored_task("~default", "g-child")
            .unwrap()
            .remote_parent_id
            .as_deref(),
        Some("g-parent"),
        "source parent_id must remain intact when target drops parent on write"
    );
}

#[tokio::test]
async fn changed_list_id_detaches_stale_binding_without_duplicates() {
    // Subcase A: replacement list is empty; task is recreated without duplicating canonical state.
    {
        let google = MockProvider::new("google:default", ProviderKind::Google, google_caps(), "g");
        google.add_list("~default", "My Tasks", true);
        google.insert_task(make_remote("~default", "g-1", "Migrate me"));

        let apple = MockProvider::new("apple", ProviderKind::Apple, apple_full_caps(), "a");
        apple.add_list("list-apple-v1", "Google Tasks", false);

        let mut providers: HashMap<String, Arc<dyn TaskProvider>> = HashMap::new();
        providers.insert("google:default".to_string(), Arc::new(google));
        providers.insert("apple".to_string(), Arc::new(apple.clone()));

        let dir = std::env::temp_dir().join(format!("tasktwine-list-a-{}", uuid::Uuid::new_v4()));
        let db_path = dir.join("state.sqlite3");
        let store = StateStore::open(&db_path).unwrap();
        let engine = SyncEngine::new(basic_config(SyncConfig::default()), store, providers);

        engine.sync(default_opts()).await.unwrap();
        apple.replace_list("list-apple-v1", "list-apple-v2", "Google Tasks", false);

        let r2 = engine.sync(default_opts()).await.unwrap();
        assert_eq!(r2.created, 1);
        assert!(r2.warnings.iter().any(|w| w.contains("list changed")));
        assert_eq!(apple.tasks_in_list("list-apple-v2").len(), 1);

        let inspect = StateStore::open(&db_path).unwrap();
        assert_eq!(
            inspect
                .list_canonical_tasks("default", false)
                .unwrap()
                .len(),
            1
        );
        let bindings = inspect.list_bindings_for_group("default").unwrap();
        assert_eq!(bindings.len(), 2);
        let apple_binding = bindings.iter().find(|b| b.provider_id == "apple").unwrap();
        assert_eq!(apple_binding.list_id, "list-apple-v2");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // Subcase B: replacement list already contains a matching copy; task rebinds cleanly.
    {
        let google = MockProvider::new("google:default", ProviderKind::Google, google_caps(), "g");
        google.add_list("~default", "My Tasks", true);
        google.insert_task(make_remote("~default", "g-1", "Existing copy"));

        let apple = MockProvider::new("apple", ProviderKind::Apple, apple_full_caps(), "a");
        apple.add_list("list-apple-v1", "Google Tasks", false);

        let mut providers: HashMap<String, Arc<dyn TaskProvider>> = HashMap::new();
        providers.insert("google:default".to_string(), Arc::new(google.clone()));
        providers.insert("apple".to_string(), Arc::new(apple.clone()));

        let dir = std::env::temp_dir().join(format!("tasktwine-list-b-{}", uuid::Uuid::new_v4()));
        let db_path = dir.join("state.sqlite3");
        let store = StateStore::open(&db_path).unwrap();
        let engine = SyncEngine::new(basic_config(SyncConfig::default()), store, providers);

        engine.sync(default_opts()).await.unwrap();
        apple.replace_list("list-apple-v1", "list-apple-v2", "Google Tasks", false);
        apple.insert_task(make_remote("list-apple-v2", "a-copy", "Existing copy"));

        let r2 = engine.sync(default_opts()).await.unwrap();
        assert_eq!(r2.created, 0);
        assert!(r2.warnings.iter().any(|w| w.contains("list changed")));
        assert_eq!(google.tasks_in_list("~default").len(), 1);
        assert_eq!(apple.tasks_in_list("list-apple-v2").len(), 1);

        let inspect = StateStore::open(&db_path).unwrap();
        assert_eq!(
            inspect
                .list_canonical_tasks("default", false)
                .unwrap()
                .len(),
            1
        );
        let bindings = inspect.list_bindings_for_group("default").unwrap();
        assert_eq!(bindings.len(), 2);
        let apple_binding = bindings.iter().find(|b| b.provider_id == "apple").unwrap();
        assert_eq!(apple_binding.list_id, "list-apple-v2");
        assert_eq!(apple_binding.remote_task_id, "a-copy");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn same_provider_apple_to_apple_bidirectional_sync() {
    let cfg = AppConfig {
        groups: vec![SyncGroupConfig {
            id: "apple-mirror".to_string(),
            only_scheduled: false,
            include_completed: true,
            endpoints: vec![
                GroupEndpoint {
                    provider: ProviderKind::Apple,
                    account: None,
                    list: "List A".to_string(),
                },
                GroupEndpoint {
                    provider: ProviderKind::Apple,
                    account: None,
                    list: "List B".to_string(),
                },
            ],
        }],
        ..Default::default()
    };

    let apple = MockProvider::new("apple", ProviderKind::Apple, apple_full_caps(), "a");
    apple.add_list("list-a", "List A", false);
    apple.add_list("list-b", "List B", false);
    apple.insert_task(make_remote("list-a", "a-init", "From A"));
    apple.insert_task(make_remote("list-b", "b-init", "From B"));

    let mut providers: HashMap<String, Arc<dyn TaskProvider>> = HashMap::new();
    providers.insert("apple".to_string(), Arc::new(apple.clone()));

    let dir = std::env::temp_dir().join(format!("tasktwine-same-prov-{}", uuid::Uuid::new_v4()));
    let db_path = dir.join("state.sqlite3");
    let store = StateStore::open(&db_path).unwrap();
    let engine = SyncEngine::new(cfg, store, providers);

    // Initial sync creates mirrors on both lists of the same provider instance.
    let r1 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r1.created, 2);
    assert_eq!(apple.tasks_in_list("list-a").len(), 2);
    assert_eq!(apple.tasks_in_list("list-b").len(), 2);

    let b_copy_of_a = apple
        .tasks_in_list("list-b")
        .into_iter()
        .find(|t| t.title == "From A")
        .unwrap()
        .remote_id;
    let a_copy_of_b = apple
        .tasks_in_list("list-a")
        .into_iter()
        .find(|t| t.title == "From B")
        .unwrap()
        .remote_id;

    // Update title on List A and complete the other task on List B.
    apple.mutate_task("list-a", "a-init", |t| {
        t.title = "From A updated".to_string();
        t.modified_at = Some(ts(1_800_000_100));
    });
    apple.mutate_task("list-b", "b-init", |t| {
        t.completed = true;
        t.completed_at = Some(ts(1_800_000_110));
        t.modified_at = Some(ts(1_800_000_110));
    });

    let r2 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r2.updated, 1);
    assert_eq!(r2.completed, 1);
    assert_eq!(
        apple.get_stored_task("list-b", &b_copy_of_a).unwrap().title,
        "From A updated"
    );
    assert!(
        apple
            .get_stored_task("list-a", &a_copy_of_b)
            .unwrap()
            .completed
    );

    // Delete task from List B and verify removal on List A only.
    apple.remove_task("list-b", &b_copy_of_a);
    let r3 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r3.deleted, 1);
    assert!(apple.get_stored_task("list-a", "a-init").is_none());
    assert_eq!(apple.tasks_in_list("list-a").len(), 1);
    assert_eq!(apple.tasks_in_list("list-b").len(), 1);

    // Verify bindings retain both list_ids for the remaining canonical task.
    let inspect = StateStore::open(&db_path).unwrap();
    let active = inspect.list_canonical_tasks("apple-mirror", false).unwrap();
    assert_eq!(active.len(), 1);
    let bindings = inspect.get_bindings_for_canonical(&active[0].id).unwrap();
    assert_eq!(bindings.len(), 2);
    assert_eq!(bindings[0].provider_id, "apple");
    assert_eq!(bindings[1].provider_id, "apple");
    assert_ne!(bindings[0].list_id, bindings[1].list_id);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn moving_list_to_new_group_after_delete_group_avoids_unique_conflict() {
    let google = MockProvider::new("google:a", ProviderKind::Google, google_caps(), "g");
    google.add_list("L1", "Work", false);
    google.insert_task(make_remote("L1", "g-1", "Shared task"));

    let apple = MockProvider::new("apple", ProviderKind::Apple, apple_full_caps(), "a");
    apple.add_list("A", "List A", false);
    apple.add_list("B", "List B", false);

    let mut providers: HashMap<String, Arc<dyn TaskProvider>> = HashMap::new();
    providers.insert("google:a".to_string(), Arc::new(google.clone()));
    providers.insert("apple".to_string(), Arc::new(apple.clone()));

    let dir = std::env::temp_dir().join(format!("tasktwine-move-group-{}", uuid::Uuid::new_v4()));
    let db_path = dir.join("state.sqlite3");

    let cfg_g1 = AppConfig {
        groups: vec![SyncGroupConfig {
            id: "g1".to_string(),
            only_scheduled: false,
            include_completed: true,
            endpoints: vec![
                GroupEndpoint {
                    provider: ProviderKind::Google,
                    account: Some("a".to_string()),
                    list: "L1".to_string(),
                },
                GroupEndpoint {
                    provider: ProviderKind::Apple,
                    account: None,
                    list: "A".to_string(),
                },
            ],
        }],
        ..Default::default()
    };
    let engine_g1 = SyncEngine::new(
        cfg_g1,
        StateStore::open(&db_path).unwrap(),
        providers.clone(),
    );
    let r1 = engine_g1.sync(default_opts()).await.unwrap();
    assert_eq!(r1.created, 1);
    drop(engine_g1);

    let store = StateStore::open(&db_path).unwrap();
    assert!(store.delete_group("g1").unwrap());
    drop(store);

    google.clear_calls();
    apple.clear_calls();

    let cfg_g2 = AppConfig {
        groups: vec![SyncGroupConfig {
            id: "g2".to_string(),
            only_scheduled: false,
            include_completed: true,
            endpoints: vec![
                GroupEndpoint {
                    provider: ProviderKind::Google,
                    account: Some("a".to_string()),
                    list: "L1".to_string(),
                },
                GroupEndpoint {
                    provider: ProviderKind::Apple,
                    account: None,
                    list: "B".to_string(),
                },
            ],
        }],
        ..Default::default()
    };
    let engine_g2 = SyncEngine::new(cfg_g2, StateStore::open(&db_path).unwrap(), providers);
    let r2 = engine_g2.sync(default_opts()).await.unwrap();
    assert_eq!(r2.created, 1);
    assert_eq!(r2.deleted, 0);
    assert!(
        google
            .take_calls()
            .into_iter()
            .all(|c| !matches!(c, ProviderCall::DeleteTask { .. }))
    );
    assert!(
        apple
            .take_calls()
            .into_iter()
            .all(|c| !matches!(c, ProviderCall::DeleteTask { .. }))
    );
    assert_eq!(google.tasks_in_list("L1").len(), 1);
    assert_eq!(apple.tasks_in_list("A").len(), 1);
    assert_eq!(apple.tasks_in_list("B").len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn adding_third_endpoint_deduplicates_against_existing_canonical_tasks() {
    let google = MockProvider::new("google:a", ProviderKind::Google, google_caps(), "g");
    google.add_list("L1", "Primary", false);
    google.insert_task(make_remote("L1", "g-milk", "Buy milk"));

    let apple = MockProvider::new("apple", ProviderKind::Apple, apple_full_caps(), "a");
    apple.add_list("A", "List A", false);
    apple.add_list("B", "List B", false);

    let mut providers: HashMap<String, Arc<dyn TaskProvider>> = HashMap::new();
    providers.insert("google:a".to_string(), Arc::new(google.clone()));
    providers.insert("apple".to_string(), Arc::new(apple.clone()));

    let dir = std::env::temp_dir().join(format!("tasktwine-third-ep-{}", uuid::Uuid::new_v4()));
    let db_path = dir.join("state.sqlite3");

    let cfg_2ep = AppConfig {
        groups: vec![SyncGroupConfig {
            id: "g".to_string(),
            only_scheduled: false,
            include_completed: true,
            endpoints: vec![
                GroupEndpoint {
                    provider: ProviderKind::Google,
                    account: Some("a".to_string()),
                    list: "L1".to_string(),
                },
                GroupEndpoint {
                    provider: ProviderKind::Apple,
                    account: None,
                    list: "A".to_string(),
                },
            ],
        }],
        ..Default::default()
    };
    let engine_2ep = SyncEngine::new(
        cfg_2ep,
        StateStore::open(&db_path).unwrap(),
        providers.clone(),
    );
    let r1 = engine_2ep.sync(default_opts()).await.unwrap();
    assert_eq!(r1.created, 1);
    drop(engine_2ep);

    let store = StateStore::open(&db_path).unwrap();
    let existing_milk_id = store
        .list_canonical_tasks("g", false)
        .unwrap()
        .into_iter()
        .find(|t| t.title == "Buy milk")
        .unwrap()
        .id;
    assert!(store.reset_group_full_sync("g").unwrap());
    drop(store);

    apple.insert_task(make_remote("B", "b-milk", "Buy milk"));
    apple.insert_task(make_remote("B", "b-dog", "Walk dog"));

    let cfg_3ep = AppConfig {
        groups: vec![SyncGroupConfig {
            id: "g".to_string(),
            only_scheduled: false,
            include_completed: true,
            endpoints: vec![
                GroupEndpoint {
                    provider: ProviderKind::Google,
                    account: Some("a".to_string()),
                    list: "L1".to_string(),
                },
                GroupEndpoint {
                    provider: ProviderKind::Apple,
                    account: None,
                    list: "A".to_string(),
                },
                GroupEndpoint {
                    provider: ProviderKind::Apple,
                    account: None,
                    list: "B".to_string(),
                },
            ],
        }],
        ..Default::default()
    };
    let engine_3ep = SyncEngine::new(cfg_3ep, StateStore::open(&db_path).unwrap(), providers);
    let r2 = engine_3ep.sync(default_opts()).await.unwrap();
    // Only "Walk dog" is created on L1 and A; "Buy milk" deduplicates cleanly onto existing canonical task.
    assert_eq!(r2.created, 2);
    assert_eq!(google.tasks_in_list("L1").len(), 2);
    assert_eq!(apple.tasks_in_list("A").len(), 2);
    assert_eq!(apple.tasks_in_list("B").len(), 2);

    let inspect = StateStore::open(&db_path).unwrap();
    let active = inspect.list_canonical_tasks("g", false).unwrap();
    assert_eq!(active.len(), 2);
    let milk_bindings = inspect
        .get_bindings_for_canonical(&existing_milk_id)
        .unwrap();
    assert_eq!(milk_bindings.len(), 3);
    assert!(
        milk_bindings
            .iter()
            .any(|b| b.provider_id == "apple" && b.list_id == "B" && b.remote_task_id == "b-milk")
    );

    // Subsequent sync is a clean no-op.
    let r3 = engine_3ep.sync(default_opts()).await.unwrap();
    assert_eq!(r3.created, 0);
    assert_eq!(r3.updated, 0);
    assert_eq!(r3.deleted, 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dry_run_skips_missing_previously_bound_container_by_title() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );
    google.insert_task(make_remote("~default", "g-1", "Tracked task"));
    let r1 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r1.created, 1);

    // Rename Apple list so config reference by title ("Google Tasks") no longer resolves,
    // leaving stored binding ("apple", "list-apple") absent from active_ep_keys.
    apple.replace_list("list-apple", "list-apple", "Renamed Tasks", false);

    let mut rx = engine.subscribe();
    let r2 = engine
        .sync(SyncOptions {
            dry_run: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(r2.created, 0);
    assert!(r2.warnings.iter().any(|w| w.contains("does not exist yet")));

    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    assert!(
        events
            .iter()
            .all(|ev| !matches!(ev, SyncEvent::TaskCreated { .. })),
        "unexpected TaskCreated event for missing container: {events:?}"
    );
}

#[tokio::test]
async fn incremental_sync_skips_get_task_for_unchanged_completed_tasks() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );

    for idx in 1..=5 {
        let mut t = make_remote("~default", &format!("g-done-{idx}"), &format!("Done {idx}"));
        t.completed = true;
        t.completed_at = Some(ts(1_800_000_000 + idx));
        google.insert_task(t);
    }
    google.insert_task(make_remote("~default", "g-open", "Open task"));

    let r1 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r1.created, 6);

    let mut visible = HashSet::new();
    visible.insert(("~default".to_string(), "g-open".to_string()));
    google.set_incremental_visible(Some(visible));
    google.clear_calls();

    let r2 = engine.sync(default_opts()).await.unwrap();
    let get_task_calls = google
        .take_calls()
        .into_iter()
        .filter(|c| matches!(c, ProviderCall::GetTask { .. }))
        .count();

    assert_eq!(get_task_calls, 0);
    assert_eq!(r2.created, 0);
    assert_eq!(r2.updated, 0);
    assert_eq!(r2.deleted, 0);
    assert_eq!(google.tasks_in_list("~default").len(), 6);
    assert_eq!(apple.tasks_in_list("list-apple").len(), 6);
}

#[tokio::test]
async fn incremental_sync_fetches_completed_task_on_demand_when_other_endpoint_reopens_or_deletes()
{
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );

    for idx in 1..=4 {
        let mut t = make_remote("~default", &format!("g-done-{idx}"), &format!("Done {idx}"));
        t.completed = true;
        t.completed_at = Some(ts(1_800_000_100 + idx));
        google.insert_task(t);
    }

    let r1 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r1.created, 4);

    let apple_tasks = apple.tasks_in_list("list-apple");
    let a1 = apple_tasks
        .iter()
        .find(|t| t.title == "Done 1")
        .unwrap()
        .remote_id
        .clone();
    let a2 = apple_tasks
        .iter()
        .find(|t| t.title == "Done 2")
        .unwrap()
        .remote_id
        .clone();
    let a4 = apple_tasks
        .iter()
        .find(|t| t.title == "Done 4")
        .unwrap()
        .remote_id
        .clone();

    // Reopen task 1, tombstone task 2, leave task 3 unchanged, and physically remove task 4.
    apple.mutate_task("list-apple", &a1, |t| {
        t.completed = false;
        t.completed_at = None;
    });
    apple.mutate_task("list-apple", &a2, |t| {
        t.deleted = true;
    });
    apple.remove_task("list-apple", &a4);

    google.set_incremental_visible(Some(HashSet::new()));
    google.set_not_found_on_missing_get(true);
    google.clear_calls();
    apple.clear_calls();

    let r2 = engine.sync(default_opts()).await.unwrap();
    let google_get_ids: Vec<String> = google
        .take_calls()
        .into_iter()
        .filter_map(|c| match c {
            ProviderCall::GetTask { task_id, .. } => Some(task_id),
            _ => None,
        })
        .collect();
    let apple_get_count = apple
        .take_calls()
        .into_iter()
        .filter(|c| matches!(c, ProviderCall::GetTask { .. }))
        .count();

    assert_eq!(
        google_get_ids.len(),
        2,
        "unexpected Google GetTask calls: {google_get_ids:?}"
    );
    assert!(google_get_ids.contains(&"g-done-1".to_string()));
    assert!(google_get_ids.contains(&"g-done-2".to_string()));
    assert!(!google_get_ids.contains(&"g-done-3".to_string()));
    assert!(!google_get_ids.contains(&"g-done-4".to_string()));
    assert_eq!(apple_get_count, 0);
    assert_eq!(r2.reopened, 1);
    assert_eq!(r2.deleted, 1);

    let g_tasks = google.tasks_in_list("~default");
    assert_eq!(g_tasks.len(), 3);
    assert!(
        !g_tasks
            .iter()
            .find(|t| t.remote_id == "g-done-1")
            .unwrap()
            .completed
    );
    assert!(
        g_tasks
            .iter()
            .find(|t| t.remote_id == "g-done-3")
            .unwrap()
            .completed
    );
    assert!(
        g_tasks
            .iter()
            .find(|t| t.remote_id == "g-done-4")
            .unwrap()
            .completed
    );

    // Full sync catches the physically removed completed task.
    let r3 = engine
        .sync(SyncOptions {
            force_full: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(r3.deleted, 1);

    let g_final = google.tasks_in_list("~default");
    assert_eq!(g_final.len(), 2);
    assert!(
        !g_final
            .iter()
            .find(|t| t.remote_id == "g-done-1")
            .unwrap()
            .completed
    );
    assert!(
        g_final
            .iter()
            .find(|t| t.remote_id == "g-done-3")
            .unwrap()
            .completed
    );
    let a_final = apple.tasks_in_list("list-apple");
    assert_eq!(a_final.len(), 2);
    assert!(
        a_final
            .iter()
            .find(|t| t.title == "Done 3")
            .unwrap()
            .completed
    );
}

#[tokio::test]
async fn completed_task_created_on_provider_that_creates_open_calls_set_completed_and_converges() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );
    google.set_create_ignores_completed(true);

    let timed_schedule = TaskSchedule::Timed {
        date: NaiveDate::from_ymd_opt(2026, 12, 28).unwrap(),
        time: NaiveTime::from_hms_opt(10, 30, 0).unwrap(),
        timezone: "Europe/Moscow".to_string(),
    };
    let all_day_schedule = TaskSchedule::AllDay {
        date: NaiveDate::from_ymd_opt(2026, 12, 29).unwrap(),
    };

    let mut open_timed = make_remote("list-apple", "a-open-timed", "Open timed");
    open_timed.schedule = timed_schedule.clone();
    apple.insert_task(open_timed);

    let mut open_all_day = make_remote("list-apple", "a-open-allday", "Open all day");
    open_all_day.schedule = all_day_schedule.clone();
    apple.insert_task(open_all_day);

    apple.insert_task(make_remote(
        "list-apple",
        "a-open-unsched",
        "Open unscheduled",
    ));

    let mut done_timed = make_remote("list-apple", "a-done-timed", "Done timed");
    done_timed.schedule = timed_schedule.clone();
    done_timed.completed = true;
    done_timed.completed_at = Some(ts(1_800_000_100));
    apple.insert_task(done_timed);

    let mut done_unsched = make_remote("list-apple", "a-done-unsched", "Done unscheduled");
    done_unsched.completed = true;
    done_unsched.completed_at = Some(ts(1_800_000_101));
    apple.insert_task(done_unsched);

    let r1 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r1.created, 5);
    assert_eq!(r1.completed, 0);

    let g_tasks = google.tasks_in_list("~default");
    assert_eq!(g_tasks.len(), 5);
    assert_eq!(g_tasks.iter().filter(|t| t.completed).count(), 2);
    assert_eq!(g_tasks.iter().filter(|t| !t.completed).count(), 3);

    let find_g = |title: &str| {
        g_tasks
            .iter()
            .find(|t| t.title == title)
            .unwrap_or_else(|| panic!("missing Google task '{title}'"))
    };
    assert_eq!(find_g("Open timed").schedule, timed_schedule);
    assert_eq!(find_g("Open all day").schedule, all_day_schedule);
    assert_eq!(
        find_g("Open unscheduled").schedule,
        TaskSchedule::Unscheduled
    );
    assert!(find_g("Done timed").completed);
    assert_eq!(find_g("Done timed").schedule, timed_schedule);
    assert!(find_g("Done unscheduled").completed);
    assert_eq!(
        find_g("Done unscheduled").schedule,
        TaskSchedule::Unscheduled
    );

    let expected_completed_ids: HashSet<String> = g_tasks
        .iter()
        .filter(|t| t.completed)
        .map(|t| t.remote_id.clone())
        .collect();
    let set_completed_ids: HashSet<String> = google
        .take_calls()
        .into_iter()
        .filter_map(|c| match c {
            ProviderCall::SetCompleted {
                remote_task_id,
                completed: true,
                ..
            } => Some(remote_task_id),
            _ => None,
        })
        .collect();
    assert_eq!(set_completed_ids, expected_completed_ids);

    let r2 = engine.sync(default_opts()).await.unwrap();
    let r3 = engine
        .sync(SyncOptions {
            force_full: true,
            ..Default::default()
        })
        .await
        .unwrap();
    for report in [r2, r3] {
        assert_eq!(report.created, 0);
        assert_eq!(report.updated, 0);
        assert_eq!(report.completed, 0);
        assert_eq!(report.reopened, 0);
        assert_eq!(report.deleted, 0);
        assert_eq!(report.conflicts, 0);
    }
    assert!(
        apple
            .get_stored_task("list-apple", "a-done-timed")
            .unwrap()
            .completed
    );
    assert!(
        apple
            .get_stored_task("list-apple", "a-done-unsched")
            .unwrap()
            .completed
    );
}

#[tokio::test]
async fn partial_failure_of_set_completed_after_create_recovers_without_duplicate_or_reopen() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );
    google.set_create_ignores_completed(true);
    google.set_fail_set_completed(true);

    let mut done = make_remote("list-apple", "a-done", "Completed reminder");
    done.completed = true;
    done.completed_at = Some(ts(1_800_000_200));
    apple.insert_task(done);

    assert!(engine.sync(default_opts()).await.is_err());

    google.set_fail_set_completed(false);
    google.clear_calls();

    let r2 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r2.created, 0);
    assert_eq!(r2.updated, 0);
    assert_eq!(r2.completed, 1);
    assert_eq!(r2.reopened, 0);

    let g_calls = google.take_calls();
    assert!(
        g_calls
            .iter()
            .all(|c| !matches!(c, ProviderCall::CreateTask { .. })),
        "recovery must not duplicate task: {g_calls:?}"
    );
    assert_eq!(
        g_calls
            .iter()
            .filter(|c| matches!(
                c,
                ProviderCall::SetCompleted {
                    completed: true,
                    ..
                }
            ))
            .count(),
        1
    );

    let g_tasks = google.tasks_in_list("~default");
    assert_eq!(g_tasks.len(), 1);
    assert!(g_tasks[0].completed);
    let a_tasks = apple.tasks_in_list("list-apple");
    assert_eq!(a_tasks.len(), 1);
    assert!(a_tasks[0].completed);

    let r3 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r3.created, 0);
    assert_eq!(r3.updated, 0);
    assert_eq!(r3.completed, 0);
    assert_eq!(r3.reopened, 0);
    assert_eq!(r3.deleted, 0);
    assert_eq!(r3.conflicts, 0);
}

struct TempStateDb(std::path::PathBuf);

impl TempStateDb {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "tasktwine-sync-rec-{}.sqlite3",
            uuid::Uuid::new_v4()
        ));
        Self(path)
    }
}

impl Drop for TempStateDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(format!("{}-wal", self.0.display()));
        let _ = std::fs::remove_file(format!("{}-shm", self.0.display()));
    }
}

fn make_setup_with_db(
    db_path: &std::path::Path,
    config: AppConfig,
    google_caps: ProviderCapabilities,
    apple_caps: ProviderCapabilities,
) -> (SyncEngine, MockProvider, MockProvider) {
    let google = MockProvider::new("google:default", ProviderKind::Google, google_caps, "g");
    google.add_list("~default", "My Tasks", true);
    let apple = MockProvider::new("apple", ProviderKind::Apple, apple_caps, "a");
    apple.add_list("list-apple", "Google Tasks", false);

    let mut providers: HashMap<String, Arc<dyn TaskProvider>> = HashMap::new();
    providers.insert("google:default".to_string(), Arc::new(google.clone()));
    providers.insert("apple".to_string(), Arc::new(apple.clone()));

    let store = StateStore::open(db_path).unwrap();
    let engine = SyncEngine::new(config, store, providers);
    (engine, google, apple)
}

#[tokio::test]
async fn apple_recurring_reminder_creates_recurring_google_task() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );

    let rule = RecurrenceRule {
        interval: Some(1),
        end_date: NaiveDate::from_ymd_opt(2027, 1, 11),
        daily_schedule: Some(DailySchedule {}),
        ..Default::default()
    };
    let mut rem = make_remote("list-apple", "a-report", "Доклад");
    rem.schedule = TaskSchedule::Timed {
        date: NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
        time: NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
        timezone: "Europe/Moscow".to_string(),
    };
    rem.recurrence = Some(rule.clone());
    apple.insert_task(rem);

    let r1 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r1.created, 1);

    let g_tasks = google.tasks_in_list("~default");
    assert_eq!(g_tasks.len(), 1);
    assert_eq!(g_tasks[0].title, "Доклад");
    assert_eq!(g_tasks[0].recurrence, Some(rule));

    let r2 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r2.created, 0);
    assert_eq!(r2.updated, 0);
}

#[tokio::test]
async fn existing_non_recurring_google_task_upgrades_and_updates_binding_remote_id() {
    let db = TempStateDb::new();
    let (engine, google, apple) = make_setup_with_db(
        &db.0,
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );
    google.set_replace_on_recurrence_mode_change(true);

    let schedule = TaskSchedule::Timed {
        date: NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
        time: NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
        timezone: "Europe/Moscow".to_string(),
    };
    let mut g_plain = make_remote("~default", "g-old", "Доклад");
    g_plain.schedule = schedule.clone();
    g_plain.modified_at = Some(ts(1_800_000_000));
    google.insert_task(g_plain);

    let mut a_plain = make_remote("list-apple", "a-1", "Доклад");
    a_plain.schedule = schedule;
    a_plain.modified_at = Some(ts(1_800_000_000));
    apple.insert_task(a_plain);

    let r1 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r1.created, 0);
    assert_eq!(r1.updated, 0);

    let rule = RecurrenceRule {
        interval: Some(1),
        end_date: NaiveDate::from_ymd_opt(2027, 1, 11),
        daily_schedule: Some(DailySchedule {}),
        ..Default::default()
    };
    apple.mutate_task("list-apple", "a-1", |t| {
        t.recurrence = Some(rule.clone());
        t.modified_at = Some(ts(1_800_000_100));
    });

    let r2 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r2.updated, 1);

    assert!(google.get_stored_task("~default", "g-old").is_none());
    let g_tasks = google.tasks_in_list("~default");
    assert_eq!(g_tasks.len(), 1);
    assert_ne!(g_tasks[0].remote_id, "g-old");
    assert_eq!(g_tasks[0].recurrence, Some(rule));

    let store = StateStore::open_read_only(&db.0).unwrap();
    let bindings = store.list_bindings_for_group("default").unwrap();
    let g_binding = bindings
        .iter()
        .find(|b| b.provider_id == "google:default")
        .unwrap();
    assert_eq!(g_binding.remote_task_id, g_tasks[0].remote_id);

    let r3 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r3.created, 0);
    assert_eq!(r3.updated, 0);
    assert_eq!(r3.deleted, 0);
}

#[tokio::test]
async fn google_recurring_task_syncs_edits_and_removal_bidirectionally_with_apple() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );
    google.set_replace_on_recurrence_mode_change(true);

    let initial_rule = RecurrenceRule {
        interval: Some(1),
        daily_schedule: Some(DailySchedule {}),
        ..Default::default()
    };
    let mut g_rec = make_remote("~default", "g-rec", "Standup");
    g_rec.schedule = TaskSchedule::Timed {
        date: NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
        time: NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
        timezone: "Europe/Moscow".to_string(),
    };
    g_rec.recurrence = Some(initial_rule.clone());
    g_rec.modified_at = Some(ts(1_800_000_000));
    google.insert_task(g_rec);

    engine.sync(default_opts()).await.unwrap();
    let a_id = apple.tasks_in_list("list-apple")[0].remote_id.clone();
    assert_eq!(
        apple
            .get_stored_task("list-apple", &a_id)
            .unwrap()
            .recurrence,
        Some(initial_rule)
    );

    let updated_rule = RecurrenceRule {
        interval: Some(1),
        end_date: NaiveDate::from_ymd_opt(2027, 1, 20),
        daily_schedule: Some(DailySchedule {}),
        ..Default::default()
    };
    google.mutate_task("~default", "g-rec", |t| {
        t.recurrence = Some(updated_rule.clone());
        t.modified_at = Some(ts(1_800_000_100));
    });
    engine.sync(default_opts()).await.unwrap();
    assert_eq!(
        apple
            .get_stored_task("list-apple", &a_id)
            .unwrap()
            .recurrence,
        Some(updated_rule)
    );

    // Removing recurrence on Apple removes it on Google (via replacement).
    apple.mutate_task("list-apple", &a_id, |t| {
        t.recurrence = None;
        t.modified_at = Some(ts(1_800_000_200));
    });
    engine.sync(default_opts()).await.unwrap();
    let g_after = google.tasks_in_list("~default");
    assert_eq!(g_after.len(), 1);
    assert_eq!(g_after[0].recurrence, None);
}

#[tokio::test]
async fn apple_completion_with_delayed_google_rollover_avoids_duplicate_and_binds_later() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );
    apple.set_strip_recurrence_on_complete(true);
    apple.set_spawn_next_on_complete(true);

    let rule = RecurrenceRule {
        interval: Some(1),
        end_date: NaiveDate::from_ymd_opt(2027, 1, 11),
        daily_schedule: Some(DailySchedule {}),
        ..Default::default()
    };
    let mut g1 = make_remote("~default", "g-day1", "Доклад");
    g1.schedule = TaskSchedule::Timed {
        date: NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
        time: NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
        timezone: "Europe/Moscow".to_string(),
    };
    g1.recurrence = Some(rule.clone());
    google.insert_task(g1);

    engine.sync(default_opts()).await.unwrap();
    let a1_id = apple.tasks_in_list("list-apple")[0].remote_id.clone();

    // User completes day 1 on Apple: EventKit strips recurrence on day 1 and spawns day 2 immediately.
    apple
        .set_completed("list-apple", &a1_id, true)
        .await
        .unwrap();

    // Google delays spawning day 2 until midnight, so the sync must complete day 1 without creating day 2.
    google.clear_calls();
    engine.sync(default_opts()).await.unwrap();
    let g_calls = google.take_calls();
    assert!(
        g_calls
            .iter()
            .all(|c| !matches!(c, ProviderCall::CreateTask { .. })),
        "delayed Google rollover must not trigger create_task: {g_calls:?}"
    );
    assert_eq!(google.tasks_in_list("~default").len(), 1);
    assert!(
        google
            .get_stored_task("~default", "g-day1")
            .unwrap()
            .completed
    );

    // Repeated poll before Google spawns day 2 still creates nothing.
    engine.sync(default_opts()).await.unwrap();
    assert_eq!(google.tasks_in_list("~default").len(), 1);

    // Google later spawns day 2; next sync binds it cleanly with zero duplicates.
    let mut g2 = make_remote("~default", "g-day2", "Доклад");
    g2.schedule = TaskSchedule::Timed {
        date: NaiveDate::from_ymd_opt(2027, 1, 1).unwrap(),
        time: NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
        timezone: "Europe/Moscow".to_string(),
    };
    g2.recurrence = Some(rule);
    google.insert_task(g2);

    let r_bind = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r_bind.created, 0);
    assert_eq!(google.tasks_in_list("~default").len(), 2);
    assert_eq!(apple.tasks_in_list("list-apple").len(), 2);
}

#[tokio::test]
async fn apple_completion_with_immediate_google_rollover_binds_in_same_cycle() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );
    apple.set_strip_recurrence_on_complete(true);
    apple.set_spawn_next_on_complete(true);
    google.set_spawn_next_on_complete(true);

    let rule = RecurrenceRule {
        interval: Some(1),
        end_date: NaiveDate::from_ymd_opt(2027, 1, 11),
        daily_schedule: Some(DailySchedule {}),
        ..Default::default()
    };
    let mut g1 = make_remote("~default", "g-day1", "Доклад");
    g1.schedule = TaskSchedule::Timed {
        date: NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
        time: NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
        timezone: "Europe/Moscow".to_string(),
    };
    g1.recurrence = Some(rule);
    google.insert_task(g1);

    engine.sync(default_opts()).await.unwrap();
    let a1_id = apple.tasks_in_list("list-apple")[0].remote_id.clone();

    apple
        .set_completed("list-apple", &a1_id, true)
        .await
        .unwrap();

    google.clear_calls();
    let r2 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r2.created, 0);
    assert_eq!(r2.completed, 1);
    assert!(
        google
            .take_calls()
            .iter()
            .all(|c| !matches!(c, ProviderCall::CreateTask { .. }))
    );
    assert_eq!(google.tasks_in_list("~default").len(), 2);
    assert_eq!(apple.tasks_in_list("list-apple").len(), 2);

    let r3 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r3.created, 0);
    assert_eq!(r3.updated, 0);
    assert_eq!(r3.completed, 0);
}

#[tokio::test]
async fn google_completion_with_immediate_apple_rollover_binds_in_same_cycle() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );
    apple.set_strip_recurrence_on_complete(true);
    apple.set_spawn_next_on_complete(true);
    google.set_spawn_next_on_complete(true);

    let rule = RecurrenceRule {
        interval: Some(1),
        end_date: NaiveDate::from_ymd_opt(2027, 1, 11),
        daily_schedule: Some(DailySchedule {}),
        ..Default::default()
    };
    let mut g1 = make_remote("~default", "g-day1", "Доклад");
    g1.schedule = TaskSchedule::Timed {
        date: NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
        time: NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
        timezone: "Europe/Moscow".to_string(),
    };
    g1.recurrence = Some(rule);
    google.insert_task(g1);

    engine.sync(default_opts()).await.unwrap();
    google
        .set_completed("~default", "g-day1", true)
        .await
        .unwrap();

    apple.clear_calls();
    let r2 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r2.created, 0);
    assert_eq!(r2.completed, 1);
    assert!(
        apple
            .take_calls()
            .iter()
            .all(|c| !matches!(c, ProviderCall::CreateTask { .. }))
    );
    assert_eq!(google.tasks_in_list("~default").len(), 2);
    assert_eq!(apple.tasks_in_list("list-apple").len(), 2);

    let r3 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r3.created, 0);
    assert_eq!(r3.updated, 0);
    assert_eq!(r3.completed, 0);
}

#[tokio::test]
async fn completed_recurring_task_asymmetry_preserves_canonical_recurrence_without_ping_pong() {
    let db = TempStateDb::new();
    let (engine, google, apple) = make_setup_with_db(
        &db.0,
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );

    let rule = RecurrenceRule {
        interval: Some(1),
        daily_schedule: Some(DailySchedule {}),
        ..Default::default()
    };
    let schedule = TaskSchedule::Timed {
        date: NaiveDate::from_ymd_opt(2026, 12, 30).unwrap(),
        time: NaiveTime::from_hms_opt(7, 30, 0).unwrap(),
        timezone: "Europe/Moscow".to_string(),
    };
    let mut g_done = make_remote("~default", "g-done", "Morning habit");
    g_done.schedule = schedule.clone();
    g_done.completed = true;
    g_done.completed_at = Some(ts(1_800_000_000));
    g_done.recurrence = Some(rule.clone());
    g_done.modified_at = Some(ts(1_800_000_000));
    google.insert_task(g_done);

    let mut a_done = make_remote("list-apple", "a-done", "Morning habit");
    a_done.schedule = schedule;
    a_done.completed = true;
    a_done.completed_at = Some(ts(1_800_000_000));
    a_done.recurrence = None;
    a_done.modified_at = Some(ts(1_800_000_100));
    apple.insert_task(a_done);

    let r1 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r1.created, 0);
    assert_eq!(r1.updated, 0);

    let store = StateStore::open_read_only(&db.0).unwrap();
    let canonical = store.list_canonical_tasks("default", false).unwrap();
    assert_eq!(canonical.len(), 1);
    assert_eq!(canonical[0].recurrence, Some(rule.clone()));

    // Subsequent edit on Apple while completed still preserves canonical and Google recurrence.
    apple.mutate_task("list-apple", "a-done", |t| {
        t.title = "Morning habit updated".to_string();
        t.modified_at = Some(ts(1_800_000_200));
    });
    let r2 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r2.updated, 1);

    let canonical_after = store.list_canonical_tasks("default", false).unwrap();
    assert_eq!(canonical_after[0].recurrence, Some(rule.clone()));
    assert_eq!(
        google
            .get_stored_task("~default", "g-done")
            .unwrap()
            .recurrence,
        Some(rule)
    );

    let r3 = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r3.created, 0);
    assert_eq!(r3.updated, 0);
    assert_eq!(r3.conflicts, 0);
}

#[tokio::test]
async fn recurrence_frequency_interval_and_end_date_sync_bidirectionally() {
    let (engine, google, apple) = make_setup(
        basic_config(SyncConfig::default()),
        google_caps(),
        apple_full_caps(),
    );
    google.set_replace_on_recurrence_mode_change(true);

    let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();
    let schedule = TaskSchedule::Timed {
        date: d(2026, 12, 31),
        time: NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
        timezone: "Europe/Moscow".to_string(),
    };

    // Google -> Apple: create weekly task with interval 2, specific weekdays, and end date.
    let weekly_end = RecurrenceRule {
        interval: Some(2),
        end_date: Some(d(2027, 2, 28)),
        weekly_schedule: Some(WeeklySchedule {
            days_of_week: vec![DayOfWeek::Monday, DayOfWeek::Thursday],
        }),
        ..Default::default()
    };
    let mut g_task = make_remote("~default", "g-bidir", "Sync check");
    g_task.schedule = schedule;
    g_task.recurrence = Some(weekly_end.clone());
    g_task.modified_at = Some(ts(1_800_000_000));
    google.insert_task(g_task);

    engine.sync(default_opts()).await.unwrap();
    let a_id = apple.tasks_in_list("list-apple")[0].remote_id.clone();
    assert_eq!(
        apple
            .get_stored_task("list-apple", &a_id)
            .unwrap()
            .recurrence,
        Some(weekly_end)
    );

    // Apple -> Google: change frequency to monthly, interval 3, and modify end date.
    let monthly_end = RecurrenceRule {
        interval: Some(3),
        end_date: Some(d(2027, 12, 31)),
        monthly_schedule: Some(MonthlySchedule {
            day_of_month: Some(15),
            monthly_day_of_week: None,
        }),
        ..Default::default()
    };
    apple.mutate_task("list-apple", &a_id, |t| {
        t.recurrence = Some(monthly_end.clone());
        t.modified_at = Some(ts(1_800_000_100));
    });
    engine.sync(default_opts()).await.unwrap();
    assert_eq!(
        google
            .get_stored_task("~default", "g-bidir")
            .unwrap()
            .recurrence,
        Some(monthly_end)
    );

    // Google -> Apple: clear end_date so the series repeats indefinitely.
    let monthly_forever = RecurrenceRule {
        interval: Some(3),
        end_date: None,
        monthly_schedule: Some(MonthlySchedule {
            day_of_month: Some(15),
            monthly_day_of_week: None,
        }),
        ..Default::default()
    };
    google.mutate_task("~default", "g-bidir", |t| {
        t.recurrence = Some(monthly_forever.clone());
        t.modified_at = Some(ts(1_800_000_200));
    });
    engine.sync(default_opts()).await.unwrap();
    assert_eq!(
        apple
            .get_stored_task("list-apple", &a_id)
            .unwrap()
            .recurrence,
        Some(monthly_forever)
    );

    // Apple -> Google: set end_date back on an indefinite series.
    let monthly_rebounded = RecurrenceRule {
        interval: Some(3),
        end_date: Some(d(2027, 6, 15)),
        monthly_schedule: Some(MonthlySchedule {
            day_of_month: Some(15),
            monthly_day_of_week: None,
        }),
        ..Default::default()
    };
    apple.mutate_task("list-apple", &a_id, |t| {
        t.recurrence = Some(monthly_rebounded.clone());
        t.modified_at = Some(ts(1_800_000_300));
    });
    engine.sync(default_opts()).await.unwrap();
    assert_eq!(
        google
            .get_stored_task("~default", "g-bidir")
            .unwrap()
            .recurrence,
        Some(monthly_rebounded)
    );

    // Google -> Apple: remove recurrence completely.
    google.mutate_task("~default", "g-bidir", |t| {
        t.recurrence = None;
        t.modified_at = Some(ts(1_800_000_400));
    });
    engine.sync(default_opts()).await.unwrap();
    assert_eq!(
        apple
            .get_stored_task("list-apple", &a_id)
            .unwrap()
            .recurrence,
        None
    );

    let r_noop = engine.sync(default_opts()).await.unwrap();
    assert_eq!(r_noop.created, 0);
    assert_eq!(r_noop.updated, 0);
    assert_eq!(r_noop.deleted, 0);
    assert_eq!(r_noop.conflicts, 0);
}
