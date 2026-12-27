//! Reactive background daemon loop coordinating periodic polls, EventKit changes, and wake retries.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tasktwine_core::auth::TokenStore;
use tasktwine_core::config::AppConfig;
use tasktwine_core::error::{Result, TaskTwineError};
use tasktwine_core::model::{SyncReport, TriggerKind};
use tasktwine_core::provider::TaskProvider;
use tasktwine_core::store::StateStore;
use tasktwine_core::{SyncEngine, SyncOptions};
use tasktwine_macos::{DaemonTrigger, MacEventWatcher};
use tasktwine_provider_apple::AppleRemindersProvider;
use tasktwine_provider_google::{
    GoogleTasksMcpProvider, McpClientBuilder, TokenManager, resolve_client_credentials,
};
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior, interval_at};
use tracing::{debug, error, info, warn};

/// Maximum number of attempts when retrying a wake-triggered sync after transient errors.
pub const WAKE_MAX_ATTEMPTS: usize = 5;
const WAKE_RETRY_BASE_SECS: u64 = 2;
const WAKE_RETRY_MAX_SECS: u64 = 60;
const RATE_LIMIT_MIN_BASE_SECS: u64 = 60;
const RATE_LIMIT_MAX_SECS: u64 = 1800;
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

/// Returns `true` when `err` represents an HTTP `429` rate-limit or quota exhaustion response.
pub fn is_rate_limit_error(err: &TaskTwineError) -> bool {
    matches!(
        err,
        TaskTwineError::Http {
            status: Some(429),
            ..
        }
    )
}

/// Returns the exponential cooldown after `consecutive_429s` rate-limit responses, capped at 30 minutes.
pub fn rate_limit_backoff_delay(poll_interval: Duration, consecutive_429s: u32) -> Duration {
    if consecutive_429s == 0 {
        return Duration::ZERO;
    }
    let base = poll_interval.max(Duration::from_secs(RATE_LIMIT_MIN_BASE_SECS));
    let shift = consecutive_429s.saturating_sub(1).min(5);
    base.saturating_mul(1u32 << shift)
        .min(Duration::from_secs(RATE_LIMIT_MAX_SECS))
}

/// Returns `true` when `err` represents a transient network, timeout, rate-limit, or server failure.
pub fn is_retryable_sync_error(err: &TaskTwineError) -> bool {
    match err {
        TaskTwineError::Http { status: None, .. } => true,
        TaskTwineError::Http {
            status: Some(code), ..
        } => matches!(*code, 408 | 429 | 500..=599),
        TaskTwineError::Io(_) => true,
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
    let mut consecutive_rate_limits: u32 = 0;
    let mut rate_limit_until: Option<Instant> = None;

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    info!(
        accounts = ?accounts,
        poll_interval_secs = poll_duration.as_secs(),
        full_sync_interval_hours = full_sync_hours,
        debounce_ms = debounce_duration.as_millis() as u64,
        echo_window_ms = echo_window.as_millis() as u64,
        "TaskTwine daemon started"
    );

    loop {
        tokio::select! {
            () = &mut shutdown => {
                info!("shutdown signal received; stopping daemon");
                break;
            }
            _ = poll_timer.tick() => {
                let res = run_sync_once(&engine, TriggerKind::Poll, false).await;
                record_sync_rate_limit(
                    res,
                    poll_duration,
                    &mut consecutive_rate_limits,
                    &mut rate_limit_until,
                    &mut poll_timer,
                );
            }
            () = wait_optional_interval(&mut full_timer) => {
                if rate_limit_until.is_some_and(|until| Instant::now() < until) {
                    debug!("skipping full reconcile while Google Tasks MCP rate-limit backoff is active");
                    continue;
                }
                let res = run_sync_once(&engine, TriggerKind::FullReconcile, true).await;
                record_sync_rate_limit(
                    res,
                    poll_duration,
                    &mut consecutive_rate_limits,
                    &mut rate_limit_until,
                    &mut poll_timer,
                );
            }
            () = wait_optional_deadline(apple_debounce_deadline) => {
                apple_debounce_deadline = None;
                if apple.is_within_echo_window(echo_window) {
                    debug!(
                        echo_window_ms = echo_window.as_millis() as u64,
                        "suppressing AppleChanged trigger inside write echo window"
                    );
                } else if rate_limit_until.is_some_and(|until| Instant::now() < until) {
                    debug!("skipping AppleChanged sync while Google Tasks MCP rate-limit backoff is active");
                } else {
                    let res = run_sync_once(&engine, TriggerKind::AppleChanged, false).await;
                    record_sync_rate_limit(
                        res,
                        poll_duration,
                        &mut consecutive_rate_limits,
                        &mut rate_limit_until,
                        &mut poll_timer,
                    );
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
                        match run_wake_sync(&engine, &mut shutdown).await {
                            WakeSyncOutcome::Shutdown => {
                                info!("shutdown signal received during wake retry backoff; stopping daemon");
                                break;
                            }
                            WakeSyncOutcome::Finished(res) => {
                                record_sync_rate_limit(
                                    res,
                                    poll_duration,
                                    &mut consecutive_rate_limits,
                                    &mut rate_limit_until,
                                    &mut poll_timer,
                                );
                            }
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
    info!("TaskTwine daemon stopped");
    Ok(())
}

enum WakeSyncOutcome {
    Finished(std::result::Result<(), TaskTwineError>),
    Shutdown,
}

fn record_sync_rate_limit(
    result: std::result::Result<(), TaskTwineError>,
    poll_duration: Duration,
    consecutive_rate_limits: &mut u32,
    rate_limit_until: &mut Option<Instant>,
    poll_timer: &mut tokio::time::Interval,
) {
    match result {
        Ok(()) => {
            *consecutive_rate_limits = 0;
            *rate_limit_until = None;
        }
        Err(err) if is_rate_limit_error(&err) => {
            *consecutive_rate_limits = consecutive_rate_limits.saturating_add(1);
            let cooldown = rate_limit_backoff_delay(poll_duration, *consecutive_rate_limits);
            *rate_limit_until = Some(Instant::now() + cooldown);
            *poll_timer = interval_at(Instant::now() + cooldown, poll_duration);
            poll_timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
            warn!(
                consecutive_rate_limits = *consecutive_rate_limits,
                cooldown_secs = cooldown.as_secs(),
                "Google Tasks MCP rate limit hit; backing off periodic polling"
            );
        }
        Err(_) => {}
    }
}

async fn run_sync_once(
    engine: &SyncEngine,
    trigger: TriggerKind,
    force_full: bool,
) -> std::result::Result<(), TaskTwineError> {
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
/// Stops retrying immediately on HTTP 429 so the caller can enter rate-limit cooldown.
async fn run_wake_sync<F>(
    engine: &SyncEngine,
    shutdown: &mut std::pin::Pin<&mut F>,
) -> WakeSyncOutcome
where
    F: std::future::Future<Output = ()>,
{
    let mut last_err = None;
    for attempt in 0..WAKE_MAX_ATTEMPTS {
        match run_sync_once(engine, TriggerKind::SystemWake, false).await {
            Ok(()) => return WakeSyncOutcome::Finished(Ok(())),
            Err(err) if is_rate_limit_error(&err) => {
                return WakeSyncOutcome::Finished(Err(err));
            }
            Err(err) if is_retryable_sync_error(&err) && attempt + 1 < WAKE_MAX_ATTEMPTS => {
                let delay = retry_backoff_delay(attempt);
                warn!(
                    attempt = attempt + 1,
                    max_attempts = WAKE_MAX_ATTEMPTS,
                    delay_secs = delay.as_secs(),
                    "transient error during wake sync; scheduling retry"
                );
                last_err = Some(err);
                tokio::select! {
                    () = shutdown.as_mut() => return WakeSyncOutcome::Shutdown,
                    () = tokio::time::sleep(delay) => {}
                }
            }
            Err(err) => return WakeSyncOutcome::Finished(Err(err)),
        }
    }
    match last_err {
        Some(err) => WakeSyncOutcome::Finished(Err(err)),
        None => WakeSyncOutcome::Finished(Ok(())),
    }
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
        assert!(is_retryable_sync_error(&TaskTwineError::Http {
            status: None,
            message: "connection reset".to_string(),
        }));
        assert!(is_retryable_sync_error(&TaskTwineError::Http {
            status: Some(408),
            message: "timeout".to_string(),
        }));
        assert!(is_retryable_sync_error(&TaskTwineError::Http {
            status: Some(429),
            message: "rate limited".to_string(),
        }));
        assert!(is_retryable_sync_error(&TaskTwineError::Http {
            status: Some(500),
            message: "internal server error".to_string(),
        }));
        assert!(is_retryable_sync_error(&TaskTwineError::Http {
            status: Some(503),
            message: "unavailable".to_string(),
        }));
        assert!(is_retryable_sync_error(&TaskTwineError::Io(
            std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"),
        )));

        assert!(!is_retryable_sync_error(&TaskTwineError::Http {
            status: Some(400),
            message: "bad request".to_string(),
        }));
        assert!(!is_retryable_sync_error(&TaskTwineError::Http {
            status: Some(401),
            message: "unauthorized".to_string(),
        }));
        assert!(!is_retryable_sync_error(&TaskTwineError::Auth(
            "missing refresh token".to_string(),
        )));
        assert!(!is_retryable_sync_error(&TaskTwineError::Auth(
            "OAuth token endpoint returned HTTP 400: invalid_grant".to_string(),
        )));
        assert!(!is_retryable_sync_error(&TaskTwineError::Provider {
            provider: "apple".to_string(),
            message: "permission denied".to_string(),
        }));
    }

    #[test]
    fn rate_limit_error_and_backoff_delay_behave_as_expected() {
        assert!(is_rate_limit_error(&TaskTwineError::Http {
            status: Some(429),
            message: "quota exceeded".to_string(),
        }));
        assert!(!is_rate_limit_error(&TaskTwineError::Http {
            status: Some(503),
            message: "unavailable".to_string(),
        }));
        assert!(!is_rate_limit_error(&TaskTwineError::Http {
            status: None,
            message: "network".to_string(),
        }));

        let poll = Duration::from_secs(60);
        assert_eq!(rate_limit_backoff_delay(poll, 0), Duration::ZERO);
        assert_eq!(rate_limit_backoff_delay(poll, 1), Duration::from_secs(60));
        assert_eq!(rate_limit_backoff_delay(poll, 2), Duration::from_secs(120));
        assert_eq!(rate_limit_backoff_delay(poll, 3), Duration::from_secs(240));
        assert_eq!(rate_limit_backoff_delay(poll, 4), Duration::from_secs(480));
        assert_eq!(rate_limit_backoff_delay(poll, 5), Duration::from_secs(960));
        assert_eq!(rate_limit_backoff_delay(poll, 6), Duration::from_secs(1800));
        assert_eq!(
            rate_limit_backoff_delay(poll, 99),
            Duration::from_secs(1800)
        );
        assert_eq!(
            rate_limit_backoff_delay(Duration::from_secs(10), 1),
            Duration::from_secs(60)
        );
    }
}
