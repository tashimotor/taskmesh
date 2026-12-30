//! Apple Reminders provider for TaskTwine.

pub mod eventkit;
pub mod subtasks_sqlite;

pub use eventkit::{
    AppleRecurrenceDayOfWeek, AppleRecurrenceFrequency, AppleRemindersProvider, DueComponentsSpec,
    EchoWindow, RecurrenceRuleSpec, RemindersAuthStatus, SNOOZE_THRESHOLD_SECS, plan_alarm_date,
    reminders_authorization_status, resolve_effective_schedule, schedules_due_equivalent,
    should_preserve_existing_alarm,
};
pub use subtasks_sqlite::{
    SubtaskMapResult, SubtasksProbeStatus, default_reminders_stores_dir, load_subtask_parents,
    probe_subtasks_available, probe_subtasks_status,
};
