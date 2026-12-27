//! Shared multi-threaded Tokio runtime bridge for background GUI operations.

use std::future::Future;
use std::sync::{Arc, Mutex};

use tokio::runtime::{Builder, Runtime};
use tokio::task::AbortHandle;

/// Cancellation handle wrapping a spawned Tokio task's abort handle.
#[derive(Clone)]
pub struct CancellableHandle {
    abort: AbortHandle,
}

impl CancellableHandle {
    /// Requests cancellation of the underlying Tokio task.
    pub fn cancel(&self) {
        self.abort.abort();
    }

    /// Reports whether the underlying task has finished or been aborted.
    #[allow(dead_code)]
    pub fn is_finished(&self) -> bool {
        self.abort.is_finished()
    }
}

/// Shared multi-threaded Tokio runtime accessible across GPUI windows and views.
#[derive(Clone)]
pub struct AppRuntime {
    runtime: Arc<Runtime>,
    active_oauth: Arc<Mutex<Option<CancellableHandle>>>,
}

impl AppRuntime {
    /// Creates a multi-threaded Tokio runtime dedicated to background I/O and sync tasks.
    pub fn new() -> std::io::Result<Self> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("tasktwine-tokio")
            .enable_all()
            .build()?;
        Ok(Self {
            runtime: Arc::new(runtime),
            active_oauth: Arc::new(Mutex::new(None)),
        })
    }

    /// Spawns an async future onto the shared Tokio runtime and returns its result receiver
    /// alongside a cancellation handle.
    #[allow(dead_code)]
    pub fn spawn_future<F, T>(&self, future: F) -> (async_channel::Receiver<T>, CancellableHandle)
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let (tx, rx) = async_channel::bounded(1);
        let join = self.runtime.spawn(async move {
            let value = future.await;
            let _ = tx.send(value).await;
        });
        (
            rx,
            CancellableHandle {
                abort: join.abort_handle(),
            },
        )
    }

    /// Runs a blocking closure on the Tokio blocking thread pool and returns its result receiver
    /// alongside a cancellation handle.
    pub fn spawn_blocking<F, T>(&self, f: F) -> (async_channel::Receiver<T>, CancellableHandle)
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let (tx, rx) = async_channel::bounded(1);
        let join = self.runtime.spawn_blocking(move || {
            let value = f();
            let _ = tx.send_blocking(value);
        });
        (
            rx,
            CancellableHandle {
                abort: join.abort_handle(),
            },
        )
    }

    /// Registers an active OAuth task handle so quitting or restarting auth cancels the prior task.
    pub fn set_active_oauth(&self, handle: Option<CancellableHandle>) {
        let replaced = {
            let mut slot = self
                .active_oauth
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            std::mem::replace(&mut *slot, handle)
        };
        if let Some(previous) = replaced {
            previous.cancel();
        }
    }

    /// Cancels any active OAuth wait handle registered with the runtime.
    pub fn cancel_active_oauth(&self) {
        let active = {
            let mut slot = self
                .active_oauth
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            slot.take()
        };
        if let Some(handle) = active {
            handle.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::time::Duration;

    use super::AppRuntime;

    #[test]
    fn set_active_oauth_cancels_replaced_handle_and_recovers_poisoned_mutex() {
        let runtime = AppRuntime::new().unwrap();
        let (_rx1, handle1) = runtime.spawn_future(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        let (_rx2, handle2) = runtime.spawn_future(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
        });

        runtime.set_active_oauth(Some(handle1.clone()));
        runtime.set_active_oauth(Some(handle2.clone()));

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !handle1.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            handle1.is_finished(),
            "replaced OAuth handle must be cancelled"
        );
        assert!(
            !handle2.is_finished(),
            "new OAuth handle must remain active"
        );

        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _guard = runtime.active_oauth.lock().unwrap();
            panic!("poison mutex");
        }));

        runtime.cancel_active_oauth();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !handle2.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            handle2.is_finished(),
            "cancel_active_oauth must recover from poisoned mutex"
        );
    }
}
