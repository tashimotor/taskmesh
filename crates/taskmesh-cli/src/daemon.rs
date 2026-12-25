//! Reactive background daemon loop coordinating periodic polls, EventKit changes, and wake retries.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use taskmesh_core::auth::TokenStore;
use taskmesh_core::config::AppConfig;
use taskmesh_core::error::{Result, TaskMeshError};
use taskmesh_core::model::{SyncReport, TriggerKind};
use taskmesh_core::provider::TaskProvider;
use taskmesh_core::store::StateStore;
use taskmesh_core::{SyncEngine, SyncOptions};
use taskmesh_macos::{DaemonTrigger, MacEventWatcher};
use taskmesh_provider_apple::AppleRemindersProvider;
use taskmesh_provider_google::{
    GoogleTasksMcpProvider, McpClientBuilder, TokenManager, resolve_client_credentials,
};
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior, interval_at};
use tracing::{debug, error, info, warn};

/// Maximum number of attempts when retrying a wake-triggered sync after transient errors.
pub const WAKE_MAX_ATTEMPTS: usize = 5;
const WAKE_RETRY_BASE_SECS: u64 = 2;
const WAKE_RETRY_MAX_SECS: u64 = 60;
const MIN_ECHO_WINDOW_MS: u64 = 2000;
const ECHO_WINDOW_SLACK_MS: u64 = 500;

/// Provider map paired with the shared Apple Reminders instance for echo-window checks.
pub struct ProviderBundle {
    pub providers: HashMap<String, Arc<dyn TaskProvider>>,
    pub apple: Arc<AppleRemindersProvider>,
}

/// Constructs one `GoogleTasksMcpProvider` per account in `accounts` and one shared
/// `AppleRemindersProvider`.
pub fn build_providers_for_accounts(
    config: &AppConfig,
    accounts: &[String],
    token_store: Arc<dyn TokenStore>,
) -> Result<ProviderBundle> {
    let mut providers: HashMap<String, Arc<dyn TaskProvider>> = HashMap::new();

    for account in accounts {
        let google = build_google_provider(config, account, Arc::clone(&token_store))?;
        providers.insert(google.id().to_string(), google as Arc<dyn TaskProvider>);
    }

    let apple = Arc::new(AppleRemindersProvider::new(
        config.providers.apple.subtasks_sqlite,
        config.sync.snooze_sync_mode,
    ));
    providers.insert(
        apple.id().to_string(),
        Arc::clone(&apple) as Arc<dyn TaskProvider>,
    );

    Ok(ProviderBundle { providers, apple })
}

/// Builds a single `GoogleTasksMcpProvider` using effective account config and shared token storage.
pub fn build_google_provider(
    config: &AppConfig,
    account: &str,
    token_store: Arc<dyn TokenStore>,
) -> Result<Arc<GoogleTasksMcpProvider>> {
    let effective = config.providers.google.effective_account(account);
    let creds = resolve_client_credentials(account, token_store.as_ref(), &effective, |key| {
        std::env::var(key).ok()
    })?;
    let token_manager = Arc::new(TokenManager::new(account, token_store, creds)?);
    let client = McpClientBuilder::new(effective.endpoint, token_manager).build()?;
    Ok(Arc::new(GoogleTasksMcpProvider::new(account, client)?))
}

/// Returns the EventKit echo-suppression window for a given debounce interval.
pub fn echo_window_duration(debounce_ms: u64) -> Duration {
    Duration::from_millis(
        debounce_ms
            .saturating_add(ECHO_WINDOW_SLACK_MS)
            .max(MIN_ECHO_WINDOW_MS),
    )
}

/// Returns the exponential backoff delay after zero-based failed attempt `attempt`.
pub fn retry_backoff_delay(attempt: usize) -> Duration {
    let shift = u32::try_from(attempt).unwrap_or(u32::MAX).min(6);
    let secs = WAKE_RETRY_BASE_SECS
        .saturating_mul(1u64 << shift)
        .min(WAKE_RETRY_MAX_SECS);
    Duration::from_secs(secs)
}

/// Returns `true` when `err` represents a transient network, timeout, rate-limit, or server failure.
pub fn is_retryable_sync_error(err: &TaskMeshError) -> bool {
    match err {
        TaskMeshError::Http { status: None, .. } => true,
        TaskMeshError::Http {
            status: Some(code), ..
        } => matches!(*code, 408 | 429 | 500..=599),
        TaskMeshError::Io(_) => true,
        _ => false,
    }
}

/// Runs the reactive background synchronization daemon until `SIGINT` or `SIGTERM`.
pub async fn run(
    config: AppConfig,
    store: StateStore,
    token_store: Arc<dyn TokenStore>,
) -> Result<()> {
    let accounts = config.active_google_accounts(None)?;
    let poll_duration = Duration::from_secs(config.sync.poll_interval_secs.max(1));
    let full_sync_hours = config.sync.full_sync_interval_hours;
    let debounce_duration = Duration::from_millis(config.sync.debounce_ms);
    let echo_window = echo_window_duration(config.sync.debounce_ms);

    let bundle = build_providers_for_accounts(&config, &accounts, token_store)?;
    let apple = bundle.apple;
    let engine = SyncEngine::new(config, store, bundle.providers);

    let (trigger_tx, mut trigger_rx) = mpsc::unbounded_channel::<DaemonTrigger>();
    let mut watcher = match MacEventWatcher::start(trigger_tx) {
        Ok(watcher) => {
            info!("macOS notification watcher started");
            Some(watcher)
        }
        Err(err) => {
            warn!(error = %err, "macOS notification watcher unavailable; continuing with polling only");
            None
        }
    };
    let mut triggers_open = watcher.is_some();

    let mut poll_timer = interval_at(Instant::now(), poll_duration);
    poll_timer.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let mut full_timer = (full_sync_hours > 0).then(|| {
        let period = Duration::from_secs(full_sync_hours.saturating_mul(3600));
        let mut timer = interval_at(Instant::now() + period, period);
        timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
        timer
    });

    let mut apple_debounce_deadline: Option<Instant> = None;

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    info!(
        accounts = ?accounts,
        poll_interval_secs = poll_duration.as_secs(),
        full_sync_interval_hours = full_sync_hours,
        debounce_ms = debounce_duration.as_millis() as u64,
        echo_window_ms = echo_window.as_millis() as u64,
        "TaskMesh daemon started"
    );

    loop {
        tokio::select! {
            () = &mut shutdown => {
                info!("shutdown signal received; stopping daemon");
                break;
            }
            _ = poll_timer.tick() => {
                let _ = run_sync_once(&engine, TriggerKind::Poll, false).await;
            }
            () = wait_optional_interval(&mut full_timer) => {
                let _ = run_sync_once(&engine, TriggerKind::FullReconcile, true).await;
            }
            () = wait_optional_deadline(apple_debounce_deadline) => {
                apple_debounce_deadline = None;
                if apple.is_within_echo_window(echo_window) {
                    debug!(
                        echo_window_ms = echo_window.as_millis() as u64,
                        "suppressing AppleChanged trigger inside write echo window"
                    );
                } else {
                    let _ = run_sync_once(&engine, TriggerKind::AppleChanged, false).await;
                }
            }
            maybe_trigger = trigger_rx.recv(), if triggers_open => {
                match maybe_trigger {
                    Some(DaemonTrigger::AppleChanged) => {
                        apple_debounce_deadline = Some(Instant::now() + debounce_duration);
                        debug!(
                            debounce_ms = debounce_duration.as_millis() as u64,
                            "scheduled debounced sync for AppleChanged"
                        );
                    }
                    Some(DaemonTrigger::SystemWake) => {
                        info!("system wake detected; running incremental sync with retry backoff");
                        if !run_wake_sync(&engine, &mut shutdown).await {
                            info!("shutdown signal received during wake retry backoff; stopping daemon");
                            break;
                        }
                    }
                    None => {
                        triggers_open = false;
                        warn!("macOS trigger channel closed; continuing with polling only");
                    }
                }
            }
        }
    }

    if let Some(ref mut w) = watcher {
        w.stop();
    }
    info!("TaskMesh daemon stopped");
    Ok(())
}

async fn run_sync_once(
    engine: &SyncEngine,
    trigger: TriggerKind,
    force_full: bool,
) -> std::result::Result<(), TaskMeshError> {
    let options = SyncOptions {
        force_full,
        dry_run: false,
        allow_mass_delete: false,
        trigger,
        group_filter: None,
    };

    match engine.sync(options).await {
        Ok(report) => {
            log_sync_report(&report);
            Ok(())
        }
        Err(err) => {
            error!(trigger = %trigger, force_full, error = %err, "sync cycle failed");
            Err(err)
        }
    }
}

/// Runs a wake-triggered sync with bounded exponential backoff.
///
/// Returns `false` when shutdown interrupts the retry delay.
async fn run_wake_sync<F>(engine: &SyncEngine, shutdown: &mut std::pin::Pin<&mut F>) -> bool
where
    F: std::future::Future<Output = ()>,
{
    for attempt in 0..WAKE_MAX_ATTEMPTS {
        match run_sync_once(engine, TriggerKind::SystemWake, false).await {
            Ok(()) => return true,
            Err(err) if is_retryable_sync_error(&err) && attempt + 1 < WAKE_MAX_ATTEMPTS => {
                let delay = retry_backoff_delay(attempt);
                warn!(
                    attempt = attempt + 1,
                    max_attempts = WAKE_MAX_ATTEMPTS,
                    delay_secs = delay.as_secs(),
                    "transient error during wake sync; scheduling retry"
                );
                tokio::select! {
                    () = shutdown.as_mut() => return false,
                    () = tokio::time::sleep(delay) => {}
                }
            }
            Err(_) => return true,
        }
    }
    true
}

fn log_sync_report(report: &SyncReport) {
    info!(
        trigger = %report.trigger,
        created = report.created,
        updated = report.updated,
        completed = report.completed,
        reopened = report.reopened,
        deleted = report.deleted,
        conflicts = report.conflicts,
        skipped = report.skipped,
        warnings = report.warnings.len(),
        deletes_blocked = report.deletes_blocked,
        elicitation_blocked = report.elicitation_blocked,
        "sync cycle finished"
    );
    for warning in &report.warnings {
        warn!(trigger = %report.trigger, message = %warning, "sync warning");
    }
}

async fn wait_optional_interval(timer: &mut Option<tokio::time::Interval>) {
    match timer.as_mut() {
        Some(interval) => {
            interval.tick().await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn wait_optional_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending::<()>().await,
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(err) => {
                warn!(error = %err, "failed to install SIGTERM handler; listening for SIGINT only");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_window_covers_default_and_large_debounce() {
        assert_eq!(echo_window_duration(0), Duration::from_millis(2000));
        assert_eq!(echo_window_duration(1500), Duration::from_millis(2000));
        assert_eq!(echo_window_duration(3000), Duration::from_millis(3500));
    }

    #[test]
    fn retry_backoff_doubles_and_caps_at_60_seconds() {
        assert_eq!(retry_backoff_delay(0), Duration::from_secs(2));
        assert_eq!(retry_backoff_delay(1), Duration::from_secs(4));
        assert_eq!(retry_backoff_delay(2), Duration::from_secs(8));
        assert_eq!(retry_backoff_delay(3), Duration::from_secs(16));
        assert_eq!(retry_backoff_delay(4), Duration::from_secs(32));
        assert_eq!(retry_backoff_delay(5), Duration::from_secs(60));
        assert_eq!(retry_backoff_delay(20), Duration::from_secs(60));
    }

    #[test]
    fn retryable_sync_error_classifies_transient_vs_permanent() {
        assert!(is_retryable_sync_error(&TaskMeshError::Http {
            status: None,
            message: "connection reset".to_string(),
        }));
        assert!(is_retryable_sync_error(&TaskMeshError::Http {
            status: Some(408),
            message: "timeout".to_string(),
        }));
        assert!(is_retryable_sync_error(&TaskMeshError::Http {
            status: Some(429),
            message: "rate limited".to_string(),
        }));
        assert!(is_retryable_sync_error(&TaskMeshError::Http {
            status: Some(500),
            message: "internal server error".to_string(),
        }));
        assert!(is_retryable_sync_error(&TaskMeshError::Http {
            status: Some(503),
            message: "unavailable".to_string(),
        }));
        assert!(is_retryable_sync_error(&TaskMeshError::Io(
            std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"),
        )));

        assert!(!is_retryable_sync_error(&TaskMeshError::Http {
            status: Some(400),
            message: "bad request".to_string(),
        }));
        assert!(!is_retryable_sync_error(&TaskMeshError::Http {
            status: Some(401),
            message: "unauthorized".to_string(),
        }));
        assert!(!is_retryable_sync_error(&TaskMeshError::Auth(
            "missing refresh token".to_string(),
        )));
        assert!(!is_retryable_sync_error(&TaskMeshError::Auth(
            "OAuth token endpoint returned HTTP 400: invalid_grant".to_string(),
        )));
        assert!(!is_retryable_sync_error(&TaskMeshError::Provider {
            provider: "apple".to_string(),
            message: "permission denied".to_string(),
        }));
    }
}
