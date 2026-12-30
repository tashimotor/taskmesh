//! Provider abstraction and capability flags implemented by Google and Apple backends.

use std::fmt;
use std::str::FromStr;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{Result, TaskTwineError};
use crate::model::{CanonicalTask, RecurrenceRule, RemoteList, RemoteTask};

/// Supported task backend families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Google,
    Apple,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Google => "google",
            Self::Apple => "apple",
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProviderKind {
    type Err = TaskTwineError;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "google" => Ok(Self::Google),
            "apple" => Ok(Self::Apple),
            other => Err(TaskTwineError::Validation(format!(
                "unknown provider kind: '{other}'"
            ))),
        }
    }
}

/// Feature matrix declared by a [`TaskProvider`] instance.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    pub due_time: bool,
    pub recurrence_read: bool,
    pub recurrence_write: bool,
    pub subtasks_read: bool,
    pub subtasks_write: bool,
    pub delete: bool,
    pub reopen: bool,
    pub starred: bool,
    pub priority: bool,
    pub completed_history: bool,
    pub change_events: bool,
}

/// Fetch window requested from a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FetchScope {
    Full,
    Incremental { completed_since: DateTime<Utc> },
}

/// Unified asynchronous interface for remote task providers.
#[async_trait]
pub trait TaskProvider: Send + Sync {
    /// Stable instance identifier (for example, `google:default` or `apple`).
    fn id(&self) -> &str;

    /// Backend family implemented by this provider.
    fn kind(&self) -> ProviderKind;

    /// Capabilities supported by this provider instance.
    fn capabilities(&self) -> ProviderCapabilities;

    /// Lists all task lists or reminder containers accessible to this provider.
    async fn list_containers(&self) -> Result<Vec<RemoteList>>;

    /// Resolves a container by name or creates it when absent.
    async fn ensure_container(&self, name: &str) -> Result<RemoteList>;

    /// Fetches tasks from the given container under the requested scope.
    async fn fetch_tasks(&self, list_id: &str, scope: FetchScope) -> Result<Vec<RemoteTask>>;

    /// Retrieves a single task by identifier, returning `Ok(None)` when absent.
    async fn get_task(&self, list_id: &str, task_id: &str) -> Result<Option<RemoteTask>>;

    /// Creates a remote task from canonical state.
    async fn create_task(
        &self,
        list_id: &str,
        task: &CanonicalTask,
        remote_parent_id: Option<&str>,
        suppress_alarm: bool,
    ) -> Result<RemoteTask>;

    /// Updates an existing remote task from canonical state.
    async fn update_task(
        &self,
        list_id: &str,
        remote_task_id: &str,
        task: &CanonicalTask,
        remote_parent_id: Option<&str>,
        suppress_alarm: bool,
    ) -> Result<RemoteTask>;

    /// Updates an existing remote task, supplying the previously observed remote recurrence rule
    /// so providers can distinguish single-occurrence edits, series edits, and recurrence mode changes.
    async fn update_task_with_prev_recurrence(
        &self,
        list_id: &str,
        remote_task_id: &str,
        task: &CanonicalTask,
        prev_recurrence: Option<&RecurrenceRule>,
        remote_parent_id: Option<&str>,
        suppress_alarm: bool,
    ) -> Result<RemoteTask> {
        let _ = prev_recurrence;
        self.update_task(
            list_id,
            remote_task_id,
            task,
            remote_parent_id,
            suppress_alarm,
        )
        .await
    }

    /// Marks a remote task completed or incomplete.
    async fn set_completed(
        &self,
        list_id: &str,
        remote_task_id: &str,
        completed: bool,
    ) -> Result<RemoteTask>;

    /// Deletes a remote task from the given container.
    async fn delete_task(&self, list_id: &str, remote_task_id: &str) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TaskSchedule;

    struct DummyProvider;

    #[async_trait]
    impl TaskProvider for DummyProvider {
        fn id(&self) -> &str {
            "google:default"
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
                subtasks_write: true,
                delete: true,
                reopen: true,
                starred: true,
                priority: false,
                completed_history: true,
                change_events: false,
            }
        }

        async fn list_containers(&self) -> Result<Vec<RemoteList>> {
            Ok(vec![])
        }

        async fn ensure_container(&self, name: &str) -> Result<RemoteList> {
            Ok(RemoteList {
                id: "list-1".to_string(),
                title: name.to_string(),
                is_default: true,
            })
        }

        async fn fetch_tasks(&self, _list_id: &str, _scope: FetchScope) -> Result<Vec<RemoteTask>> {
            Ok(vec![])
        }

        async fn get_task(&self, _list_id: &str, _task_id: &str) -> Result<Option<RemoteTask>> {
            Ok(None)
        }

        async fn create_task(
            &self,
            list_id: &str,
            task: &CanonicalTask,
            remote_parent_id: Option<&str>,
            _suppress_alarm: bool,
        ) -> Result<RemoteTask> {
            Ok(RemoteTask {
                remote_id: "r1".to_string(),
                list_id: list_id.to_string(),
                title: task.title.clone(),
                notes: task.notes.clone(),
                completed: task.completed,
                completed_at: task.completed_at,
                schedule: task.schedule.clone(),
                deadline_date: task.deadline_date,
                recurrence: task.recurrence.clone(),
                starred: task.starred,
                priority: task.priority,
                remote_parent_id: remote_parent_id.map(str::to_string),
                position: task.position.clone(),
                link: None,
                modified_at: task.modified_at,
                deleted: false,
            })
        }

        async fn update_task(
            &self,
            list_id: &str,
            remote_task_id: &str,
            task: &CanonicalTask,
            remote_parent_id: Option<&str>,
            suppress_alarm: bool,
        ) -> Result<RemoteTask> {
            let mut created = self
                .create_task(list_id, task, remote_parent_id, suppress_alarm)
                .await?;
            created.remote_id = remote_task_id.to_string();
            Ok(created)
        }

        async fn set_completed(
            &self,
            list_id: &str,
            remote_task_id: &str,
            completed: bool,
        ) -> Result<RemoteTask> {
            Ok(RemoteTask {
                remote_id: remote_task_id.to_string(),
                list_id: list_id.to_string(),
                title: "t".to_string(),
                notes: None,
                completed,
                completed_at: completed.then(Utc::now),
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
            })
        }

        async fn delete_task(&self, _list_id: &str, _remote_task_id: &str) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn dummy_provider_satisfies_trait_object_contract() {
        let provider: Box<dyn TaskProvider> = Box::new(DummyProvider);
        assert_eq!(provider.id(), "google:default");
        assert_eq!(provider.kind(), ProviderKind::Google);
        assert!(provider.capabilities().due_time);
        assert!(!provider.capabilities().change_events);
        let list = provider.ensure_container("Default").await.unwrap();
        assert_eq!(list.title, "Default");
    }
}
