//! Background `CFRunLoop` notification watcher for Apple Reminders and system wake events.

use tasktwine_core::error::Result;
use tokio::sync::mpsc::UnboundedSender;

/// Trigger emitted by [`MacEventWatcher`] when macOS signals a relevant event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonTrigger {
    AppleChanged,
    SystemWake,
}

/// Watches `EKEventStoreChangedNotification` and `NSWorkspaceDidWakeNotification` on a dedicated thread.
///
/// The watcher observes `EKEventStoreChangedNotification` on `NSNotificationCenter::defaultCenter()`
/// with `object: None` without instantiating an `EKEventStore`. EventKit delivers change notifications
/// to this process once `AppleRemindersProvider` lazily initializes its `EKEventStore`.
pub struct MacEventWatcher {
    #[cfg(target_os = "macos")]
    inner: imp::WatcherInner,
}

impl MacEventWatcher {
    /// Starts the notification watcher thread and forwards events to `sender`.
    pub fn start(sender: UnboundedSender<DaemonTrigger>) -> Result<Self> {
        #[cfg(target_os = "macos")]
        {
            Ok(Self {
                inner: imp::WatcherInner::start(sender)?,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = sender;
            Err(tasktwine_core::error::TaskTwineError::Internal(
                "macOS event watcher is unavailable on this platform".to_string(),
            ))
        }
    }

    /// Signals the watcher run loop to exit, removes notification observers, and joins the thread.
    pub fn stop(&mut self) {
        #[cfg(target_os = "macos")]
        self.inner.stop();
    }
}

impl Drop for MacEventWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::c_void;
    use std::ptr::{self, NonNull};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc as std_mpsc};
    use std::thread::{self, JoinHandle};

    use block2::RcBlock;
    use objc2::rc::autoreleasepool;
    use objc2_app_kit::{NSWorkspace, NSWorkspaceDidWakeNotification};
    use objc2_core_foundation::{
        CFRetained, CFRunLoop, CFRunLoopRunResult, CFRunLoopSource, CFRunLoopSourceContext,
        kCFRunLoopDefaultMode,
    };
    use objc2_event_kit::EKEventStoreChangedNotification;
    use objc2_foundation::{NSNotification, NSNotificationCenter};
    use tasktwine_core::error::{Result, TaskTwineError};
    use tokio::sync::mpsc::UnboundedSender;

    use super::DaemonTrigger;

    struct SendCFRunLoop(CFRetained<CFRunLoop>);

    // SAFETY: CoreFoundation documents CFRetain/CFRelease, CFRunLoopStop, and CFRunLoopWakeUp
    // as thread-safe operations across threads.
    unsafe impl Send for SendCFRunLoop {}

    struct SendCFRunLoopSource(CFRetained<CFRunLoopSource>);

    // SAFETY: CoreFoundation documents CFRetain/CFRelease and CFRunLoopSourceSignal as
    // thread-safe operations across threads.
    unsafe impl Send for SendCFRunLoopSource {}

    struct RunLoopHandle {
        run_loop: SendCFRunLoop,
        source: SendCFRunLoopSource,
    }

    struct SharedState {
        stop_requested: AtomicBool,
        handle: Mutex<Option<RunLoopHandle>>,
    }

    pub(super) struct WatcherInner {
        shared: Arc<SharedState>,
        thread: Option<JoinHandle<()>>,
    }

    unsafe extern "C-unwind" fn noop_source_perform(_info: *mut c_void) {}

    impl WatcherInner {
        pub(super) fn start(sender: UnboundedSender<DaemonTrigger>) -> Result<Self> {
            let shared = Arc::new(SharedState {
                stop_requested: AtomicBool::new(false),
                handle: Mutex::new(None),
            });
            let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<()>>(1);
            let thread_shared = Arc::clone(&shared);

            let thread = thread::Builder::new()
                .name("tasktwine-macos-watcher".to_string())
                .spawn(move || run_watcher_thread(thread_shared, sender, ready_tx))
                .map_err(TaskTwineError::Io)?;

            match ready_rx.recv() {
                Ok(Ok(())) => {
                    tracing::debug!("started macOS notification watcher");
                    Ok(Self {
                        shared,
                        thread: Some(thread),
                    })
                }
                Ok(Err(err)) => {
                    let _ = thread.join();
                    Err(err)
                }
                Err(_) => {
                    let _ = thread.join();
                    Err(TaskTwineError::Internal(
                        "macOS notification watcher thread exited before initializing".to_string(),
                    ))
                }
            }
        }

        pub(super) fn stop(&mut self) {
            let Some(thread) = self.thread.take() else {
                return;
            };
            self.shared.stop_requested.store(true, Ordering::Release);
            if let Ok(guard) = self.shared.handle.lock()
                && let Some(handle) = guard.as_ref()
            {
                handle.source.0.signal();
                handle.run_loop.0.stop();
                handle.run_loop.0.wake_up();
            }
            let _ = thread.join();
            tracing::debug!("stopped macOS notification watcher");
        }
    }

    fn run_watcher_thread(
        shared: Arc<SharedState>,
        sender: UnboundedSender<DaemonTrigger>,
        ready_tx: std_mpsc::SyncSender<Result<()>>,
    ) {
        let setup = autoreleasepool(|_| {
            let run_loop = CFRunLoop::current().ok_or_else(|| {
                TaskTwineError::Internal("failed to obtain thread CFRunLoop".to_string())
            })?;
            // SAFETY: CoreFoundation exports kCFRunLoopDefaultMode as an immutable global constant.
            let default_mode = unsafe { kCFRunLoopDefaultMode }.ok_or_else(|| {
                TaskTwineError::Internal("kCFRunLoopDefaultMode is unavailable".to_string())
            })?;

            let mut source_ctx = CFRunLoopSourceContext {
                version: 0,
                info: ptr::null_mut(),
                retain: None,
                release: None,
                copyDescription: None,
                equal: None,
                hash: None,
                schedule: None,
                cancel: None,
                perform: Some(noop_source_perform),
            };
            // SAFETY: `source_ctx` is a valid version-0 context with null `info` and static callbacks.
            let source =
                unsafe { CFRunLoopSource::new(None, 0, &mut source_ctx) }.ok_or_else(|| {
                    TaskTwineError::Internal("failed to create CFRunLoopSource".to_string())
                })?;
            run_loop.add_source(Some(&source), Some(default_mode));

            let default_center = NSNotificationCenter::defaultCenter();
            let event_tx = sender.clone();
            let event_block = RcBlock::new(move |_notification: NonNull<NSNotification>| {
                autoreleasepool(|_| {
                    let _ = event_tx.send(DaemonTrigger::AppleChanged);
                });
            });
            // SAFETY: `EKEventStoreChangedNotification` is an immutable system constant, `queue` is
            // `None` so the block runs on the posting thread, and `event_tx` is `Send + Sync + 'static`.
            let event_observer = unsafe {
                default_center.addObserverForName_object_queue_usingBlock(
                    Some(EKEventStoreChangedNotification),
                    None,
                    None,
                    &event_block,
                )
            };

            let workspace = NSWorkspace::sharedWorkspace();
            let workspace_center = workspace.notificationCenter();
            let wake_tx = sender;
            let wake_block = RcBlock::new(move |_notification: NonNull<NSNotification>| {
                autoreleasepool(|_| {
                    let _ = wake_tx.send(DaemonTrigger::SystemWake);
                });
            });
            // SAFETY: `NSWorkspaceDidWakeNotification` is an immutable system constant, `queue` is
            // `None` so the block runs on the posting thread, and `wake_tx` is `Send + Sync + 'static`.
            let wake_observer = unsafe {
                workspace_center.addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceDidWakeNotification),
                    None,
                    None,
                    &wake_block,
                )
            };

            if let Ok(mut guard) = shared.handle.lock() {
                *guard = Some(RunLoopHandle {
                    run_loop: SendCFRunLoop(run_loop.clone()),
                    source: SendCFRunLoopSource(source.clone()),
                });
            } else {
                // SAFETY: observers were returned by the corresponding notification centers.
                unsafe {
                    default_center.removeObserver(event_observer.as_ref());
                    workspace_center.removeObserver(wake_observer.as_ref());
                }
                run_loop.remove_source(Some(&source), Some(default_mode));
                source.invalidate();
                return Err(TaskTwineError::Internal(
                    "watcher state lock poisoned during startup".to_string(),
                ));
            }

            Ok((
                run_loop,
                default_mode,
                source,
                default_center,
                event_observer,
                workspace_center,
                wake_observer,
            ))
        });

        let (
            run_loop,
            default_mode,
            source,
            default_center,
            event_observer,
            workspace_center,
            wake_observer,
        ) = match setup {
            Ok(handles) => {
                let _ = ready_tx.send(Ok(()));
                handles
            }
            Err(err) => {
                let _ = ready_tx.send(Err(err));
                return;
            }
        };

        while !shared.stop_requested.load(Ordering::Acquire) {
            let result =
                autoreleasepool(|_| CFRunLoop::run_in_mode(Some(default_mode), 3600.0, true));
            if matches!(result, CFRunLoopRunResult::Finished) {
                break;
            }
        }

        autoreleasepool(|_| {
            // SAFETY: each observer is removed from the notification center that registered it,
            // while both centers and observers remain alive on this thread.
            unsafe {
                default_center.removeObserver(event_observer.as_ref());
                workspace_center.removeObserver(wake_observer.as_ref());
            }
            run_loop.remove_source(Some(&source), Some(default_mode));
            source.invalidate();
        });
    }
}
