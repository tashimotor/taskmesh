//! Apple Reminders provider for TaskMesh.

pub mod eventkit;
pub mod subtasks_sqlite;

pub use eventkit::{
    AppleRemindersProvider, DueComponentsSpec, EchoWindow, SNOOZE_THRESHOLD_SECS, plan_alarm_date,
    resolve_effective_schedule, schedules_due_equivalent, should_preserve_existing_alarm,
};
pub use subtasks_sqlite::{
    SubtaskMapResult, default_reminders_stores_dir, load_subtask_parents, probe_subtasks_available,
};
