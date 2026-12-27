//! Single-cycle synchronization runner with exclusive locking and live event streaming.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use tasktwine_core::config::AppConfig;
use tasktwine_core::error::Result;
use tasktwine_core::model::{SyncEvent, SyncReport, TriggerKind};
use tasktwine_core::provider::TaskProvider;
use tasktwine_core::store::StateStore;
use tasktwine_core::{SyncEngine, SyncOptions};
use tokio::sync::broadcast;
use tokio::sync::mpsc::UnboundedSender;
use tracing::warn;

use crate::daemon;
use crate::lock::SyncLock;
use crate::manage::{load_config, select_token_store};
use crate::paths::AppPaths;

/// Request parameters for executing a single synchronization cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncRequest {
    pub full: bool,
    pub dry_run: bool,
    pub allow_mass_delete: bool,
    pub group_filter: Option<String>,
    pub trigger: TriggerKind,
}

impl Default for SyncRequest {
    fn default() -> Self {
        Self {
            full: false,
            dry_run: false,
            allow_mass_delete: false,
            group_filter: None,
            trigger: TriggerKind::Manual,
        }
    }
}

/// Runs one synchronization cycle using `paths`, forwarding live [`SyncEvent`] updates when requested.
///
/// Mutating runs acquire [`SyncLock`] on `paths.sync_lock_path` and fail with an error matching
/// [`crate::lock::is_sync_busy_error`] when another sync holds the lock. Dry runs skip the write
/// lock and open an existing state database read-only (or use an in-memory store when absent).
pub async fn run_sync(
    paths: &AppPaths,
    request: SyncRequest,
    event_tx: Option<UnboundedSender<SyncEvent>>,
) -> Result<SyncReport> {
    let _lock = if request.dry_run {
        None
    } else {
        Some(SyncLock::try_acquire(&paths.sync_lock_path)?)
    };

    let config = load_config(&paths.config_path)?;
    let accounts = config.active_google_accounts(request.group_filter.as_deref())?;
    let token_store = select_token_store(config.security.token_store, &paths.data_dir)?;
    let store = open_state_store_for_sync(&paths.state_db_path, request.dry_run)?;
    let bundle = daemon::build_providers_for_accounts(&config, &accounts, token_store)?;

    let options = SyncOptions {
        force_full: request.full,
        dry_run: request.dry_run,
        allow_mass_delete: request.allow_mass_delete,
        trigger: request.trigger,
        group_filter: request.group_filter,
    };

    run_engine_with_events(config, store, bundle.providers, options, event_tx).await
}

fn open_state_store_for_sync(path: &Path, dry_run: bool) -> Result<StateStore> {
    if dry_run {
        if path.exists() {
            StateStore::open_read_only(path)
        } else {
            StateStore::open_in_memory()
        }
    } else {
        StateStore::open(path)
    }
}

async fn run_engine_with_events(
    config: AppConfig,
    store: StateStore,
    providers: HashMap<String, Arc<dyn TaskProvider>>,
    options: SyncOptions,
    event_tx: Option<UnboundedSender<SyncEvent>>,
) -> Result<SyncReport> {
    let engine = SyncEngine::new(config, store, providers);
    let forwarder = event_tx.map(|tx| {
        let mut rx = engine.subscribe();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        if tx.send(event).is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(
                            skipped,
                            "dropped live sync event(s) because event receiver lagged"
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    });

    let result = engine.sync(options).await;
    // Closing the engine drops the broadcast sender so the forwarder drains queued events and exits.
    drop(engine);

    if let Some(handle) = forwarder {
        let _ = handle.await;
    }

    result
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    use async_trait::async_trait;
    use tasktwine_core::SyncOptions;
    use tasktwine_core::config::{AppConfig, GroupEndpoint, SyncGroupConfig, TokenStoreKind};
    use tasktwine_core::error::{Result, TaskTwineError};
    use tasktwine_core::model::{CanonicalTask, RemoteList, RemoteTask, SyncEvent, TriggerKind};
    use tasktwine_core::provider::{FetchScope, ProviderCapabilities, ProviderKind, TaskProvider};
    use tasktwine_core::store::StateStore;
    use tokio::sync::mpsc;
    use uuid::Uuid;

    use super::*;
    use crate::lock::{SyncLock, is_sync_busy_error};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("tasktwine-sync-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_paths(root: &Path) -> AppPaths {
        let data_dir = root.join("data");
        AppPaths {
            config_path: root.join("config.toml"),
            state_db_path: data_dir.join("state.sqlite3"),
            sync_lock_path: data_dir.join("sync.lock"),
            log_dir: root.join("logs"),
            data_dir,
        }
    }

    fn write_empty_file_store_config(paths: &AppPaths) {
        let mut cfg = AppConfig::empty();
        cfg.security.token_store = TokenStoreKind::File;
        cfg.save_to_path(&paths.config_path).unwrap();
    }

    struct StubProvider {
        id: String,
        kind: ProviderKind,
        lists: Vec<RemoteList>,
    }

    #[async_trait]
    impl TaskProvider for StubProvider {
        fn id(&self) -> &str {
            &self.id
        }

        fn kind(&self) -> ProviderKind {
            self.kind
        }

        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities::default()
        }

        async fn list_containers(&self) -> Result<Vec<RemoteList>> {
            Ok(self.lists.clone())
        }

        async fn ensure_container(&self, name: &str) -> Result<RemoteList> {
            Ok(self
                .lists
                .iter()
                .find(|l| l.title == name || l.id == name)
                .cloned()
                .unwrap_or_else(|| RemoteList {
                    id: name.to_string(),
                    title: name.to_string(),
                    is_default: false,
                }))
        }

        async fn fetch_tasks(&self, _list_id: &str, _scope: FetchScope) -> Result<Vec<RemoteTask>> {
            Ok(Vec::new())
        }

        async fn get_task(&self, _list_id: &str, _task_id: &str) -> Result<Option<RemoteTask>> {
            Ok(None)
        }

        async fn create_task(
            &self,
            _list_id: &str,
            _task: &CanonicalTask,
            _remote_parent_id: Option<&str>,
            _suppress_alarm: bool,
        ) -> Result<RemoteTask> {
            Err(TaskTwineError::Internal("unexpected create".to_string()))
        }

        async fn update_task(
            &self,
            _list_id: &str,
            _remote_task_id: &str,
            _task: &CanonicalTask,
            _remote_parent_id: Option<&str>,
            _suppress_alarm: bool,
        ) -> Result<RemoteTask> {
            Err(TaskTwineError::Internal("unexpected update".to_string()))
        }

        async fn set_completed(
            &self,
            _list_id: &str,
            _remote_task_id: &str,
            _completed: bool,
        ) -> Result<RemoteTask> {
            Err(TaskTwineError::Internal(
                "unexpected set_completed".to_string(),
            ))
        }

        async fn delete_task(&self, _list_id: &str, _remote_task_id: &str) -> Result<()> {
            Err(TaskTwineError::Internal("unexpected delete".to_string()))
        }
    }

    #[tokio::test]
    async fn run_sync_returns_busy_when_lock_held_and_dry_run_skips_write_lock() {
        let dir = TempDir::new();
        let paths = make_paths(&dir.0);
        write_empty_file_store_config(&paths);

        let held_lock = SyncLock::try_acquire(&paths.sync_lock_path).unwrap();

        let busy_err = run_sync(
            &paths,
            SyncRequest {
                dry_run: false,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(
            is_sync_busy_error(&busy_err),
            "expected sync busy error, got: {busy_err}"
        );
        assert!(!paths.state_db_path.exists());

        let (tx, mut rx) = mpsc::unbounded_channel();
        let dry_report = run_sync(
            &paths,
            SyncRequest {
                dry_run: true,
                ..Default::default()
            },
            Some(tx),
        )
        .await
        .unwrap();
        assert!(dry_report.dry_run);
        assert_eq!(dry_report.trigger, TriggerKind::Manual);
        assert!(!paths.state_db_path.exists());
        assert!(rx.try_recv().is_err());

        drop(held_lock);

        let seeded = StateStore::open(&paths.state_db_path).unwrap();
        seeded.ensure_group("seeded").unwrap();
        assert!(seeded.list_recent_sync_runs(10).unwrap().is_empty());
        drop(seeded);

        let read_only = open_state_store_for_sync(&paths.state_db_path, true).unwrap();
        assert!(read_only.ensure_group("should-fail").is_err());
        drop(read_only);

        let _reheld = SyncLock::try_acquire(&paths.sync_lock_path).unwrap();
        let existing_dry = run_sync(
            &paths,
            SyncRequest {
                dry_run: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert!(existing_dry.dry_run);

        let verify = StateStore::open_read_only(&paths.state_db_path).unwrap();
        assert!(verify.list_recent_sync_runs(10).unwrap().is_empty());
        assert!(verify.get_group_state("should-fail").unwrap().is_none());
    }

    #[tokio::test]
    async fn run_engine_with_events_forwards_live_sync_events() {
        let mut config = AppConfig::empty();
        config.groups.push(SyncGroupConfig {
            id: "alpha".to_string(),
            only_scheduled: false,
            include_completed: true,
            endpoints: vec![
                GroupEndpoint {
                    provider: ProviderKind::Google,
                    account: Some("default".to_string()),
                    list: "List A".to_string(),
                },
                GroupEndpoint {
                    provider: ProviderKind::Google,
                    account: Some("default".to_string()),
                    list: "List B".to_string(),
                },
            ],
        });

        let provider: Arc<dyn TaskProvider> = Arc::new(StubProvider {
            id: "google:default".to_string(),
            kind: ProviderKind::Google,
            lists: vec![
                RemoteList {
                    id: "a".to_string(),
                    title: "List A".to_string(),
                    is_default: false,
                },
                RemoteList {
                    id: "b".to_string(),
                    title: "List B".to_string(),
                    is_default: false,
                },
            ],
        });
        let mut providers = HashMap::new();
        providers.insert(provider.id().to_string(), provider);

        let store = StateStore::open_in_memory().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let report = run_engine_with_events(
            config,
            store,
            providers,
            SyncOptions {
                force_full: true,
                dry_run: true,
                allow_mass_delete: false,
                trigger: TriggerKind::Manual,
                group_filter: None,
            },
            Some(tx),
        )
        .await
        .unwrap();
        assert_eq!(report.groups.len(), 1);

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert!(events.iter().any(|ev| matches!(
            ev,
            SyncEvent::RunStarted {
                trigger: TriggerKind::Manual,
                group_id,
            } if group_id == "alpha"
        )));
        assert!(events.iter().any(|ev| matches!(
            ev,
            SyncEvent::RunFinished {
                trigger: TriggerKind::Manual,
                group_id,
                success: true,
            } if group_id == "alpha"
        )));
    }
}
