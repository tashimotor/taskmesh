//! Inter-process advisory file lock guarding concurrent sync runs.

use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use tasktwine_core::error::{Result, TaskTwineError};

const SYNC_BUSY_PREFIX: &str = "sync busy:";

/// Exclusive advisory lock held for the duration of a mutating sync run.
///
/// The underlying OS lock is acquired with [`File::try_lock`] and released when dropped.
pub struct SyncLock {
    file: File,
    path: PathBuf,
}

impl SyncLock {
    /// Attempts to acquire an exclusive non-blocking lock on `path`.
    ///
    /// Returns an error matching [`is_sync_busy_error`] when another holder already owns the lock.
    pub fn try_acquire(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;

        match file.try_lock() {
            Ok(()) => Ok(Self {
                file,
                path: path.to_path_buf(),
            }),
            Err(TryLockError::WouldBlock) => Err(TaskTwineError::Internal(format!(
                "{SYNC_BUSY_PREFIX} another sync is already running (lock: {})",
                path.display()
            ))),
            Err(TryLockError::Error(err)) => Err(TaskTwineError::Io(err)),
        }
    }

    /// Returns the filesystem path of the held lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SyncLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl fmt::Debug for SyncLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyncLock")
            .field("path", &self.path)
            .finish()
    }
}

/// Returns `true` when `err` indicates that another process or task already holds `sync.lock`.
pub fn is_sync_busy_error(err: &TaskTwineError) -> bool {
    matches!(err, TaskTwineError::Internal(message) if message.starts_with(SYNC_BUSY_PREFIX))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use tasktwine_core::error::TaskTwineError;
    use uuid::Uuid;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("tasktwine-lock-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn sync_lock_blocks_concurrent_acquisition_and_releases_on_drop() {
        let dir = TempDir::new();
        let lock_path = dir.0.join("nested").join("sync.lock");

        let first = SyncLock::try_acquire(&lock_path).unwrap();
        assert_eq!(first.path(), lock_path.as_path());
        assert!(lock_path.exists());

        let busy_err = SyncLock::try_acquire(&lock_path).unwrap_err();
        assert!(
            is_sync_busy_error(&busy_err),
            "expected sync busy error, got: {busy_err}"
        );

        let unrelated = TaskTwineError::Internal("something else failed".to_string());
        assert!(!is_sync_busy_error(&unrelated));

        drop(first);

        let second = SyncLock::try_acquire(&lock_path).unwrap();
        assert_eq!(second.path(), lock_path.as_path());
    }
}
