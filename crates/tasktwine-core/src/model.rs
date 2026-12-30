//! Canonical task, recurrence, remote record, and synchronization report models.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Datelike, Days, NaiveDate, NaiveTime, Utc, Weekday};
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

    /// Returns a normalized copy with explicit interval, positive `count_limit`, and sorted weekdays.
    pub fn normalized(&self) -> Self {
        let weekly_schedule = self.weekly_schedule.as_ref().map(|w| {
            let mut days_of_week = w.days_of_week.clone();
            days_of_week.sort();
            days_of_week.dedup();
            WeeklySchedule { days_of_week }
        });
        Self {
            interval: Some(self.effective_interval()),
            count_limit: self.count_limit.filter(|&c| c > 0),
            end_date: self.end_date,
            daily_schedule: self.daily_schedule.clone(),
            weekly_schedule,
            monthly_schedule: self.monthly_schedule.clone(),
            yearly_schedule: self.yearly_schedule.clone(),
        }
    }

    /// Returns `true` when both rules share the same interval and schedule pattern, ignoring end bounds.
    pub fn same_series_pattern(&self, other: &Self) -> bool {
        let lhs = self.normalized();
        let rhs = other.normalized();
        lhs.interval == rhs.interval
            && lhs.daily_schedule == rhs.daily_schedule
            && lhs.weekly_schedule == rhs.weekly_schedule
            && lhs.monthly_schedule == rhs.monthly_schedule
            && lhs.yearly_schedule == rhs.yearly_schedule
    }

    /// Computes the next occurrence date strictly after `from`, respecting `end_date`.
    pub fn next_occurrence_date(&self, from: NaiveDate) -> Option<NaiveDate> {
        self.next_occurrence_dates(from).into_iter().next()
    }

    /// Computes candidate next occurrence dates strictly after `from`, respecting `end_date`.
    ///
    /// For weekly rules with `interval > 1`, both Monday-start and Sunday-start week boundaries
    /// are included so rollover matching agrees across providers using different `WKST` defaults.
    pub fn next_occurrence_dates(&self, from: NaiveDate) -> Vec<NaiveDate> {
        if self.validate().is_err() {
            return Vec::new();
        }
        let interval = self.effective_interval();
        let mut candidates = Vec::new();

        if self.daily_schedule.is_some() {
            if let Some(next) = from.checked_add_days(Days::new(u64::from(interval))) {
                candidates.push(next);
            }
        } else if let Some(weekly) = &self.weekly_schedule {
            if weekly.days_of_week.is_empty() {
                if let Some(next) = from.checked_add_days(Days::new(u64::from(interval) * 7)) {
                    candidates.push(next);
                }
            } else {
                let mut days = weekly.days_of_week.clone();
                days.sort();
                days.dedup();
                if let Some(next) = next_weekly_date(from, interval, &days, true) {
                    candidates.push(next);
                }
                if interval > 1
                    && let Some(next_sun) = next_weekly_date(from, interval, &days, false)
                    && !candidates.contains(&next_sun)
                {
                    candidates.push(next_sun);
                }
            }
        } else if let Some(monthly) = &self.monthly_schedule {
            if let Some(next) = next_monthly_date(from, interval, monthly) {
                candidates.push(next);
            }
        } else if self.yearly_schedule.is_some()
            && let Ok(years) = i32::try_from(interval)
            && let Some(new_year) = from.year().checked_add(years)
        {
            let day = from.day().min(days_in_month(new_year, from.month()));
            if let Some(next) = NaiveDate::from_ymd_opt(new_year, from.month(), day) {
                candidates.push(next);
            }
        }

        if let Some(end_date) = self.end_date {
            candidates.retain(|&date| date <= end_date);
        }
        candidates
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

impl DayOfWeek {
    fn to_chrono_weekday(self) -> Weekday {
        match self {
            Self::Monday => Weekday::Mon,
            Self::Tuesday => Weekday::Tue,
            Self::Wednesday => Weekday::Wed,
            Self::Thursday => Weekday::Thu,
            Self::Friday => Weekday::Fri,
            Self::Saturday => Weekday::Sat,
            Self::Sunday => Weekday::Sun,
        }
    }
}

fn next_weekly_date(
    from: NaiveDate,
    interval: u32,
    days: &[DayOfWeek],
    monday_start: bool,
) -> Option<NaiveDate> {
    let day_offset = |w: Weekday| -> u32 {
        if monday_start {
            w.num_days_from_monday()
        } else {
            w.num_days_from_sunday()
        }
    };
    let from_offset = day_offset(from.weekday());
    let week_start = from.checked_sub_days(Days::new(u64::from(from_offset)))?;

    let mut offsets: Vec<u32> = days
        .iter()
        .map(|d| day_offset(d.to_chrono_weekday()))
        .collect();
    offsets.sort_unstable();
    offsets.dedup();

    if let Some(&next_offset) = offsets.iter().find(|&&off| off > from_offset) {
        return week_start.checked_add_days(Days::new(u64::from(next_offset)));
    }
    let first_offset = *offsets.first()?;
    let total_days = u64::from(interval)
        .checked_mul(7)?
        .checked_add(u64::from(first_offset))?;
    week_start.checked_add_days(Days::new(total_days))
}

fn next_monthly_date(
    from: NaiveDate,
    interval: u32,
    monthly: &MonthlySchedule,
) -> Option<NaiveDate> {
    let (mut year, mut month) = (from.year(), from.month());
    match (monthly.day_of_month, &monthly.monthly_day_of_week) {
        (Some(day_spec), None) => {
            (year, month) = add_months(year, month, interval)?;
            let last_day = days_in_month(year, month);
            let target_day = if day_spec == -1 {
                last_day
            } else {
                u32::try_from(day_spec).ok()?.min(last_day)
            };
            NaiveDate::from_ymd_opt(year, month, target_day)
        }
        (None, Some(ordinal)) => {
            let target_weekday = ordinal.day_of_week.to_chrono_weekday();
            for _ in 0..12 {
                (year, month) = add_months(year, month, interval)?;
                let last_day = days_in_month(year, month);
                let matching: Vec<NaiveDate> = (1..=last_day)
                    .filter_map(|d| NaiveDate::from_ymd_opt(year, month, d))
                    .filter(|d| d.weekday() == target_weekday)
                    .collect();
                let picked = if ordinal.week_of_month == -1 {
                    matching.last().copied()
                } else if ordinal.week_of_month >= 1 {
                    matching.get((ordinal.week_of_month - 1) as usize).copied()
                } else {
                    None
                };
                if picked.is_some() {
                    return picked;
                }
            }
            None
        }
        _ => None,
    }
}

fn add_months(year: i32, month: u32, add: u32) -> Option<(i32, u32)> {
    let total = i64::from(year) * 12 + i64::from(month - 1) + i64::from(add);
    let new_year = i32::try_from(total.div_euclid(12)).ok()?;
    let new_month = u32::try_from(total.rem_euclid(12) + 1).ok()?;
    Some((new_year, new_month))
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let next = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)
    };
    next.and_then(|d| d.pred_opt()).map_or(28, |d| d.day())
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

    #[test]
    fn recurrence_rule_normalizes_and_matches_series_pattern() {
        let a = RecurrenceRule {
            interval: None,
            count_limit: Some(0),
            end_date: NaiveDate::from_ymd_opt(2027, 1, 11),
            weekly_schedule: Some(WeeklySchedule {
                days_of_week: vec![DayOfWeek::Friday, DayOfWeek::Monday, DayOfWeek::Friday],
            }),
            ..Default::default()
        };
        let b = RecurrenceRule {
            interval: Some(1),
            count_limit: Some(5),
            end_date: NaiveDate::from_ymd_opt(2027, 2, 1),
            weekly_schedule: Some(WeeklySchedule {
                days_of_week: vec![DayOfWeek::Monday, DayOfWeek::Friday],
            }),
            ..Default::default()
        };
        let norm_a = a.normalized();
        assert_eq!(norm_a.interval, Some(1));
        assert_eq!(norm_a.count_limit, None);
        assert_eq!(
            norm_a.weekly_schedule.unwrap().days_of_week,
            vec![DayOfWeek::Monday, DayOfWeek::Friday]
        );
        assert!(a.same_series_pattern(&b));

        let c = RecurrenceRule {
            interval: Some(2),
            weekly_schedule: b.weekly_schedule.clone(),
            ..Default::default()
        };
        assert!(!a.same_series_pattern(&c));
    }

    #[test]
    fn recurrence_rule_computes_next_occurrence_dates() {
        let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();

        let daily = RecurrenceRule {
            interval: Some(1),
            end_date: Some(d(2027, 1, 11)),
            daily_schedule: Some(DailySchedule {}),
            ..Default::default()
        };
        assert_eq!(
            daily.next_occurrence_date(d(2026, 12, 31)),
            Some(d(2027, 1, 1))
        );
        assert_eq!(
            daily.next_occurrence_date(d(2027, 1, 10)),
            Some(d(2027, 1, 11))
        );
        assert_eq!(daily.next_occurrence_date(d(2027, 1, 11)), None);

        let weekly_empty = RecurrenceRule {
            interval: Some(2),
            weekly_schedule: Some(WeeklySchedule::default()),
            ..Default::default()
        };
        assert_eq!(
            weekly_empty.next_occurrence_date(d(2026, 12, 31)),
            Some(d(2027, 1, 14))
        );

        let weekly_multi = RecurrenceRule {
            interval: Some(1),
            weekly_schedule: Some(WeeklySchedule {
                days_of_week: vec![DayOfWeek::Friday, DayOfWeek::Monday],
            }),
            ..Default::default()
        };
        // 2026-12-28 is Monday, 2027-01-01 is Friday.
        assert_eq!(
            weekly_multi.next_occurrence_date(d(2026, 12, 28)),
            Some(d(2027, 1, 1))
        );
        assert_eq!(
            weekly_multi.next_occurrence_date(d(2027, 1, 1)),
            Some(d(2027, 1, 4))
        );

        let weekly_biweekly = RecurrenceRule {
            interval: Some(2),
            weekly_schedule: Some(WeeklySchedule {
                days_of_week: vec![DayOfWeek::Sunday, DayOfWeek::Tuesday],
            }),
            ..Default::default()
        };
        // 2027-01-03 is Sunday: Monday-start jumps to 2027-01-12, Sunday-start picks 2027-01-05.
        assert_eq!(
            weekly_biweekly.next_occurrence_dates(d(2027, 1, 3)),
            vec![d(2027, 1, 12), d(2027, 1, 5)]
        );

        let monthly_clamp = RecurrenceRule {
            interval: Some(1),
            monthly_schedule: Some(MonthlySchedule {
                day_of_month: Some(31),
                monthly_day_of_week: None,
            }),
            ..Default::default()
        };
        assert_eq!(
            monthly_clamp.next_occurrence_date(d(2027, 1, 31)),
            Some(d(2027, 2, 28))
        );

        let monthly_last = RecurrenceRule {
            interval: Some(1),
            monthly_schedule: Some(MonthlySchedule {
                day_of_month: Some(-1),
                monthly_day_of_week: None,
            }),
            ..Default::default()
        };
        assert_eq!(
            monthly_last.next_occurrence_date(d(2028, 1, 31)),
            Some(d(2028, 2, 29))
        );

        let second_tue = RecurrenceRule {
            interval: Some(1),
            monthly_schedule: Some(MonthlySchedule {
                day_of_month: None,
                monthly_day_of_week: Some(MonthlyDayOfWeek {
                    week_of_month: 2,
                    day_of_week: DayOfWeek::Tuesday,
                }),
            }),
            ..Default::default()
        };
        assert_eq!(
            second_tue.next_occurrence_date(d(2026, 12, 8)),
            Some(d(2027, 1, 12))
        );

        let last_fri = RecurrenceRule {
            interval: Some(1),
            monthly_schedule: Some(MonthlySchedule {
                day_of_month: None,
                monthly_day_of_week: Some(MonthlyDayOfWeek {
                    week_of_month: -1,
                    day_of_week: DayOfWeek::Friday,
                }),
            }),
            ..Default::default()
        };
        assert_eq!(
            last_fri.next_occurrence_date(d(2026, 12, 25)),
            Some(d(2027, 1, 29))
        );

        let yearly = RecurrenceRule {
            interval: Some(1),
            yearly_schedule: Some(YearlySchedule {}),
            ..Default::default()
        };
        assert_eq!(
            yearly.next_occurrence_date(d(2028, 2, 29)),
            Some(d(2029, 2, 28))
        );
    }
}
