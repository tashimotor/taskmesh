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

    /// Registers an active OAuth task handle so quitting the application can cancel it.
    #[allow(dead_code)]
    pub fn set_active_oauth(&self, handle: Option<CancellableHandle>) {
        if let Ok(mut slot) = self.active_oauth.lock() {
            *slot = handle;
        }
    }

    /// Cancels any active OAuth wait handle registered with the runtime.
    pub fn cancel_active_oauth(&self) {
        if let Ok(mut slot) = self.active_oauth.lock()
            && let Some(handle) = slot.take()
        {
            handle.cancel();
        }
    }
}
