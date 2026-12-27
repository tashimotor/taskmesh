//! Filesystem path resolution for TaskTwine configuration, state, logs, and locks.

use std::fs;
use std::path::{Path, PathBuf};

use directories::BaseDirs;
use tasktwine_core::config::default_config_path;
use tasktwine_core::error::{Result, TaskTwineError};

/// Resolved filesystem locations used across TaskTwine commands and background services.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub config_path: PathBuf,
    pub data_dir: PathBuf,
    pub state_db_path: PathBuf,
    pub log_dir: PathBuf,
    pub sync_lock_path: PathBuf,
}

impl AppPaths {
    /// Resolves standard TaskTwine configuration, data, database, log, and lock paths.
    pub fn resolve(cli_config: Option<&Path>) -> Result<Self> {
        let base_dirs = BaseDirs::new().ok_or_else(|| {
            TaskTwineError::Config("could not resolve user home directories".to_string())
        })?;
        let config_path = default_config_path(cli_config);
        let data_dir = base_dirs.data_local_dir().join("tasktwine");
        let state_db_path = data_dir.join("state.sqlite3");
        let sync_lock_path = data_dir.join("sync.lock");
        let log_dir = if cfg!(target_os = "macos") {
            base_dirs
                .home_dir()
                .join("Library")
                .join("Logs")
                .join("tasktwine")
        } else {
            data_dir.join("logs")
        };
        Ok(Self {
            config_path,
            data_dir,
            state_db_path,
            log_dir,
            sync_lock_path,
        })
    }
}

/// Converts `path` to an absolute path, canonicalizing it when possible.
pub fn make_absolute_path(path: &Path) -> Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(fs::canonicalize(&joined).unwrap_or(joined))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use uuid::Uuid;

    use super::*;

    #[test]
    fn app_paths_resolve_sets_sync_lock_in_data_dir_and_honors_explicit_config() {
        let explicit_config = std::env::temp_dir()
            .join(format!("tasktwine-paths-test-{}", Uuid::new_v4()))
            .join("custom.toml");

        let paths = AppPaths::resolve(Some(&explicit_config)).unwrap();
        assert_eq!(paths.config_path, explicit_config);
        assert_eq!(paths.state_db_path, paths.data_dir.join("state.sqlite3"));
        assert_eq!(paths.sync_lock_path, paths.data_dir.join("sync.lock"));
        assert!(!paths.log_dir.as_os_str().is_empty());
    }

    #[test]
    fn make_absolute_path_converts_relative_path_to_absolute() {
        let abs = make_absolute_path(Path::new("relative/config.toml")).unwrap();
        assert!(abs.is_absolute());
        assert!(abs.ends_with("relative/config.toml"));
    }
}
