//! Apple Reminders `TaskProvider` implementation backed by EventKit on macOS.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use tasktwine_core::config::{SnoozeSyncMode, SubtasksSqliteMode};
use tasktwine_core::error::{Result, TaskTwineError};
use tasktwine_core::model::{CanonicalTask, RemoteList, RemoteTask, TaskSchedule};
use tasktwine_core::provider::{FetchScope, ProviderCapabilities, ProviderKind, TaskProvider};

use crate::subtasks_sqlite::probe_subtasks_available;

const PROVIDER_ID: &str = "apple";

/// Seconds past the due timestamp before an absolute alarm counts as a snooze.
pub const SNOOZE_THRESHOLD_SECS: i64 = 60;

/// Current TCC authorization status for Apple Reminders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemindersAuthStatus {
    FullAccess,
    Denied,
    Restricted,
    WriteOnly,
    NotDetermined,
    Unknown(isize),
}

/// Returns the current EventKit authorization status for Apple Reminders without prompting TCC.
#[cfg(target_os = "macos")]
pub fn reminders_authorization_status() -> RemindersAuthStatus {
    use objc2_event_kit::{EKAuthorizationStatus, EKEntityType, EKEventStore};

    // SAFETY: Class method querying current TCC authorization status for reminders without prompting.
    let status = unsafe { EKEventStore::authorizationStatusForEntityType(EKEntityType::Reminder) };
    match status {
        EKAuthorizationStatus::FullAccess => RemindersAuthStatus::FullAccess,
        EKAuthorizationStatus::Denied => RemindersAuthStatus::Denied,
        EKAuthorizationStatus::Restricted => RemindersAuthStatus::Restricted,
        EKAuthorizationStatus::WriteOnly => RemindersAuthStatus::WriteOnly,
        EKAuthorizationStatus::NotDetermined => RemindersAuthStatus::NotDetermined,
        other => RemindersAuthStatus::Unknown(other.0),
    }
}

/// Returns the current Reminders authorization status (`Unknown(0)` outside macOS).
#[cfg(not(target_os = "macos"))]
pub fn reminders_authorization_status() -> RemindersAuthStatus {
    RemindersAuthStatus::Unknown(0)
}

/// Tracks the last EventKit write timestamp to suppress self-inflicted change notifications.
#[derive(Clone, Debug, Default)]
pub struct EchoWindow {
    last_write_at: Arc<Mutex<Option<Instant>>>,
}

impl EchoWindow {
    /// Creates an empty echo window with no recorded writes.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a write occurring at the current monotonic instant.
    pub fn record_write(&self) {
        self.record_write_at(Instant::now());
    }

    /// Records a write occurring at an explicit instant.
    pub fn record_write_at(&self, at: Instant) {
        let mut guard = self
            .last_write_at
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        *guard = Some(at);
    }

    /// Returns `true` when the last recorded write is strictly newer than `window` ago.
    pub fn is_within(&self, window: Duration) -> bool {
        self.is_within_at(Instant::now(), window)
    }

    /// Returns `true` when `now - last_write_at < window`.
    pub fn is_within_at(&self, now: Instant, window: Duration) -> bool {
        let guard = self
            .last_write_at
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        match *guard {
            Some(last) => now
                .checked_duration_since(last)
                .is_some_and(|elapsed| elapsed < window),
            None => false,
        }
    }

    /// Returns the most recently recorded write instant, if any.
    pub fn last_write_at(&self) -> Option<Instant> {
        *self
            .last_write_at
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }
}

/// Platform-independent mirror of Gregorian `NSDateComponents` for a reminder due date.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueComponentsSpec {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: Option<u32>,
    pub minute: Option<u32>,
    pub second: Option<u32>,
    pub timezone: Option<String>,
}

impl DueComponentsSpec {
    /// Converts a canonical [`TaskSchedule`] into due date components.
    ///
    /// Returns `None` for [`TaskSchedule::Unscheduled`].
    pub fn from_schedule(schedule: &TaskSchedule) -> Option<Self> {
        match schedule {
            TaskSchedule::Unscheduled => None,
            TaskSchedule::AllDay { date } => Some(Self {
                year: date.year(),
                month: date.month(),
                day: date.day(),
                hour: None,
                minute: None,
                second: None,
                timezone: None,
            }),
            TaskSchedule::Timed {
                date,
                time,
                timezone,
            } => Some(Self {
                year: date.year(),
                month: date.month(),
                day: date.day(),
                hour: Some(time.hour()),
                minute: Some(time.minute()),
                second: Some(time.second()),
                timezone: Some(timezone.clone()),
            }),
        }
    }

    /// Converts these due date components back into a [`TaskSchedule`].
    ///
    /// Timed components missing or carrying an unrecognized timezone fall back to `local_tz_name`,
    /// then `"UTC"`.
    pub fn to_schedule(&self, local_tz_name: &str) -> Result<TaskSchedule> {
        let date = NaiveDate::from_ymd_opt(self.year, self.month, self.day).ok_or_else(|| {
            TaskTwineError::Validation(format!(
                "invalid due date components: {}-{:02}-{:02}",
                self.year, self.month, self.day
            ))
        })?;

        if self.hour.is_none() && self.minute.is_none() && self.second.is_none() {
            return Ok(TaskSchedule::AllDay { date });
        }

        let hour = self.hour.unwrap_or(0);
        let minute = self.minute.unwrap_or(0);
        let second = self.second.unwrap_or(0);
        let time = NaiveTime::from_hms_opt(hour, minute, second).ok_or_else(|| {
            TaskTwineError::Validation(format!(
                "invalid due time components: {hour:02}:{minute:02}:{second:02}"
            ))
        })?;

        let timezone = self
            .timezone
            .as_deref()
            .filter(|name| name.parse::<Tz>().is_ok())
            .map(str::to_string)
            .unwrap_or_else(|| resolve_tz_with_name(local_tz_name).1);

        Ok(TaskSchedule::Timed {
            date,
            time,
            timezone,
        })
    }
}

/// Resolves the effective schedule for a reminder after accounting for snoozed absolute alarms.
///
/// Returns `(effective_schedule, was_snoozed)`.
pub fn resolve_effective_schedule(
    due_schedule: &TaskSchedule,
    alarm_absolute_dates: &[DateTime<Utc>],
    completed: bool,
    snooze_mode: SnoozeSyncMode,
    local_tz_name: &str,
) -> (TaskSchedule, bool) {
    if completed || snooze_mode == SnoozeSyncMode::LocalOnly {
        return (due_schedule.clone(), false);
    }

    let Some(max_alarm) = alarm_absolute_dates.iter().copied().max() else {
        return (due_schedule.clone(), false);
    };

    match due_schedule {
        TaskSchedule::Timed {
            date,
            time,
            timezone,
        } => {
            let (due_tz, out_tz) = match timezone.parse::<Tz>() {
                Ok(tz) => (tz, timezone.clone()),
                Err(_) => resolve_tz_with_name(local_tz_name),
            };
            let due_utc = local_naive_to_utc(date.and_time(*time), due_tz);
            if max_alarm > due_utc + chrono::Duration::seconds(SNOOZE_THRESHOLD_SECS) {
                let local_dt = max_alarm.with_timezone(&due_tz);
                (
                    TaskSchedule::Timed {
                        date: local_dt.date_naive(),
                        time: local_dt.time(),
                        timezone: out_tz,
                    },
                    true,
                )
            } else {
                (due_schedule.clone(), false)
            }
        }
        TaskSchedule::AllDay { .. } | TaskSchedule::Unscheduled => {
            let (tz, out_tz) = resolve_tz_with_name(local_tz_name);
            let local_dt = max_alarm.with_timezone(&tz);
            (
                TaskSchedule::Timed {
                    date: local_dt.date_naive(),
                    time: local_dt.time(),
                    timezone: out_tz,
                },
                true,
            )
        }
    }
}

/// Returns `true` when two schedules represent the same due date or UTC instant.
pub fn schedules_due_equivalent(
    lhs: &TaskSchedule,
    rhs: &TaskSchedule,
    local_tz_name: &str,
) -> bool {
    match (lhs, rhs) {
        (TaskSchedule::Unscheduled, TaskSchedule::Unscheduled) => true,
        (TaskSchedule::AllDay { date: a }, TaskSchedule::AllDay { date: b }) => a == b,
        (
            TaskSchedule::Timed {
                date: da,
                time: ta,
                timezone: tza,
            },
            TaskSchedule::Timed {
                date: db,
                time: tb,
                timezone: tzb,
            },
        ) => {
            let tz_a = tza
                .parse::<Tz>()
                .unwrap_or_else(|_| resolve_tz_with_name(local_tz_name).0);
            let tz_b = tzb
                .parse::<Tz>()
                .unwrap_or_else(|_| resolve_tz_with_name(local_tz_name).0);
            local_naive_to_utc(da.and_time(*ta), tz_a) == local_naive_to_utc(db.and_time(*tb), tz_b)
        }
        _ => false,
    }
}

/// Returns `true` when an existing reminder alarm must be kept during an update.
pub fn should_preserve_existing_alarm(
    snooze_mode: SnoozeSyncMode,
    due_changed: bool,
    completed: bool,
    suppress_alarm: bool,
    alarm_abs: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> bool {
    snooze_mode == SnoozeSyncMode::LocalOnly
        && !due_changed
        && !completed
        && !suppress_alarm
        && alarm_abs.is_some_and(|dt| dt > now)
}

/// Computes the absolute alarm timestamp to attach to a reminder, if any.
pub fn plan_alarm_date(
    schedule: &TaskSchedule,
    completed: bool,
    suppress_alarm: bool,
) -> Option<DateTime<Utc>> {
    if completed || suppress_alarm {
        return None;
    }
    match schedule {
        TaskSchedule::Timed {
            date,
            time,
            timezone,
        } => {
            let tz: Tz = timezone.parse().ok()?;
            Some(local_naive_to_utc(date.and_time(*time), tz))
        }
        TaskSchedule::AllDay { .. } | TaskSchedule::Unscheduled => None,
    }
}

fn resolve_tz_with_name(candidate: &str) -> (Tz, String) {
    match candidate.parse::<Tz>() {
        Ok(tz) => (tz, candidate.to_string()),
        Err(_) => (Tz::UTC, "UTC".to_string()),
    }
}

fn local_naive_to_utc(naive: NaiveDateTime, tz: Tz) -> DateTime<Utc> {
    tz.from_local_datetime(&naive)
        .earliest()
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|| Utc.from_utc_datetime(&naive))
}

fn provider_error(message: impl Into<String>) -> TaskTwineError {
    TaskTwineError::Provider {
        provider: PROVIDER_ID.to_string(),
        message: message.into(),
    }
}

/// Native macOS Apple Reminders provider.
///
/// EventKit objects are initialized lazily on a dedicated worker thread during the first
/// provider RPC rather than in constructors.
#[derive(Clone)]
pub struct AppleRemindersProvider {
    subtasks_sqlite: SubtasksSqliteMode,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    snooze_sync_mode: SnoozeSyncMode,
    stores_dir: Option<PathBuf>,
    echo_window: EchoWindow,
    subtasks_available: Arc<Mutex<Option<bool>>>,
    #[cfg(target_os = "macos")]
    worker: Arc<Mutex<Option<std::sync::mpsc::Sender<macos::WorkerRequest>>>>,
}

impl AppleRemindersProvider {
    /// Creates a provider using the default Apple Reminders SQLite stores directory.
    pub fn new(subtasks_sqlite: SubtasksSqliteMode, snooze_sync_mode: SnoozeSyncMode) -> Self {
        Self::build(subtasks_sqlite, snooze_sync_mode, None)
    }

    /// Creates a provider configured with an explicit SQLite stores directory override.
    pub fn with_stores_dir(
        subtasks_sqlite: SubtasksSqliteMode,
        snooze_sync_mode: SnoozeSyncMode,
        stores_dir: PathBuf,
    ) -> Self {
        Self::build(subtasks_sqlite, snooze_sync_mode, Some(stores_dir))
    }

    fn build(
        subtasks_sqlite: SubtasksSqliteMode,
        snooze_sync_mode: SnoozeSyncMode,
        stores_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            subtasks_sqlite,
            snooze_sync_mode,
            stores_dir,
            echo_window: EchoWindow::new(),
            subtasks_available: Arc::new(Mutex::new(None)),
            #[cfg(target_os = "macos")]
            worker: Arc::new(Mutex::new(None)),
        }
    }

    /// Returns a clone of the echo-window tracker updated around EventKit writes.
    pub fn echo_window(&self) -> EchoWindow {
        self.echo_window.clone()
    }

    /// Returns `true` when an EventKit write occurred within `window`.
    pub fn is_within_echo_window(&self, window: Duration) -> bool {
        self.echo_window.is_within(window)
    }

    fn resolve_subtasks_read_capability(&self) -> bool {
        if self.subtasks_sqlite == SubtasksSqliteMode::Off {
            return false;
        }
        let mut guard = self
            .subtasks_available
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if let Some(cached) = *guard {
            return cached;
        }
        let available = probe_subtasks_available(self.stores_dir.as_deref());
        *guard = Some(available);
        available
    }

    #[cfg(target_os = "macos")]
    fn set_subtasks_available(&self, available: bool) {
        let mut guard = self
            .subtasks_available
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        *guard = Some(available);
    }

    #[cfg(target_os = "macos")]
    fn load_subtask_map(&self) -> Result<std::collections::HashMap<String, String>> {
        let result = crate::subtasks_sqlite::load_subtask_parents(
            self.subtasks_sqlite,
            self.stores_dir.as_deref(),
        )?;
        self.set_subtasks_available(result.available);
        Ok(result.parents)
    }

    #[cfg(target_os = "macos")]
    async fn call_worker<T, F>(&self, build_req: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(tokio::sync::oneshot::Sender<Result<T>>) -> macos::WorkerRequest,
    {
        let sender = {
            let mut guard = self.worker.lock().unwrap_or_else(|err| err.into_inner());
            if guard.is_none() {
                *guard = Some(macos::spawn_worker(
                    self.snooze_sync_mode,
                    self.echo_window.clone(),
                )?);
            }
            guard.as_ref().expect("worker sender initialized").clone()
        };

        let (tx, rx) = tokio::sync::oneshot::channel();
        sender
            .send(build_req(tx))
            .map_err(|_| provider_error("EventKit worker thread exited unexpectedly"))?;
        rx.await
            .map_err(|_| provider_error("EventKit worker dropped response channel"))?
    }
}

#[async_trait]
impl TaskProvider for AppleRemindersProvider {
    fn id(&self) -> &str {
        PROVIDER_ID
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Apple
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            due_time: true,
            recurrence_read: false,
            recurrence_write: false,
            subtasks_read: self.resolve_subtasks_read_capability(),
            subtasks_write: false,
            delete: true,
            reopen: true,
            starred: false,
            priority: true,
            completed_history: true,
            change_events: true,
        }
    }

    #[cfg(target_os = "macos")]
    async fn list_containers(&self) -> Result<Vec<RemoteList>> {
        self.call_worker(|reply| macos::WorkerRequest::ListContainers { reply })
            .await
    }

    #[cfg(not(target_os = "macos"))]
    async fn list_containers(&self) -> Result<Vec<RemoteList>> {
        Err(provider_error("Apple Reminders requires macOS"))
    }

    #[cfg(target_os = "macos")]
    async fn ensure_container(&self, name: &str) -> Result<RemoteList> {
        let name = name.to_string();
        self.call_worker(|reply| macos::WorkerRequest::EnsureContainer { name, reply })
            .await
    }

    #[cfg(not(target_os = "macos"))]
    async fn ensure_container(&self, _name: &str) -> Result<RemoteList> {
        Err(provider_error("Apple Reminders requires macOS"))
    }

    #[cfg(target_os = "macos")]
    async fn fetch_tasks(&self, list_id: &str, scope: FetchScope) -> Result<Vec<RemoteTask>> {
        let list_id = list_id.to_string();
        let mut tasks = self
            .call_worker(|reply| macos::WorkerRequest::FetchTasks {
                list_id,
                scope,
                reply,
            })
            .await?;
        let parents = self.load_subtask_map()?;
        if !parents.is_empty() {
            for task in &mut tasks {
                task.remote_parent_id = parents.get(&task.remote_id).cloned();
            }
        }
        Ok(tasks)
    }

    #[cfg(not(target_os = "macos"))]
    async fn fetch_tasks(&self, _list_id: &str, _scope: FetchScope) -> Result<Vec<RemoteTask>> {
        Err(provider_error("Apple Reminders requires macOS"))
    }

    #[cfg(target_os = "macos")]
    async fn get_task(&self, list_id: &str, task_id: &str) -> Result<Option<RemoteTask>> {
        let list_id = list_id.to_string();
        let task_id = task_id.to_string();
        let mut task = self
            .call_worker(|reply| macos::WorkerRequest::GetTask {
                list_id,
                task_id,
                reply,
            })
            .await?;
        if let Some(ref mut remote_task) = task {
            let parents = self.load_subtask_map()?;
            remote_task.remote_parent_id = parents.get(&remote_task.remote_id).cloned();
        }
        Ok(task)
    }

    #[cfg(not(target_os = "macos"))]
    async fn get_task(&self, _list_id: &str, _task_id: &str) -> Result<Option<RemoteTask>> {
        Err(provider_error("Apple Reminders requires macOS"))
    }

    #[cfg(target_os = "macos")]
    async fn create_task(
        &self,
        list_id: &str,
        task: &CanonicalTask,
        _remote_parent_id: Option<&str>,
        suppress_alarm: bool,
    ) -> Result<RemoteTask> {
        task.schedule.validate()?;
        let list_id = list_id.to_string();
        let task = task.clone();
        self.call_worker(|reply| macos::WorkerRequest::CreateTask {
            list_id,
            task,
            suppress_alarm,
            reply,
        })
        .await
    }

    #[cfg(not(target_os = "macos"))]
    async fn create_task(
        &self,
        _list_id: &str,
        _task: &CanonicalTask,
        _remote_parent_id: Option<&str>,
        _suppress_alarm: bool,
    ) -> Result<RemoteTask> {
        Err(provider_error("Apple Reminders requires macOS"))
    }

    #[cfg(target_os = "macos")]
    async fn update_task(
        &self,
        list_id: &str,
        remote_task_id: &str,
        task: &CanonicalTask,
        _remote_parent_id: Option<&str>,
        suppress_alarm: bool,
    ) -> Result<RemoteTask> {
        task.schedule.validate()?;
        let parents = (self.subtasks_sqlite != SubtasksSqliteMode::Off)
            .then(|| self.load_subtask_map())
            .transpose()?;
        let list_id = list_id.to_string();
        let remote_task_id = remote_task_id.to_string();
        let task = task.clone();
        let mut updated = self
            .call_worker(|reply| macos::WorkerRequest::UpdateTask {
                list_id,
                remote_task_id,
                task,
                suppress_alarm,
                reply,
            })
            .await?;
        if let Some(parents) = parents {
            updated.remote_parent_id = parents.get(&updated.remote_id).cloned();
        }
        Ok(updated)
    }

    #[cfg(not(target_os = "macos"))]
    async fn update_task(
        &self,
        _list_id: &str,
        _remote_task_id: &str,
        _task: &CanonicalTask,
        _remote_parent_id: Option<&str>,
        _suppress_alarm: bool,
    ) -> Result<RemoteTask> {
        Err(provider_error("Apple Reminders requires macOS"))
    }

    #[cfg(target_os = "macos")]
    async fn set_completed(
        &self,
        list_id: &str,
        remote_task_id: &str,
        completed: bool,
    ) -> Result<RemoteTask> {
        let parents = (self.subtasks_sqlite != SubtasksSqliteMode::Off)
            .then(|| self.load_subtask_map())
            .transpose()?;
        let list_id = list_id.to_string();
        let remote_task_id = remote_task_id.to_string();
        let mut updated = self
            .call_worker(|reply| macos::WorkerRequest::SetCompleted {
                list_id,
                remote_task_id,
                completed,
                reply,
            })
            .await?;
        if let Some(parents) = parents {
            updated.remote_parent_id = parents.get(&updated.remote_id).cloned();
        }
        Ok(updated)
    }

    #[cfg(not(target_os = "macos"))]
    async fn set_completed(
        &self,
        _list_id: &str,
        _remote_task_id: &str,
        _completed: bool,
    ) -> Result<RemoteTask> {
        Err(provider_error("Apple Reminders requires macOS"))
    }

    #[cfg(target_os = "macos")]
    async fn delete_task(&self, list_id: &str, remote_task_id: &str) -> Result<()> {
        let list_id = list_id.to_string();
        let remote_task_id = remote_task_id.to_string();
        self.call_worker(|reply| macos::WorkerRequest::DeleteTask {
            list_id,
            remote_task_id,
            reply,
        })
        .await
    }

    #[cfg(not(target_os = "macos"))]
    async fn delete_task(&self, _list_id: &str, _remote_task_id: &str) -> Result<()> {
        Err(provider_error("Apple Reminders requires macOS"))
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::Duration;

    use block2::RcBlock;
    use chrono::{DateTime, Utc};
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::Bool;
    use objc2_event_kit::{
        EKAlarm, EKAuthorizationStatus, EKCalendar, EKEntityType, EKEventStore, EKReminder,
        EKSource, EKSourceType,
    };
    use objc2_foundation::{
        NSArray, NSCalendar, NSCalendarIdentifierGregorian, NSDate, NSDateComponentUndefined,
        NSDateComponents, NSError, NSString, NSTimeZone,
    };
    use tasktwine_core::config::SnoozeSyncMode;
    use tasktwine_core::error::{Result, TaskTwineError};
    use tasktwine_core::model::{CanonicalTask, RemoteList, RemoteTask, TaskSchedule};
    use tasktwine_core::provider::FetchScope;
    use tokio::sync::oneshot;

    use super::{
        DueComponentsSpec, EchoWindow, plan_alarm_date, provider_error, resolve_effective_schedule,
        schedules_due_equivalent, should_preserve_existing_alarm,
    };

    const ACCESS_TIMEOUT: Duration = Duration::from_secs(120);
    const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

    pub enum WorkerRequest {
        ListContainers {
            reply: oneshot::Sender<Result<Vec<RemoteList>>>,
        },
        EnsureContainer {
            name: String,
            reply: oneshot::Sender<Result<RemoteList>>,
        },
        FetchTasks {
            list_id: String,
            scope: FetchScope,
            reply: oneshot::Sender<Result<Vec<RemoteTask>>>,
        },
        GetTask {
            list_id: String,
            task_id: String,
            reply: oneshot::Sender<Result<Option<RemoteTask>>>,
        },
        CreateTask {
            list_id: String,
            task: CanonicalTask,
            suppress_alarm: bool,
            reply: oneshot::Sender<Result<RemoteTask>>,
        },
        UpdateTask {
            list_id: String,
            remote_task_id: String,
            task: CanonicalTask,
            suppress_alarm: bool,
            reply: oneshot::Sender<Result<RemoteTask>>,
        },
        SetCompleted {
            list_id: String,
            remote_task_id: String,
            completed: bool,
            reply: oneshot::Sender<Result<RemoteTask>>,
        },
        DeleteTask {
            list_id: String,
            remote_task_id: String,
            reply: oneshot::Sender<Result<()>>,
        },
    }

    struct RawReminder {
        remote_id: String,
        list_id: String,
        title: String,
        notes: Option<String>,
        completed: bool,
        completed_at: Option<DateTime<Utc>>,
        due_spec: Option<DueComponentsSpec>,
        alarm_absolute_dates: Vec<DateTime<Utc>>,
        priority: Option<u8>,
        modified_at: Option<DateTime<Utc>>,
    }

    pub fn spawn_worker(
        snooze_sync_mode: SnoozeSyncMode,
        echo_window: EchoWindow,
    ) -> Result<mpsc::Sender<WorkerRequest>> {
        let (tx, rx) = mpsc::channel::<WorkerRequest>();
        thread::Builder::new()
            .name("tasktwine-eventkit".to_string())
            .spawn(move || {
                let mut store: Option<Retained<EKEventStore>> = None;
                while let Ok(request) = rx.recv() {
                    autoreleasepool(|_| {
                        handle_request(&mut store, snooze_sync_mode, &echo_window, request);
                    });
                }
                autoreleasepool(|_| {
                    drop(store);
                });
            })
            .map_err(|err| provider_error(format!("failed to spawn EventKit worker: {err}")))?;
        Ok(tx)
    }

    fn handle_request(
        store_slot: &mut Option<Retained<EKEventStore>>,
        snooze_sync_mode: SnoozeSyncMode,
        echo_window: &EchoWindow,
        request: WorkerRequest,
    ) {
        let local_tz = local_timezone_name();
        match request {
            WorkerRequest::ListContainers { reply } => {
                let res = ensure_store(store_slot).map(list_containers);
                let _ = reply.send(res);
            }
            WorkerRequest::EnsureContainer { name, reply } => {
                let res = ensure_store(store_slot)
                    .and_then(|store| ensure_container(store, &name, echo_window));
                let _ = reply.send(res);
            }
            WorkerRequest::FetchTasks {
                list_id,
                scope,
                reply,
            } => {
                let res = ensure_store(store_slot).and_then(|store| {
                    fetch_tasks(store, &list_id, scope, snooze_sync_mode, &local_tz)
                });
                let _ = reply.send(res);
            }
            WorkerRequest::GetTask {
                list_id,
                task_id,
                reply,
            } => {
                let res = ensure_store(store_slot).and_then(|store| {
                    get_task(store, &list_id, &task_id, snooze_sync_mode, &local_tz)
                });
                let _ = reply.send(res);
            }
            WorkerRequest::CreateTask {
                list_id,
                task,
                suppress_alarm,
                reply,
            } => {
                let res = ensure_store(store_slot).and_then(|store| {
                    create_task(
                        store,
                        &list_id,
                        &task,
                        suppress_alarm,
                        snooze_sync_mode,
                        &local_tz,
                        echo_window,
                    )
                });
                let _ = reply.send(res);
            }
            WorkerRequest::UpdateTask {
                list_id,
                remote_task_id,
                task,
                suppress_alarm,
                reply,
            } => {
                let res = ensure_store(store_slot).and_then(|store| {
                    update_task(
                        store,
                        &list_id,
                        &remote_task_id,
                        &task,
                        suppress_alarm,
                        snooze_sync_mode,
                        &local_tz,
                        echo_window,
                    )
                });
                let _ = reply.send(res);
            }
            WorkerRequest::SetCompleted {
                list_id,
                remote_task_id,
                completed,
                reply,
            } => {
                let res = ensure_store(store_slot).and_then(|store| {
                    set_completed(
                        store,
                        &list_id,
                        &remote_task_id,
                        completed,
                        snooze_sync_mode,
                        &local_tz,
                        echo_window,
                    )
                });
                let _ = reply.send(res);
            }
            WorkerRequest::DeleteTask {
                list_id,
                remote_task_id,
                reply,
            } => {
                let res = ensure_store(store_slot)
                    .and_then(|store| delete_task(store, &list_id, &remote_task_id, echo_window));
                let _ = reply.send(res);
            }
        }
    }

    fn ensure_store(store_slot: &mut Option<Retained<EKEventStore>>) -> Result<&EKEventStore> {
        if store_slot.is_none() {
            // SAFETY: EKEventStore::new allocates and initializes a fresh store owned by this worker thread.
            let store = unsafe { EKEventStore::new() };
            request_full_access(&store)?;
            *store_slot = Some(store);
        }
        Ok(store_slot.as_deref().expect("store initialized"))
    }

    fn request_full_access(store: &EKEventStore) -> Result<()> {
        // SAFETY: Class method querying current TCC authorization status for reminders.
        let status =
            unsafe { EKEventStore::authorizationStatusForEntityType(EKEntityType::Reminder) };
        match status {
            EKAuthorizationStatus::FullAccess => return Ok(()),
            EKAuthorizationStatus::Denied => {
                return Err(provider_error(
                    "Reminders access denied in macOS Privacy & Security settings",
                ));
            }
            EKAuthorizationStatus::Restricted => {
                return Err(provider_error(
                    "Reminders access restricted by system policy",
                ));
            }
            EKAuthorizationStatus::WriteOnly => {
                return Err(provider_error(
                    "Reminders requires full access, not write-only access",
                ));
            }
            EKAuthorizationStatus::NotDetermined => {}
            other => {
                return Err(provider_error(format!(
                    "unexpected Reminders authorization status: {}",
                    other.0
                )));
            }
        }

        let (tx, rx) = mpsc::channel::<Result<bool>>();
        let sender = Arc::new(Mutex::new(Some(tx)));
        let sender_for_block = Arc::clone(&sender);
        let block = RcBlock::new(move |granted: Bool, err: *mut NSError| {
            let outcome = if !err.is_null() {
                // SAFETY: EventKit provides a valid NSError pointer for the duration of the completion callback.
                Err(provider_error(unsafe { nserror_message(&*err) }))
            } else {
                Ok(granted.as_bool())
            };
            if let Some(tx) = sender_for_block
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                let _ = tx.send(outcome);
            }
        });

        // SAFETY: `block` stays alive until `rx` completes or times out; EventKit copies escaping blocks.
        unsafe {
            store.requestFullAccessToRemindersWithCompletion(RcBlock::as_ptr(&block));
        }

        let granted = rx
            .recv_timeout(ACCESS_TIMEOUT)
            .map_err(|_| provider_error("timed out waiting for Reminders authorization"))??;
        if !granted {
            return Err(provider_error(
                "Reminders full access was not granted by the user",
            ));
        }

        // SAFETY: Resetting after initial authorization grant loads newly visible reminder calendars.
        unsafe {
            store.reset();
        }
        Ok(())
    }

    fn list_containers(store: &EKEventStore) -> Vec<RemoteList> {
        let default_id = unsafe { store.defaultCalendarForNewReminders() }
            .map(|cal| unsafe { cal.calendarIdentifier() }.to_string());
        let calendars = unsafe { store.calendarsForEntityType(EKEntityType::Reminder) };
        let mut out = Vec::with_capacity(calendars.count());
        for i in 0..calendars.count() {
            let cal = calendars.objectAtIndex(i);
            let id = unsafe { cal.calendarIdentifier() }.to_string();
            let title = unsafe { cal.title() }.to_string();
            let is_default = default_id.as_deref() == Some(id.as_str());
            out.push(RemoteList {
                id,
                title,
                is_default,
            });
        }
        out
    }

    fn find_calendar(store: &EKEventStore, id_or_title: &str) -> Option<Retained<EKCalendar>> {
        let calendars = unsafe { store.calendarsForEntityType(EKEntityType::Reminder) };
        let mut title_match = None;
        for i in 0..calendars.count() {
            let cal = calendars.objectAtIndex(i);
            if unsafe { cal.calendarIdentifier() }.to_string() == id_or_title {
                return Some(cal);
            }
            if title_match.is_none() && unsafe { cal.title() }.to_string() == id_or_title {
                title_match = Some(cal);
            }
        }
        title_match
    }

    fn require_calendar(store: &EKEventStore, list_id: &str) -> Result<Retained<EKCalendar>> {
        find_calendar(store, list_id).ok_or_else(|| {
            TaskTwineError::NotFound(format!("Reminders list '{list_id}' not found"))
        })
    }

    fn select_calendar_source(store: &EKEventStore) -> Result<Retained<EKSource>> {
        if let Some(source) = unsafe { store.defaultCalendarForNewReminders() }
            .and_then(|cal| unsafe { cal.source() })
        {
            return Ok(source);
        }

        let sources = unsafe { store.sources() };
        let mut caldav_delegate = None;
        let mut local = None;

        for i in 0..sources.count() {
            let src = sources.objectAtIndex(i);
            match unsafe { src.sourceType() } {
                EKSourceType::CalDAV if !unsafe { src.isDelegate() } => return Ok(src),
                EKSourceType::CalDAV if caldav_delegate.is_none() => caldav_delegate = Some(src),
                EKSourceType::Local if local.is_none() => local = Some(src),
                _ => {}
            }
        }

        caldav_delegate
            .or(local)
            .ok_or_else(|| provider_error("no CalDAV or Local source available for Reminders list"))
    }

    fn ensure_container(
        store: &EKEventStore,
        name: &str,
        echo_window: &EchoWindow,
    ) -> Result<RemoteList> {
        if let Some(cal) = find_calendar(store, name) {
            let id = unsafe { cal.calendarIdentifier() }.to_string();
            let default_id = unsafe { store.defaultCalendarForNewReminders() }
                .map(|c| unsafe { c.calendarIdentifier() }.to_string());
            return Ok(RemoteList {
                is_default: default_id.as_deref() == Some(id.as_str()),
                id,
                title: unsafe { cal.title() }.to_string(),
            });
        }

        let source = select_calendar_source(store)?;
        let cal =
            unsafe { EKCalendar::calendarForEntityType_eventStore(EKEntityType::Reminder, store) };
        let ns_title = NSString::from_str(name);
        unsafe {
            cal.setTitle(&ns_title);
            cal.setSource(Some(&source));
        }

        echo_window.record_write();
        let save_res = unsafe { store.saveCalendar_commit_error(&cal, true) };
        echo_window.record_write();
        save_res.map_err(|err| {
            provider_error(format!(
                "failed to create Reminders list: {}",
                nserror_message(&err)
            ))
        })?;

        Ok(RemoteList {
            id: unsafe { cal.calendarIdentifier() }.to_string(),
            title: unsafe { cal.title() }.to_string(),
            is_default: false,
        })
    }

    fn fetch_tasks(
        store: &EKEventStore,
        list_id: &str,
        scope: FetchScope,
        snooze_sync_mode: SnoozeSyncMode,
        local_tz: &str,
    ) -> Result<Vec<RemoteTask>> {
        let cal = require_calendar(store, list_id)?;
        let cal_array = NSArray::from_slice(&[cal.as_ref()]);
        let predicate = unsafe { store.predicateForRemindersInCalendars(Some(&cal_array)) };

        let (tx, rx) = mpsc::channel::<Vec<RawReminder>>();
        let sender = Arc::new(Mutex::new(Some(tx)));
        let sender_for_block = Arc::clone(&sender);
        let fallback_list_id = unsafe { cal.calendarIdentifier() }.to_string();

        let block = RcBlock::new(move |reminders_ptr: *mut NSArray<EKReminder>| {
            let mut extracted = Vec::new();
            if !reminders_ptr.is_null() {
                // SAFETY: EventKit provides a valid NSArray pointer for the duration of the callback.
                let arr = unsafe { &*reminders_ptr };
                extracted.reserve(arr.count());
                for i in 0..arr.count() {
                    let reminder = arr.objectAtIndex(i);
                    extracted.push(extract_raw_reminder(&reminder, &fallback_list_id));
                }
            }
            if let Some(tx) = sender_for_block
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                let _ = tx.send(extracted);
            }
        });

        // SAFETY: `block` stays alive until `rx` returns or `cancelFetchRequest` executes.
        let fetch_token =
            unsafe { store.fetchRemindersMatchingPredicate_completion(&predicate, &block) };

        let raw_reminders = match rx.recv_timeout(FETCH_TIMEOUT) {
            Ok(items) => items,
            Err(_) => {
                unsafe { store.cancelFetchRequest(&fetch_token) };
                return Err(provider_error("timed out fetching reminders from EventKit"));
            }
        };

        let mut tasks = Vec::with_capacity(raw_reminders.len());
        for raw in raw_reminders {
            let task = raw_to_remote_task(raw, snooze_sync_mode, local_tz);
            if let FetchScope::Incremental { completed_since } = scope
                && task.completed
            {
                let latest = match (task.completed_at, task.modified_at) {
                    (Some(c), Some(m)) => Some(c.max(m)),
                    (c, m) => c.or(m),
                };
                if latest.is_some_and(|dt| dt < completed_since) {
                    continue;
                }
            }
            tasks.push(task);
        }
        Ok(tasks)
    }

    fn find_reminder(
        store: &EKEventStore,
        cal: &EKCalendar,
        remote_task_id: &str,
    ) -> Option<Retained<EKReminder>> {
        let target_cal_id = unsafe { cal.calendarIdentifier() }.to_string();
        let ns_id = NSString::from_str(remote_task_id);

        let external_matches = unsafe { store.calendarItemsWithExternalIdentifier(&ns_id) };
        for i in 0..external_matches.count() {
            let item = external_matches.objectAtIndex(i);
            let Ok(reminder) = item.downcast::<EKReminder>() else {
                continue;
            };
            let matches_cal = unsafe { reminder.calendar() }
                .map(|c| unsafe { c.calendarIdentifier() }.to_string() == target_cal_id)
                .unwrap_or(false);
            if matches_cal {
                return Some(reminder);
            }
        }

        if let Some(item) = unsafe { store.calendarItemWithIdentifier(&ns_id) }
            && let Ok(reminder) = item.downcast::<EKReminder>()
        {
            let matches_cal = unsafe { reminder.calendar() }
                .map(|c| unsafe { c.calendarIdentifier() }.to_string() == target_cal_id)
                .unwrap_or(false);
            if matches_cal {
                return Some(reminder);
            }
        }

        None
    }

    fn get_task(
        store: &EKEventStore,
        list_id: &str,
        task_id: &str,
        snooze_sync_mode: SnoozeSyncMode,
        local_tz: &str,
    ) -> Result<Option<RemoteTask>> {
        let Some(cal) = find_calendar(store, list_id) else {
            return Ok(None);
        };
        let fallback_list_id = unsafe { cal.calendarIdentifier() }.to_string();
        Ok(find_reminder(store, &cal, task_id).map(|reminder| {
            let raw = extract_raw_reminder(&reminder, &fallback_list_id);
            raw_to_remote_task(raw, snooze_sync_mode, local_tz)
        }))
    }

    fn create_task(
        store: &EKEventStore,
        list_id: &str,
        task: &CanonicalTask,
        suppress_alarm: bool,
        snooze_sync_mode: SnoozeSyncMode,
        local_tz: &str,
        echo_window: &EchoWindow,
    ) -> Result<RemoteTask> {
        let cal = require_calendar(store, list_id)?;
        let fallback_list_id = unsafe { cal.calendarIdentifier() }.to_string();
        let reminder = unsafe { EKReminder::reminderWithEventStore(store) };
        unsafe { reminder.setCalendar(Some(&cal)) };

        apply_fields(&reminder, task);
        apply_due_components(&reminder, &task.schedule);

        if let Some(alarm_dt) = plan_alarm_date(&task.schedule, task.completed, suppress_alarm) {
            let alarm = unsafe { EKAlarm::alarmWithAbsoluteDate(&datetime_to_nsdate(alarm_dt)) };
            unsafe { reminder.addAlarm(&alarm) };
        }

        save_reminder(store, &reminder, echo_window)?;
        let raw = extract_raw_reminder(&reminder, &fallback_list_id);
        Ok(raw_to_remote_task(raw, snooze_sync_mode, local_tz))
    }

    #[allow(clippy::too_many_arguments)]
    fn update_task(
        store: &EKEventStore,
        list_id: &str,
        remote_task_id: &str,
        task: &CanonicalTask,
        suppress_alarm: bool,
        snooze_sync_mode: SnoozeSyncMode,
        local_tz: &str,
        echo_window: &EchoWindow,
    ) -> Result<RemoteTask> {
        let cal = require_calendar(store, list_id)?;
        let fallback_list_id = unsafe { cal.calendarIdentifier() }.to_string();
        let reminder = find_reminder(store, &cal, remote_task_id).ok_or_else(|| {
            TaskTwineError::NotFound(format!(
                "reminder '{remote_task_id}' not found in '{list_id}'"
            ))
        })?;

        let existing_due = unsafe { reminder.dueDateComponents() }
            .and_then(|comps| extract_due_spec(&comps))
            .and_then(|spec| spec.to_schedule(local_tz).ok())
            .unwrap_or(TaskSchedule::Unscheduled);
        let due_changed = !schedules_due_equivalent(&existing_due, &task.schedule, local_tz);

        apply_fields(&reminder, task);
        apply_due_components(&reminder, &task.schedule);

        let now = Utc::now();
        let existing_alarms = collect_alarms(&reminder);
        let mut preserved_any = false;
        for alarm in existing_alarms {
            let abs_dt = unsafe { alarm.absoluteDate() }.and_then(|d| nsdate_to_datetime(&d));
            if should_preserve_existing_alarm(
                snooze_sync_mode,
                due_changed,
                task.completed,
                suppress_alarm,
                abs_dt,
                now,
            ) {
                preserved_any = true;
            } else {
                unsafe { reminder.removeAlarm(&alarm) };
            }
        }

        if !preserved_any
            && let Some(alarm_dt) = plan_alarm_date(&task.schedule, task.completed, suppress_alarm)
        {
            let alarm = unsafe { EKAlarm::alarmWithAbsoluteDate(&datetime_to_nsdate(alarm_dt)) };
            unsafe { reminder.addAlarm(&alarm) };
        }

        save_reminder(store, &reminder, echo_window)?;
        let raw = extract_raw_reminder(&reminder, &fallback_list_id);
        Ok(raw_to_remote_task(raw, snooze_sync_mode, local_tz))
    }

    fn set_completed(
        store: &EKEventStore,
        list_id: &str,
        remote_task_id: &str,
        completed: bool,
        snooze_sync_mode: SnoozeSyncMode,
        local_tz: &str,
        echo_window: &EchoWindow,
    ) -> Result<RemoteTask> {
        let cal = require_calendar(store, list_id)?;
        let fallback_list_id = unsafe { cal.calendarIdentifier() }.to_string();
        let reminder = find_reminder(store, &cal, remote_task_id).ok_or_else(|| {
            TaskTwineError::NotFound(format!(
                "reminder '{remote_task_id}' not found in '{list_id}'"
            ))
        })?;

        unsafe { reminder.setCompleted(completed) };
        if completed {
            for alarm in collect_alarms(&reminder) {
                unsafe { reminder.removeAlarm(&alarm) };
            }
        }
        save_reminder(store, &reminder, echo_window)?;
        let raw = extract_raw_reminder(&reminder, &fallback_list_id);
        Ok(raw_to_remote_task(raw, snooze_sync_mode, local_tz))
    }

    fn delete_task(
        store: &EKEventStore,
        list_id: &str,
        remote_task_id: &str,
        echo_window: &EchoWindow,
    ) -> Result<()> {
        let cal = require_calendar(store, list_id)?;
        let reminder = find_reminder(store, &cal, remote_task_id).ok_or_else(|| {
            TaskTwineError::NotFound(format!(
                "reminder '{remote_task_id}' not found in '{list_id}'"
            ))
        })?;

        echo_window.record_write();
        let remove_res = unsafe { store.removeReminder_commit_error(&reminder, true) };
        echo_window.record_write();
        remove_res.map_err(|err| {
            provider_error(format!(
                "failed to remove reminder '{remote_task_id}': {}",
                nserror_message(&err)
            ))
        })
    }

    fn save_reminder(
        store: &EKEventStore,
        reminder: &EKReminder,
        echo_window: &EchoWindow,
    ) -> Result<()> {
        echo_window.record_write();
        let save_res = unsafe { store.saveReminder_commit_error(reminder, true) };
        echo_window.record_write();
        save_res.map_err(|err| {
            provider_error(format!(
                "failed to save reminder: {}",
                nserror_message(&err)
            ))
        })
    }

    fn apply_fields(reminder: &EKReminder, task: &CanonicalTask) {
        let title = NSString::from_str(&task.title);
        unsafe { reminder.setTitle(Some(&title)) };

        match task.notes.as_deref().filter(|n| !n.is_empty()) {
            Some(notes) => {
                let ns_notes = NSString::from_str(notes);
                unsafe { reminder.setNotes(Some(&ns_notes)) };
            }
            None => unsafe { reminder.setNotes(None) },
        }

        let priority = match task.priority {
            None | Some(0) => 0usize,
            Some(p) => usize::from(p.clamp(1, 9)),
        };
        unsafe { reminder.setPriority(priority) };

        unsafe { reminder.setCompleted(task.completed) };
        if task.completed
            && let Some(completed_at) = task.completed_at
        {
            let ns_date = datetime_to_nsdate(completed_at);
            unsafe { reminder.setCompletionDate(Some(&ns_date)) };
        }
    }

    fn apply_due_components(reminder: &EKReminder, schedule: &TaskSchedule) {
        let Some(spec) = DueComponentsSpec::from_schedule(schedule) else {
            unsafe { reminder.setDueDateComponents(None) };
            return;
        };

        let comps = NSDateComponents::new();
        // SAFETY: Foundation constant NSCalendarIdentifierGregorian is always valid.
        let greg_id = unsafe { NSCalendarIdentifierGregorian };
        if let Some(gregorian) = NSCalendar::calendarWithIdentifier(greg_id) {
            comps.setCalendar(Some(&gregorian));
        }
        comps.setYear(spec.year as isize);
        comps.setMonth(spec.month as isize);
        comps.setDay(spec.day as isize);

        if let (Some(hour), Some(minute), Some(second)) = (spec.hour, spec.minute, spec.second) {
            comps.setHour(hour as isize);
            comps.setMinute(minute as isize);
            comps.setSecond(second as isize);
            if let Some(tz_name) = spec.timezone.as_deref() {
                let ns_tz = NSString::from_str(tz_name);
                if let Some(tz) = NSTimeZone::timeZoneWithName(&ns_tz) {
                    comps.setTimeZone(Some(&tz));
                }
            }
        }

        unsafe { reminder.setDueDateComponents(Some(&comps)) };
    }

    fn collect_alarms(reminder: &EKReminder) -> Vec<Retained<EKAlarm>> {
        let Some(alarms) = (unsafe { reminder.alarms() }) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(alarms.count());
        for i in 0..alarms.count() {
            out.push(alarms.objectAtIndex(i));
        }
        out
    }

    fn extract_raw_reminder(reminder: &EKReminder, fallback_list_id: &str) -> RawReminder {
        let remote_id = unsafe { reminder.calendarItemExternalIdentifier() }
            .filter(|id| id.length() > 0)
            .unwrap_or_else(|| unsafe { reminder.calendarItemIdentifier() })
            .to_string();
        let list_id = unsafe { reminder.calendar() }
            .map(|c| unsafe { c.calendarIdentifier() }.to_string())
            .unwrap_or_else(|| fallback_list_id.to_string());
        let title = unsafe { reminder.title() }.to_string();
        let notes = unsafe { reminder.notes() }
            .map(|n| n.to_string())
            .filter(|n| !n.is_empty());
        let completed = unsafe { reminder.isCompleted() };
        let completed_at =
            unsafe { reminder.completionDate() }.and_then(|d| nsdate_to_datetime(&d));
        let due_spec = unsafe { reminder.dueDateComponents() }.and_then(|c| extract_due_spec(&c));

        let mut alarm_absolute_dates = Vec::new();
        if let Some(alarms) = unsafe { reminder.alarms() } {
            for i in 0..alarms.count() {
                let alarm = alarms.objectAtIndex(i);
                if let Some(date) = unsafe { alarm.absoluteDate() }
                    && let Some(dt) = nsdate_to_datetime(&date)
                {
                    alarm_absolute_dates.push(dt);
                }
            }
        }

        let raw_priority = unsafe { reminder.priority() };
        let priority = if (1..=9).contains(&raw_priority) {
            Some(raw_priority as u8)
        } else {
            None
        };
        let modified_at =
            unsafe { reminder.lastModifiedDate() }.and_then(|d| nsdate_to_datetime(&d));

        RawReminder {
            remote_id,
            list_id,
            title,
            notes,
            completed,
            completed_at,
            due_spec,
            alarm_absolute_dates,
            priority,
            modified_at,
        }
    }

    fn raw_to_remote_task(
        raw: RawReminder,
        snooze_sync_mode: SnoozeSyncMode,
        local_tz: &str,
    ) -> RemoteTask {
        let due_schedule = raw
            .due_spec
            .and_then(|spec| spec.to_schedule(local_tz).ok())
            .unwrap_or(TaskSchedule::Unscheduled);
        let (schedule, _was_snoozed) = resolve_effective_schedule(
            &due_schedule,
            &raw.alarm_absolute_dates,
            raw.completed,
            snooze_sync_mode,
            local_tz,
        );

        RemoteTask {
            remote_id: raw.remote_id,
            list_id: raw.list_id,
            title: raw.title,
            notes: raw.notes,
            completed: raw.completed,
            completed_at: raw.completed_at,
            schedule,
            deadline_date: None,
            recurrence: None,
            starred: false,
            priority: raw.priority,
            remote_parent_id: None,
            position: None,
            link: None,
            modified_at: raw.modified_at,
            deleted: false,
        }
    }

    fn extract_due_spec(comps: &NSDateComponents) -> Option<DueComponentsSpec> {
        let year = comps.year();
        let month = comps.month();
        let day = comps.day();
        if year == NSDateComponentUndefined
            || month == NSDateComponentUndefined
            || day == NSDateComponentUndefined
            || month <= 0
            || day <= 0
        {
            return None;
        }

        let opt_u32 = |v: isize| -> Option<u32> {
            (v != NSDateComponentUndefined && v >= 0).then_some(v as u32)
        };

        Some(DueComponentsSpec {
            year: year as i32,
            month: month as u32,
            day: day as u32,
            hour: opt_u32(comps.hour()),
            minute: opt_u32(comps.minute()),
            second: opt_u32(comps.second()),
            timezone: comps.timeZone().map(|tz| tz.name().to_string()),
        })
    }

    fn datetime_to_nsdate(dt: DateTime<Utc>) -> Retained<NSDate> {
        let secs = dt.timestamp() as f64 + f64::from(dt.timestamp_subsec_nanos()) * 1e-9;
        NSDate::dateWithTimeIntervalSince1970(secs)
    }

    fn nsdate_to_datetime(date: &NSDate) -> Option<DateTime<Utc>> {
        let secs = date.timeIntervalSince1970();
        if !secs.is_finite() {
            return None;
        }
        DateTime::from_timestamp(secs.round() as i64, 0)
    }

    fn local_timezone_name() -> String {
        NSTimeZone::localTimeZone().name().to_string()
    }

    fn nserror_message(err: &NSError) -> String {
        err.localizedDescription().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, hh, mm, ss).unwrap()
    }

    #[test]
    fn echo_window_tracks_elapsed_duration_deterministically() {
        let echo = EchoWindow::new();
        let t0 = Instant::now();
        assert!(!echo.is_within_at(t0, Duration::from_secs(5)));
        assert!(echo.last_write_at().is_none());

        echo.record_write_at(t0);
        assert_eq!(echo.last_write_at(), Some(t0));
        assert!(echo.is_within_at(t0, Duration::from_secs(5)));
        assert!(echo.is_within_at(t0 + Duration::from_millis(4999), Duration::from_secs(5)));
        assert!(!echo.is_within_at(t0 + Duration::from_secs(5), Duration::from_secs(5)));
        assert!(!echo.is_within_at(t0, Duration::ZERO));
    }

    #[test]
    fn due_components_spec_round_trips_all_schedule_variants() {
        assert_eq!(
            DueComponentsSpec::from_schedule(&TaskSchedule::Unscheduled),
            None
        );

        let all_day = TaskSchedule::AllDay {
            date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
        };
        let all_day_spec = DueComponentsSpec::from_schedule(&all_day).unwrap();
        assert_eq!(all_day_spec.hour, None);
        assert_eq!(all_day_spec.minute, None);
        assert_eq!(all_day_spec.second, None);
        assert_eq!(all_day_spec.timezone, None);
        assert_eq!(all_day_spec.to_schedule("Europe/Berlin").unwrap(), all_day);

        let timed = TaskSchedule::Timed {
            date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
            time: NaiveTime::from_hms_opt(14, 30, 15).unwrap(),
            timezone: "America/New_York".to_string(),
        };
        let timed_spec = DueComponentsSpec::from_schedule(&timed).unwrap();
        assert_eq!(timed_spec.timezone.as_deref(), Some("America/New_York"));
        assert_eq!(timed_spec.to_schedule("Europe/Berlin").unwrap(), timed);

        let floating_timed = DueComponentsSpec {
            year: 2026,
            month: 12,
            day: 25,
            hour: Some(9),
            minute: Some(0),
            second: None,
            timezone: None,
        };
        assert_eq!(
            floating_timed.to_schedule("Europe/Berlin").unwrap(),
            TaskSchedule::Timed {
                date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
                time: NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
                timezone: "Europe/Berlin".to_string(),
            }
        );

        let invalid_tz_spec = DueComponentsSpec {
            timezone: Some("Invalid/Zone".to_string()),
            ..floating_timed
        };
        assert_eq!(
            invalid_tz_spec.to_schedule("Not/AZone").unwrap(),
            TaskSchedule::Timed {
                date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
                time: NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
                timezone: "UTC".to_string(),
            }
        );
    }

    #[test]
    fn plan_alarm_date_only_for_open_unsuppressed_timed_tasks() {
        let timed = TaskSchedule::Timed {
            date: NaiveDate::from_ymd_opt(2026, 7, 1).unwrap(),
            time: NaiveTime::from_hms_opt(12, 0, 0).unwrap(),
            timezone: "America/New_York".to_string(),
        };
        assert_eq!(
            plan_alarm_date(&timed, false, false),
            Some(utc(2026, 7, 1, 16, 0, 0))
        );
        assert_eq!(plan_alarm_date(&timed, true, false), None);
        assert_eq!(plan_alarm_date(&timed, false, true), None);

        let all_day = TaskSchedule::AllDay {
            date: NaiveDate::from_ymd_opt(2026, 7, 1).unwrap(),
        };
        assert_eq!(plan_alarm_date(&all_day, false, false), None);
        assert_eq!(
            plan_alarm_date(&TaskSchedule::Unscheduled, false, false),
            None
        );
    }

    #[test]
    fn resolve_effective_schedule_handles_all_snooze_scenarios() {
        let due = TaskSchedule::Timed {
            date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
            time: NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
            timezone: "UTC".to_string(),
        };

        // 1. Equal alarm does not trigger snooze.
        assert_eq!(
            resolve_effective_schedule(
                &due,
                &[utc(2026, 12, 25, 10, 0, 0)],
                false,
                SnoozeSyncMode::Reschedule,
                "UTC"
            ),
            (due.clone(), false)
        );

        // 2. Advance alarm (< due) does not trigger snooze.
        assert_eq!(
            resolve_effective_schedule(
                &due,
                &[utc(2026, 12, 25, 9, 45, 0)],
                false,
                SnoozeSyncMode::Reschedule,
                "UTC"
            ),
            (due.clone(), false)
        );

        // 3. Snooze +1h updates effective schedule.
        assert_eq!(
            resolve_effective_schedule(
                &due,
                &[utc(2026, 12, 25, 11, 0, 0)],
                false,
                SnoozeSyncMode::Reschedule,
                "UTC"
            ),
            (
                TaskSchedule::Timed {
                    date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
                    time: NaiveTime::from_hms_opt(11, 0, 0).unwrap(),
                    timezone: "UTC".to_string(),
                },
                true
            )
        );

        // 4. Multiple alarms pick the maximum timestamp.
        assert_eq!(
            resolve_effective_schedule(
                &due,
                &[
                    utc(2026, 12, 25, 9, 30, 0),
                    utc(2026, 12, 25, 12, 15, 0),
                    utc(2026, 12, 25, 10, 30, 0),
                ],
                false,
                SnoozeSyncMode::Reschedule,
                "UTC"
            ),
            (
                TaskSchedule::Timed {
                    date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
                    time: NaiveTime::from_hms_opt(12, 15, 0).unwrap(),
                    timezone: "UTC".to_string(),
                },
                true
            )
        );

        // 5. All-day task with an absolute alarm converts into local timed schedule.
        let all_day = TaskSchedule::AllDay {
            date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
        };
        assert_eq!(
            resolve_effective_schedule(
                &all_day,
                &[utc(2026, 12, 25, 15, 0, 0)],
                false,
                SnoozeSyncMode::Reschedule,
                "Europe/Berlin"
            ),
            (
                TaskSchedule::Timed {
                    date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
                    time: NaiveTime::from_hms_opt(16, 0, 0).unwrap(),
                    timezone: "Europe/Berlin".to_string(),
                },
                true
            )
        );

        // 6. LocalOnly ignores snooze alarms.
        assert_eq!(
            resolve_effective_schedule(
                &due,
                &[utc(2026, 12, 25, 11, 0, 0)],
                false,
                SnoozeSyncMode::LocalOnly,
                "UTC"
            ),
            (due.clone(), false)
        );

        // 7. Completed task ignores alarms even in Reschedule mode.
        assert_eq!(
            resolve_effective_schedule(
                &due,
                &[utc(2026, 12, 25, 11, 0, 0)],
                true,
                SnoozeSyncMode::Reschedule,
                "UTC"
            ),
            (due, false)
        );
    }

    #[test]
    fn should_preserve_existing_alarm_respects_mode_due_change_completion_and_time() {
        let now = utc(2026, 12, 25, 10, 0, 0);
        let future = Some(utc(2026, 12, 25, 11, 0, 0));
        let past = Some(utc(2026, 12, 25, 9, 0, 0));

        assert!(should_preserve_existing_alarm(
            SnoozeSyncMode::LocalOnly,
            false,
            false,
            false,
            future,
            now
        ));
        assert!(!should_preserve_existing_alarm(
            SnoozeSyncMode::LocalOnly,
            false,
            true,
            false,
            future,
            now
        ));
        assert!(!should_preserve_existing_alarm(
            SnoozeSyncMode::LocalOnly,
            false,
            false,
            true,
            future,
            now
        ));
        assert!(!should_preserve_existing_alarm(
            SnoozeSyncMode::LocalOnly,
            false,
            false,
            false,
            past,
            now
        ));
        assert!(!should_preserve_existing_alarm(
            SnoozeSyncMode::LocalOnly,
            true,
            false,
            false,
            future,
            now
        ));
        assert!(!should_preserve_existing_alarm(
            SnoozeSyncMode::Reschedule,
            false,
            false,
            false,
            future,
            now
        ));
        assert!(!should_preserve_existing_alarm(
            SnoozeSyncMode::LocalOnly,
            false,
            false,
            false,
            None,
            now
        ));
    }

    #[test]
    fn schedules_due_equivalent_compares_timed_instants() {
        let utc_due = TaskSchedule::Timed {
            date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
            time: NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
            timezone: "UTC".to_string(),
        };
        let gmt_due = TaskSchedule::Timed {
            date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
            time: NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
            timezone: "GMT".to_string(),
        };
        let berlin_same_instant = TaskSchedule::Timed {
            date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
            time: NaiveTime::from_hms_opt(11, 0, 0).unwrap(),
            timezone: "Europe/Berlin".to_string(),
        };
        let berlin_same_wall = TaskSchedule::Timed {
            date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
            time: NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
            timezone: "Europe/Berlin".to_string(),
        };
        assert!(schedules_due_equivalent(&utc_due, &gmt_due, "UTC"));
        assert!(schedules_due_equivalent(
            &utc_due,
            &berlin_same_instant,
            "UTC"
        ));
        assert!(!schedules_due_equivalent(
            &utc_due,
            &berlin_same_wall,
            "UTC"
        ));
        assert!(schedules_due_equivalent(
            &TaskSchedule::Unscheduled,
            &TaskSchedule::Unscheduled,
            "UTC"
        ));
        assert!(!schedules_due_equivalent(
            &utc_due,
            &TaskSchedule::AllDay {
                date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap()
            },
            "UTC"
        ));
    }

    #[test]
    fn provider_identity_and_off_mode_do_not_touch_eventkit() {
        let provider =
            AppleRemindersProvider::new(SubtasksSqliteMode::Off, SnoozeSyncMode::Reschedule);
        assert_eq!(provider.id(), "apple");
        assert_eq!(provider.kind(), ProviderKind::Apple);
        assert!(!provider.capabilities().subtasks_read);
        assert!(!provider.is_within_echo_window(Duration::from_secs(5)));
    }
}
