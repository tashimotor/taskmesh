//! Canonical task, recurrence, remote record, and synchronization report models.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

use crate::error::{Result, TaskTwineError};

/// Provider-agnostic task representation persisted in SQLite and passed to providers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalTask {
    pub id: String,
    pub group_id: String,
    pub title: String,
    pub notes: Option<String>,
    pub completed: bool,
    pub completed_at: Option<DateTime<Utc>>,
    pub schedule: TaskSchedule,
    pub deadline_date: Option<NaiveDate>,
    pub recurrence: Option<RecurrenceRule>,
    pub starred: bool,
    pub priority: Option<u8>,
    pub parent_id: Option<String>,
    pub position: Option<String>,
    pub modified_at: Option<DateTime<Utc>>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Due schedule attached to a task.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskSchedule {
    #[default]
    Unscheduled,
    AllDay {
        date: NaiveDate,
    },
    Timed {
        date: NaiveDate,
        time: NaiveTime,
        timezone: String,
    },
}

impl TaskSchedule {
    /// Validates that timed schedules reference a recognized IANA timezone.
    pub fn validate(&self) -> Result<()> {
        if let Self::Timed { timezone, .. } = self {
            timezone.parse::<Tz>().map_err(|_| {
                TaskTwineError::Validation(format!("invalid IANA timezone: '{timezone}'"))
            })?;
        }
        Ok(())
    }
}

/// Day of week values matching Google Tasks MCP recurrence payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DayOfWeek {
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday,
}

/// Daily recurrence marker payload.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailySchedule {}

/// Weekly recurrence payload specifying active weekdays.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WeeklySchedule {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub days_of_week: Vec<DayOfWeek>,
}

/// Ordinal weekday within a month (for example, `1` for first Monday or `-1` for last Friday).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonthlyDayOfWeek {
    pub week_of_month: i8,
    pub day_of_week: DayOfWeek,
}

/// Monthly recurrence payload targeting either a calendar day or an ordinal weekday.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonthlySchedule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub day_of_month: Option<i8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monthly_day_of_week: Option<MonthlyDayOfWeek>,
}

/// Yearly recurrence marker payload.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct YearlySchedule {}

/// Structured recurrence rule aligned with the Google Tasks MCP schema.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecurrenceRule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count_limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_date: Option<NaiveDate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_schedule: Option<DailySchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_schedule: Option<WeeklySchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monthly_schedule: Option<MonthlySchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yearly_schedule: Option<YearlySchedule>,
}

impl RecurrenceRule {
    /// Returns the explicit interval or `1` when omitted.
    pub fn effective_interval(&self) -> u32 {
        self.interval.unwrap_or(1)
    }

    /// Validates that exactly one schedule variant is populated and numeric bounds are sane.
    pub fn validate(&self) -> Result<()> {
        if self.interval == Some(0) {
            return Err(TaskTwineError::Validation(
                "recurrence interval must be at least 1".to_string(),
            ));
        }
        let schedule_count = usize::from(self.daily_schedule.is_some())
            + usize::from(self.weekly_schedule.is_some())
            + usize::from(self.monthly_schedule.is_some())
            + usize::from(self.yearly_schedule.is_some());
        if schedule_count != 1 {
            return Err(TaskTwineError::Validation(
                "recurrence rule must specify exactly one schedule variant".to_string(),
            ));
        }
        if let Some(monthly) = &self.monthly_schedule {
            match (monthly.day_of_month, &monthly.monthly_day_of_week) {
                (Some(day), None) => {
                    if !((1..=31).contains(&day) || day == -1) {
                        return Err(TaskTwineError::Validation(format!(
                            "invalid day_of_month: {day}"
                        )));
                    }
                }
                (None, Some(ordinal)) => {
                    if !((1..=5).contains(&ordinal.week_of_month) || ordinal.week_of_month == -1) {
                        return Err(TaskTwineError::Validation(format!(
                            "invalid week_of_month: {}",
                            ordinal.week_of_month
                        )));
                    }
                }
                _ => {
                    return Err(TaskTwineError::Validation(
                        "monthly_schedule must specify exactly one of day_of_month or monthly_day_of_week"
                            .to_string(),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Remote task list or reminder container reported by a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteList {
    pub id: String,
    pub title: String,
    pub is_default: bool,
}

/// Task record fetched from or written to a remote provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteTask {
    pub remote_id: String,
    pub list_id: String,
    pub title: String,
    pub notes: Option<String>,
    pub completed: bool,
    pub completed_at: Option<DateTime<Utc>>,
    pub schedule: TaskSchedule,
    pub deadline_date: Option<NaiveDate>,
    pub recurrence: Option<RecurrenceRule>,
    pub starred: bool,
    pub priority: Option<u8>,
    pub remote_parent_id: Option<String>,
    pub position: Option<String>,
    pub link: Option<String>,
    pub modified_at: Option<DateTime<Utc>>,
    pub deleted: bool,
}

/// Cause that initiated a synchronization run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    Manual,
    Poll,
    FullReconcile,
    AppleChanged,
    SystemWake,
}

impl TriggerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Poll => "poll",
            Self::FullReconcile => "full_reconcile",
            Self::AppleChanged => "apple_changed",
            Self::SystemWake => "system_wake",
        }
    }
}

impl fmt::Display for TriggerKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TriggerKind {
    type Err = TaskTwineError;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "manual" => Ok(Self::Manual),
            "poll" => Ok(Self::Poll),
            "full_reconcile" => Ok(Self::FullReconcile),
            "apple_changed" => Ok(Self::AppleChanged),
            "system_wake" => Ok(Self::SystemWake),
            other => Err(TaskTwineError::Validation(format!(
                "unknown trigger kind: '{other}'"
            ))),
        }
    }
}

/// Discrete event recorded during synchronization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SyncEvent {
    RunStarted {
        trigger: TriggerKind,
        group_id: String,
    },
    TaskCreated {
        group_id: String,
        canonical_id: String,
        provider_id: String,
    },
    TaskUpdated {
        group_id: String,
        canonical_id: String,
        provider_id: String,
    },
    TaskCompleted {
        group_id: String,
        canonical_id: String,
        provider_id: String,
        completed: bool,
    },
    TaskDeleted {
        group_id: String,
        canonical_id: String,
        provider_id: String,
    },
    ConflictResolved {
        group_id: String,
        canonical_id: String,
        winner_provider_id: String,
    },
    Warning {
        group_id: String,
        message: String,
    },
    RunFinished {
        trigger: TriggerKind,
        group_id: String,
        success: bool,
    },
}

/// Synchronization outcome for a single group.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupSyncReport {
    pub group_id: String,
    pub created: usize,
    pub updated: usize,
    pub completed: usize,
    pub reopened: usize,
    pub deleted: usize,
    pub conflicts: usize,
    pub skipped: usize,
    pub deletes_blocked: bool,
    pub elicitation_blocked: bool,
    pub warnings: Vec<String>,
    pub events: Vec<SyncEvent>,
}

/// Aggregated synchronization outcome across one or more groups.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReport {
    pub trigger: TriggerKind,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub dry_run: bool,
    pub groups: Vec<GroupSyncReport>,
    pub created: usize,
    pub updated: usize,
    pub completed: usize,
    pub reopened: usize,
    pub deleted: usize,
    pub conflicts: usize,
    pub skipped: usize,
    pub deletes_blocked: bool,
    pub elicitation_blocked: bool,
    pub warnings: Vec<String>,
}

impl SyncReport {
    /// Aggregates counters, guard flags, and warnings from per-group reports.
    pub fn from_groups(
        trigger: TriggerKind,
        started_at: DateTime<Utc>,
        finished_at: DateTime<Utc>,
        dry_run: bool,
        groups: Vec<GroupSyncReport>,
    ) -> Self {
        let mut created = 0;
        let mut updated = 0;
        let mut completed = 0;
        let mut reopened = 0;
        let mut deleted = 0;
        let mut conflicts = 0;
        let mut skipped = 0;
        let mut deletes_blocked = false;
        let mut elicitation_blocked = false;
        let mut warnings = Vec::new();

        for group in &groups {
            created += group.created;
            updated += group.updated;
            completed += group.completed;
            reopened += group.reopened;
            deleted += group.deleted;
            conflicts += group.conflicts;
            skipped += group.skipped;
            deletes_blocked |= group.deletes_blocked;
            elicitation_blocked |= group.elicitation_blocked;
            warnings.extend(group.warnings.iter().cloned());
        }

        Self {
            trigger,
            started_at,
            finished_at,
            dry_run,
            groups,
            created,
            updated,
            completed,
            reopened,
            deleted,
            conflicts,
            skipped,
            deletes_blocked,
            elicitation_blocked,
            warnings,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_schedule_validates_timezone() {
        let valid = TaskSchedule::Timed {
            date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
            time: NaiveTime::from_hms_opt(9, 30, 0).unwrap(),
            timezone: "America/New_York".to_string(),
        };
        assert!(valid.validate().is_ok());

        let invalid = TaskSchedule::Timed {
            date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
            time: NaiveTime::from_hms_opt(9, 30, 0).unwrap(),
            timezone: "Mars/Olympus_Mons".to_string(),
        };
        assert!(invalid.validate().is_err());
        assert!(TaskSchedule::Unscheduled.validate().is_ok());
    }

    #[test]
    fn recurrence_rule_serde_round_trip_and_validation() {
        let rule = RecurrenceRule {
            interval: Some(2),
            count_limit: Some(10),
            end_date: NaiveDate::from_ymd_opt(2027, 6, 1),
            weekly_schedule: Some(WeeklySchedule {
                days_of_week: vec![DayOfWeek::Monday, DayOfWeek::Thursday],
            }),
            ..Default::default()
        };
        assert!(rule.validate().is_ok());
        assert_eq!(rule.effective_interval(), 2);

        let json = serde_json::to_string(&rule).unwrap();
        let decoded: RecurrenceRule = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, rule);

        let monthly = RecurrenceRule {
            monthly_schedule: Some(MonthlySchedule {
                day_of_month: None,
                monthly_day_of_week: Some(MonthlyDayOfWeek {
                    week_of_month: -1,
                    day_of_week: DayOfWeek::Friday,
                }),
            }),
            ..Default::default()
        };
        assert!(monthly.validate().is_ok());
        assert_eq!(monthly.effective_interval(), 1);
        let monthly_json = serde_json::to_string(&monthly).unwrap();
        assert_eq!(
            serde_json::from_str::<RecurrenceRule>(&monthly_json).unwrap(),
            monthly
        );

        let empty = RecurrenceRule::default();
        assert!(empty.validate().is_err());

        let ambiguous = RecurrenceRule {
            daily_schedule: Some(DailySchedule {}),
            yearly_schedule: Some(YearlySchedule {}),
            ..Default::default()
        };
        assert!(ambiguous.validate().is_err());

        let zero_interval = RecurrenceRule {
            interval: Some(0),
            daily_schedule: Some(DailySchedule {}),
            ..Default::default()
        };
        assert!(zero_interval.validate().is_err());

        let both_monthly = RecurrenceRule {
            monthly_schedule: Some(MonthlySchedule {
                day_of_month: Some(15),
                monthly_day_of_week: Some(MonthlyDayOfWeek {
                    week_of_month: 2,
                    day_of_week: DayOfWeek::Tuesday,
                }),
            }),
            ..Default::default()
        };
        assert!(both_monthly.validate().is_err());
    }

    #[test]
    fn trigger_kind_round_trips() {
        for kind in [
            TriggerKind::Manual,
            TriggerKind::Poll,
            TriggerKind::FullReconcile,
            TriggerKind::AppleChanged,
            TriggerKind::SystemWake,
        ] {
            let s = kind.to_string();
            assert_eq!(TriggerKind::from_str(&s).unwrap(), kind);
        }
        assert!(TriggerKind::from_str("unknown").is_err());
    }

    #[test]
    fn sync_report_aggregates_groups() {
        let now = Utc::now();
        let report = SyncReport::from_groups(
            TriggerKind::Manual,
            now,
            now,
            false,
            vec![
                GroupSyncReport {
                    group_id: "personal".to_string(),
                    created: 2,
                    updated: 1,
                    deletes_blocked: true,
                    warnings: vec!["w1".to_string()],
                    ..Default::default()
                },
                GroupSyncReport {
                    group_id: "work".to_string(),
                    completed: 3,
                    reopened: 1,
                    deleted: 1,
                    conflicts: 2,
                    skipped: 4,
                    elicitation_blocked: true,
                    warnings: vec!["w2".to_string()],
                    ..Default::default()
                },
            ],
        );
        assert_eq!(report.created, 2);
        assert_eq!(report.updated, 1);
        assert_eq!(report.completed, 3);
        assert_eq!(report.reopened, 1);
        assert_eq!(report.deleted, 1);
        assert_eq!(report.conflicts, 2);
        assert_eq!(report.skipped, 4);
        assert!(report.deletes_blocked);
        assert!(report.elicitation_blocked);
        assert_eq!(report.warnings, vec!["w1", "w2"]);
    }
}
