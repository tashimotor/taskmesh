//! [`TaskProvider`] implementation backed by the Google Tasks MCP server.

use std::collections::{HashMap, HashSet};
use std::time::{Duration as StdDuration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, Utc, Weekday};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tasktwine_core::config::{DEFAULT_GOOGLE_ACCOUNT, DEFAULT_GOOGLE_LIST, validate_account_name};
use tasktwine_core::error::{Result, TaskTwineError};
use tasktwine_core::model::{
    CanonicalTask, DailySchedule, DayOfWeek, MonthlyDayOfWeek, MonthlySchedule, RecurrenceRule,
    RemoteList, RemoteTask, TaskSchedule, WeeklySchedule, YearlySchedule,
};
use tasktwine_core::provider::{FetchScope, ProviderCapabilities, ProviderKind, TaskProvider};
use tokio::sync::Mutex;

use crate::mcp::McpClient;

const PAGE_SIZE: u32 = 100;
const CONTAINER_CACHE_TTL: StdDuration = StdDuration::from_secs(3600);

#[derive(Debug)]
struct CachedContainers {
    fetched_at: Instant,
    lists: Vec<RemoteList>,
}

/// Returns `true` when `endpoint` targets the restricted `/mcp/v1self` variant without `delete_task`.
pub fn is_v1self_endpoint(endpoint: &str) -> bool {
    endpoint.trim_end_matches('/').ends_with("/v1self")
}

/// Google Tasks provider bound to a single named account profile.
#[derive(Debug)]
pub struct GoogleTasksMcpProvider {
    account: String,
    provider_id: String,
    client: McpClient,
    is_v1self: bool,
    container_cache: Mutex<Option<CachedContainers>>,
}

impl GoogleTasksMcpProvider {
    /// Creates a provider instance identified as `google:<account>`.
    pub fn new(account: impl Into<String>, client: McpClient) -> Result<Self> {
        let account = account.into();
        validate_account_name(&account)?;
        let provider_id = format!("google:{account}");
        let is_v1self = is_v1self_endpoint(client.endpoint());
        Ok(Self {
            account,
            provider_id,
            client,
            is_v1self,
            container_cache: Mutex::new(None),
        })
    }

    /// Creates a provider instance bound to the `"default"` account profile.
    pub fn default_account(client: McpClient) -> Self {
        let is_v1self = is_v1self_endpoint(client.endpoint());
        Self {
            account: DEFAULT_GOOGLE_ACCOUNT.to_string(),
            provider_id: format!("google:{DEFAULT_GOOGLE_ACCOUNT}"),
            client,
            is_v1self,
            container_cache: Mutex::new(None),
        }
    }

    async fn cached_container(&self, name: &str) -> Option<RemoteList> {
        let guard = self.container_cache.lock().await;
        let entry = guard.as_ref()?;
        if entry.fetched_at.elapsed() >= CONTAINER_CACHE_TTL {
            return None;
        }
        find_container_match(&entry.lists, name)
    }

    /// Returns the account profile name associated with this provider.
    pub fn account(&self) -> &str {
        &self.account
    }

    /// Returns the underlying MCP client.
    pub fn client(&self) -> &McpClient {
        &self.client
    }

    async fn fetch_tasks_paginated(&self, list_id: &str, filter: Value) -> Result<Vec<RemoteTask>> {
        let mut tasks = Vec::new();
        let mut page_token: Option<String> = None;
        let mut seen_tokens = HashSet::new();

        loop {
            let mut args = Map::new();
            args.insert("filter".to_string(), filter.clone());
            args.insert("pageSize".to_string(), json!(PAGE_SIZE));
            if let Some(token) = &page_token {
                args.insert("pageToken".to_string(), json!(token));
            }

            let payload = self
                .client
                .call_tool("list_tasks", Value::Object(args))
                .await?;
            let items = match payload.get("tasks") {
                Some(Value::Array(arr)) => arr.as_slice(),
                None | Some(Value::Null) => &[],
                Some(_) => {
                    return Err(TaskTwineError::Provider {
                        provider: self.provider_id.clone(),
                        message: "list_tasks returned a non-array 'tasks' field".to_string(),
                    });
                }
            };

            for item in items {
                tasks.push(parse_remote_task(item, list_id, &self.provider_id)?);
            }

            let next = payload
                .get("nextPageToken")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);

            match next {
                Some(token) => {
                    if !seen_tokens.insert(token.clone()) {
                        return Err(TaskTwineError::Provider {
                            provider: self.provider_id.clone(),
                            message: "list_tasks returned a duplicate nextPageToken".to_string(),
                        });
                    }
                    page_token = Some(token);
                }
                None => break,
            }
        }

        Ok(tasks)
    }
}

#[async_trait]
impl TaskProvider for GoogleTasksMcpProvider {
    fn id(&self) -> &str {
        &self.provider_id
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Google
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            due_time: true,
            recurrence_read: true,
            recurrence_write: true,
            subtasks_read: true,
            subtasks_write: false,
            delete: !self.is_v1self,
            reopen: true,
            starred: true,
            priority: false,
            completed_history: true,
            change_events: false,
        }
    }

    async fn list_containers(&self) -> Result<Vec<RemoteList>> {
        let mut lists = Vec::new();
        let mut page_token: Option<String> = None;
        let mut seen_tokens = HashSet::new();

        loop {
            let mut args = Map::new();
            args.insert("pageSize".to_string(), json!(PAGE_SIZE));
            if let Some(token) = &page_token {
                args.insert("pageToken".to_string(), json!(token));
            }

            let payload = self
                .client
                .call_tool("list_task_lists", Value::Object(args))
                .await?;
            let items = match payload.get("taskLists") {
                Some(Value::Array(arr)) => arr.as_slice(),
                None | Some(Value::Null) => &[],
                Some(_) => {
                    return Err(TaskTwineError::Provider {
                        provider: self.provider_id.clone(),
                        message: "list_task_lists returned a non-array 'taskLists' field"
                            .to_string(),
                    });
                }
            };

            for item in items {
                let id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| TaskTwineError::Provider {
                        provider: self.provider_id.clone(),
                        message: "list_task_lists entry missing 'id'".to_string(),
                    })?;
                let title = item
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                lists.push(RemoteList {
                    id: id.to_string(),
                    title,
                    is_default: id == DEFAULT_GOOGLE_LIST,
                });
            }

            let has_more = payload
                .get("hasMoreItems")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let next = payload
                .get("nextPageToken")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);

            if has_more && let Some(token) = next {
                if !seen_tokens.insert(token.clone()) {
                    return Err(TaskTwineError::Provider {
                        provider: self.provider_id.clone(),
                        message: "list_task_lists returned a duplicate nextPageToken".to_string(),
                    });
                }
                page_token = Some(token);
            } else {
                break;
            }
        }

        *self.container_cache.lock().await = Some(CachedContainers {
            fetched_at: Instant::now(),
            lists: lists.clone(),
        });

        Ok(lists)
    }

    async fn ensure_container(&self, name: &str) -> Result<RemoteList> {
        if let Some(found) = self.cached_container(name).await {
            return Ok(found);
        }
        if name == DEFAULT_GOOGLE_LIST {
            return Ok(RemoteList {
                id: DEFAULT_GOOGLE_LIST.to_string(),
                title: "Default".to_string(),
                is_default: true,
            });
        }
        let lists = self.list_containers().await?;
        if let Some(found) = find_container_match(&lists, name) {
            return Ok(found);
        }
        Err(TaskTwineError::NotFound(format!(
            "Google task list '{name}' not found (Google Tasks MCP does not support creating lists)"
        )))
    }

    async fn fetch_tasks(&self, list_id: &str, scope: FetchScope) -> Result<Vec<RemoteTask>> {
        let combined = match scope {
            FetchScope::Full => {
                let filter = json!({
                    "taskListId": list_id,
                    "state": "ALL",
                    "includeDeleted": false,
                });
                self.fetch_tasks_paginated(list_id, filter).await?
            }
            FetchScope::Incremental { completed_since } => {
                let uncompleted_filter = json!({
                    "taskListId": list_id,
                    "state": "UNCOMPLETED",
                    "includeDeleted": false,
                });
                let mut results = self
                    .fetch_tasks_paginated(list_id, uncompleted_filter)
                    .await?;

                let start_date = (completed_since.date_naive() - Duration::days(1))
                    .format("%Y-%m-%d")
                    .to_string();
                let end_date = (Utc::now().date_naive() + Duration::days(1))
                    .format("%Y-%m-%d")
                    .to_string();
                let completed_filter = json!({
                    "taskListId": list_id,
                    "state": "COMPLETED",
                    "includeDeleted": false,
                    "timeFilter": {
                        "property": "COMPLETED_TIME",
                        "startDate": start_date,
                        "endDate": end_date,
                        "timeZone": "UTC",
                    }
                });
                results.extend(
                    self.fetch_tasks_paginated(list_id, completed_filter)
                        .await?,
                );
                results
            }
        };

        Ok(deduplicate_tasks(combined))
    }

    async fn get_task(&self, list_id: &str, task_id: &str) -> Result<Option<RemoteTask>> {
        let payload = match self
            .client
            .call_tool("get_task", json!({ "taskId": task_id }))
            .await
        {
            Ok(val) => val,
            Err(TaskTwineError::NotFound(_)) => return Ok(None),
            Err(TaskTwineError::Provider { message, .. }) if is_not_found_message(&message) => {
                return Ok(None);
            }
            Err(err) => return Err(err),
        };

        if payload.is_null() {
            return Ok(None);
        }

        let task_obj = unwrap_task_object(&payload);
        Ok(Some(parse_remote_task(
            task_obj,
            list_id,
            &self.provider_id,
        )?))
    }

    async fn create_task(
        &self,
        list_id: &str,
        task: &CanonicalTask,
        _remote_parent_id: Option<&str>,
        _suppress_alarm: bool,
    ) -> Result<RemoteTask> {
        let mut args = Map::new();
        args.insert("taskListId".to_string(), json!(list_id));
        args.insert("title".to_string(), json!(task.title));
        if let Some(notes) = &task.notes {
            args.insert("description".to_string(), json!(notes));
        }
        apply_schedule_fields(&mut args, &task.schedule)?;
        apply_recurrence_and_deadline(
            &mut args,
            effective_google_recurrence(task),
            task.recurrence.is_some(),
            task.deadline_date,
        )?;
        args.insert("starred".to_string(), json!(task.starred));
        // Google Tasks MCP rejects parentTaskId on create_task; subtasks are read-only.

        let payload = self
            .client
            .call_tool("create_task", Value::Object(args))
            .await?;
        parse_remote_task(unwrap_task_object(&payload), list_id, &self.provider_id)
    }

    async fn update_task(
        &self,
        list_id: &str,
        remote_task_id: &str,
        task: &CanonicalTask,
        _remote_parent_id: Option<&str>,
        _suppress_alarm: bool,
    ) -> Result<RemoteTask> {
        self.update_task_in_place(list_id, remote_task_id, task, false, None)
            .await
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
        let prev_norm = prev_recurrence.map(RecurrenceRule::normalized);
        let next_eff = effective_google_recurrence(task);
        let next_norm = next_eff.map(RecurrenceRule::normalized);

        match (prev_norm, next_norm) {
            (None, None) => {
                self.update_task_in_place(list_id, remote_task_id, task, false, None)
                    .await
            }
            (Some(a), Some(b)) if a == b => {
                self.update_task_in_place(list_id, remote_task_id, task, false, None)
                    .await
            }
            (Some(_), Some(_)) => {
                self.update_task_in_place(list_id, remote_task_id, task, true, next_eff)
                    .await
            }
            (None, Some(_)) | (Some(_), None) => {
                if task.completed {
                    return self
                        .update_task_in_place(list_id, remote_task_id, task, false, None)
                        .await;
                }
                if self.is_v1self {
                    return Err(TaskTwineError::Provider {
                        provider: self.provider_id.clone(),
                        message: "converting a Google task between recurring and non-recurring requires delete_task, which is unavailable on the /mcp/v1self endpoint".to_string(),
                    });
                }
                let created = self
                    .create_task(list_id, task, remote_parent_id, suppress_alarm)
                    .await?;
                match self
                    .delete_task_with_series(remote_task_id, prev_recurrence.is_some())
                    .await
                {
                    Ok(()) | Err(TaskTwineError::NotFound(_)) => {}
                    Err(err) => {
                        tracing::warn!(
                            provider = %self.provider_id,
                            old_task_id = %remote_task_id,
                            new_task_id = %created.remote_id,
                            error = %err,
                            "failed to delete replaced Google task after recurrence conversion"
                        );
                    }
                }
                Ok(created)
            }
        }
    }

    async fn set_completed(
        &self,
        list_id: &str,
        remote_task_id: &str,
        completed: bool,
    ) -> Result<RemoteTask> {
        let tool = if completed {
            "complete_task"
        } else {
            "uncomplete_task"
        };
        let payload = self
            .client
            .call_tool(tool, json!({ "taskId": remote_task_id }))
            .await?;
        parse_remote_task(unwrap_task_object(&payload), list_id, &self.provider_id)
    }

    async fn delete_task(&self, _list_id: &str, remote_task_id: &str) -> Result<()> {
        self.delete_task_with_series(remote_task_id, false).await
    }
}

impl GoogleTasksMcpProvider {
    async fn update_task_in_place(
        &self,
        list_id: &str,
        remote_task_id: &str,
        task: &CanonicalTask,
        update_series: bool,
        recurrence_to_send: Option<&RecurrenceRule>,
    ) -> Result<RemoteTask> {
        let mut args = Map::new();
        args.insert("taskId".to_string(), json!(remote_task_id));
        args.insert("title".to_string(), json!(task.title));
        args.insert("updateSeries".to_string(), json!(update_series));
        if let Some(notes) = &task.notes {
            args.insert("description".to_string(), json!(notes));
        }
        // Optional string/object fields are omitted when unset because the MCP schema rejects JSON null
        // values and exposes no separate clear mask for scheduledDate, scheduledTime, or timeZone.
        apply_schedule_fields(&mut args, &task.schedule)?;
        apply_recurrence_and_deadline(
            &mut args,
            recurrence_to_send,
            task.recurrence.is_some(),
            task.deadline_date,
        )?;
        args.insert("starred".to_string(), json!(task.starred));

        let payload = self
            .client
            .call_tool("update_task", Value::Object(args))
            .await?;
        parse_remote_task(unwrap_task_object(&payload), list_id, &self.provider_id)
    }

    async fn delete_task_with_series(
        &self,
        remote_task_id: &str,
        delete_series: bool,
    ) -> Result<()> {
        if self.is_v1self {
            return Err(TaskTwineError::Provider {
                provider: self.provider_id.clone(),
                message: "delete_task is unavailable on the /mcp/v1self endpoint".to_string(),
            });
        }
        let _ = self
            .client
            .call_tool(
                "delete_task",
                json!({ "taskId": remote_task_id, "deleteSeries": delete_series }),
            )
            .await?;
        Ok(())
    }
}

fn find_container_match(lists: &[RemoteList], name: &str) -> Option<RemoteList> {
    if let Some(found) = lists.iter().find(|list| list.id == name) {
        return Some(found.clone());
    }
    lists.iter().find(|list| list.title == name).cloned()
}

fn deduplicate_tasks(tasks: Vec<RemoteTask>) -> Vec<RemoteTask> {
    let mut out: Vec<RemoteTask> = Vec::with_capacity(tasks.len());
    let mut index_by_id: HashMap<String, usize> = HashMap::new();
    for task in tasks {
        if let Some(&idx) = index_by_id.get(&task.remote_id) {
            out[idx] = task;
        } else {
            index_by_id.insert(task.remote_id.clone(), out.len());
            out.push(task);
        }
    }
    out
}

fn apply_schedule_fields(args: &mut Map<String, Value>, schedule: &TaskSchedule) -> Result<()> {
    schedule.validate()?;
    match schedule {
        TaskSchedule::Unscheduled => {}
        TaskSchedule::AllDay { date } => {
            args.insert(
                "scheduledDate".to_string(),
                json!(date.format("%Y-%m-%d").to_string()),
            );
        }
        TaskSchedule::Timed {
            date,
            time,
            timezone,
        } => {
            args.insert(
                "scheduledDate".to_string(),
                json!(date.format("%Y-%m-%d").to_string()),
            );
            args.insert(
                "scheduledTime".to_string(),
                json!(time.format("%H:%M:%S").to_string()),
            );
            args.insert("timeZone".to_string(), json!(timezone));
        }
    }
    Ok(())
}

fn effective_google_recurrence(task: &CanonicalTask) -> Option<&RecurrenceRule> {
    if task.completed || matches!(task.schedule, TaskSchedule::Unscheduled) {
        return None;
    }
    task.recurrence.as_ref()
}

fn apply_recurrence_and_deadline(
    args: &mut Map<String, Value>,
    recurrence_to_send: Option<&RecurrenceRule>,
    has_recurrence: bool,
    deadline_date: Option<NaiveDate>,
) -> Result<()> {
    if let Some(rule) = recurrence_to_send {
        // Google Tasks API rejects payloads combining recurrenceRule with deadlineDate.
        args.insert("recurrenceRule".to_string(), recurrence_to_mcp(rule)?);
    } else if !has_recurrence && let Some(deadline) = deadline_date {
        args.insert(
            "deadlineDate".to_string(),
            json!(deadline.format("%Y-%m-%d").to_string()),
        );
    }
    Ok(())
}

fn unwrap_task_object(payload: &Value) -> &Value {
    payload
        .get("task")
        .filter(|v| v.is_object())
        .unwrap_or(payload)
}

fn parse_remote_task(obj: &Value, fallback_list_id: &str, provider_id: &str) -> Result<RemoteTask> {
    let remote_id = obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| TaskTwineError::Provider {
            provider: provider_id.to_string(),
            message: "task payload missing 'id'".to_string(),
        })?
        .to_string();

    let list_id = obj
        .get("taskListId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_list_id)
        .to_string();

    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let notes = obj
        .get("description")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let completed = match obj.get("completed").and_then(Value::as_bool) {
        Some(flag) => flag,
        None => matches!(
            obj.get("state").and_then(Value::as_str),
            Some("COMPLETED" | "completed")
        ),
    };

    let completed_at = parse_optional_datetime(obj, &["completedTime", "completedAt"]);

    let schedule = parse_schedule(obj, provider_id)?;
    let deadline_date = match obj.get("deadlineDate").and_then(Value::as_str) {
        Some(raw) if !raw.trim().is_empty() => Some(parse_date(raw, "deadlineDate", provider_id)?),
        _ => None,
    };

    let recurrence = match obj.get("recurrenceRule") {
        Some(val) if !val.is_null() => {
            let mut rule = recurrence_from_mcp(val)?;
            if let Some(weekly) = rule.weekly_schedule.as_mut()
                && weekly.days_of_week.is_empty()
                && let TaskSchedule::AllDay { date } | TaskSchedule::Timed { date, .. } = schedule
            {
                weekly
                    .days_of_week
                    .push(chrono_to_day_of_week(date.weekday()));
            }
            Some(rule)
        }
        _ => None,
    };

    let starred = obj.get("starred").and_then(Value::as_bool).unwrap_or(false);
    let remote_parent_id = obj
        .get("parentTaskId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let position = obj
        .get("position")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let link = ["link", "webViewLink", "url"].into_iter().find_map(|key| {
        obj.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    let modified_at = parse_optional_datetime(obj, &["lastModified", "updatedTime", "updated"]);
    let deleted = obj.get("deleted").and_then(Value::as_bool).unwrap_or(false);

    Ok(RemoteTask {
        remote_id,
        list_id,
        title,
        notes,
        completed,
        completed_at,
        schedule,
        deadline_date,
        recurrence,
        starred,
        priority: None,
        remote_parent_id,
        position,
        link,
        modified_at,
        deleted,
    })
}

fn parse_schedule(obj: &Value, provider_id: &str) -> Result<TaskSchedule> {
    let Some(date_raw) = obj
        .get("scheduledDate")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(TaskSchedule::Unscheduled);
    };
    let date = parse_date(date_raw, "scheduledDate", provider_id)?;

    let time_raw = obj
        .get("scheduledTime")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match time_raw {
        Some(raw) => {
            let time = parse_time(raw, provider_id)?;
            let timezone = obj
                .get("timeZone")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("UTC")
                .to_string();
            Ok(TaskSchedule::Timed {
                date,
                time,
                timezone,
            })
        }
        None => Ok(TaskSchedule::AllDay { date }),
    }
}

fn chrono_to_day_of_week(weekday: Weekday) -> DayOfWeek {
    match weekday {
        Weekday::Mon => DayOfWeek::Monday,
        Weekday::Tue => DayOfWeek::Tuesday,
        Weekday::Wed => DayOfWeek::Wednesday,
        Weekday::Thu => DayOfWeek::Thursday,
        Weekday::Fri => DayOfWeek::Friday,
        Weekday::Sat => DayOfWeek::Saturday,
        Weekday::Sun => DayOfWeek::Sunday,
    }
}

fn parse_date(raw: &str, field: &str, provider_id: &str) -> Result<NaiveDate> {
    NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d").map_err(|err| TaskTwineError::Provider {
        provider: provider_id.to_string(),
        message: format!("invalid {field} '{raw}': {err}"),
    })
}

fn parse_time(raw: &str, provider_id: &str) -> Result<NaiveTime> {
    let trimmed = raw.trim();
    NaiveTime::parse_from_str(trimmed, "%H:%M:%S%.f")
        .or_else(|_| NaiveTime::parse_from_str(trimmed, "%H:%M:%S"))
        .or_else(|_| NaiveTime::parse_from_str(trimmed, "%H:%M"))
        .map_err(|err| TaskTwineError::Provider {
            provider: provider_id.to_string(),
            message: format!("invalid scheduledTime '{raw}': {err}"),
        })
}

fn parse_optional_datetime(obj: &Value, keys: &[&str]) -> Option<DateTime<Utc>> {
    keys.iter().find_map(|key| {
        obj.get(*key)
            .and_then(Value::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
            .map(|dt| dt.with_timezone(&Utc))
    })
}

fn is_not_found_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "not found",
        "not_found",
        "does not exist",
        "no task found",
        "task not found",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpRecurrenceRule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    interval: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    count_limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    end_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    daily_schedule: Option<McpEmptySchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    weekly_schedule: Option<McpWeeklySchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    monthly_schedule: Option<McpMonthlySchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    yearly_schedule: Option<McpEmptySchedule>,
}

#[derive(Debug, Serialize, Deserialize)]
struct McpEmptySchedule {}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpWeeklySchedule {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    days_of_week: Vec<DayOfWeek>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpMonthlyDayOfWeek {
    week_of_month: i8,
    day_of_week: DayOfWeek,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpMonthlySchedule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    day_of_month: Option<i8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    monthly_day_of_week: Option<McpMonthlyDayOfWeek>,
}

/// Converts a canonical [`RecurrenceRule`] into the camelCase Google Tasks MCP payload.
pub fn recurrence_to_mcp(rule: &RecurrenceRule) -> Result<Value> {
    rule.validate()?;
    let dto = McpRecurrenceRule {
        interval: rule.interval,
        count_limit: rule.count_limit,
        end_date: rule.end_date.map(|d| d.format("%Y-%m-%d").to_string()),
        daily_schedule: rule.daily_schedule.as_ref().map(|_| McpEmptySchedule {}),
        weekly_schedule: rule.weekly_schedule.as_ref().map(|w| McpWeeklySchedule {
            days_of_week: w.days_of_week.clone(),
        }),
        monthly_schedule: rule.monthly_schedule.as_ref().map(|m| McpMonthlySchedule {
            day_of_month: m.day_of_month,
            monthly_day_of_week: m.monthly_day_of_week.as_ref().map(|d| McpMonthlyDayOfWeek {
                week_of_month: d.week_of_month,
                day_of_week: d.day_of_week,
            }),
        }),
        yearly_schedule: rule.yearly_schedule.as_ref().map(|_| McpEmptySchedule {}),
    };
    Ok(serde_json::to_value(dto)?)
}

/// Converts a camelCase Google Tasks MCP recurrence object into a validated [`RecurrenceRule`].
pub fn recurrence_from_mcp(value: &Value) -> Result<RecurrenceRule> {
    let dto: McpRecurrenceRule = serde_json::from_value(value.clone())?;
    let end_date = match dto.end_date.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            Some(parse_date(raw, "recurrenceRule.endDate", "google")?)
        }
        _ => None,
    };
    let rule = RecurrenceRule {
        interval: dto.interval,
        count_limit: dto.count_limit,
        end_date,
        daily_schedule: dto.daily_schedule.map(|_| DailySchedule {}),
        weekly_schedule: dto.weekly_schedule.map(|w| WeeklySchedule {
            days_of_week: w.days_of_week,
        }),
        monthly_schedule: dto.monthly_schedule.map(|m| MonthlySchedule {
            day_of_month: m.day_of_month,
            monthly_day_of_week: m.monthly_day_of_week.map(|d| MonthlyDayOfWeek {
                week_of_month: d.week_of_month,
                day_of_week: d.day_of_week,
            }),
        }),
        yearly_schedule: dto.yearly_schedule.map(|_| YearlySchedule {}),
    };
    rule.validate()?;
    Ok(rule)
}
