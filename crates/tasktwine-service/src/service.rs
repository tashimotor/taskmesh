//! Background service lifecycle wrappers and daemon log tailing helpers.

use std::fs;
use std::path::{Path, PathBuf};

use tasktwine_core::error::Result;

use crate::platform;
pub use crate::platform::ServiceStatusInfo;

/// Filename prefix used by rolling daily daemon logs.
pub const APP_LOG_PREFIX: &str = "tasktwine.log";
/// Filename used for background service standard error output.
pub const LAUNCHD_STDERR_LOG: &str = "launchd.err.log";
/// Filename used for background service standard output.
pub const LAUNCHD_STDOUT_LOG: &str = "launchd.out.log";

/// Trailing lines captured from a single service or daemon log file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogFileSnapshot {
    pub name: String,
    pub path: PathBuf,
    pub lines: Vec<String>,
}

/// Installs and starts the background service, returning the service definition path.
pub fn service_install(
    explicit_config: Option<&Path>,
    daemon_binary: Option<&Path>,
) -> Result<PathBuf> {
    platform::service_install(explicit_config, daemon_binary)
}

/// Stops and removes the background service definition.
pub fn service_uninstall(explicit_config: Option<&Path>) -> Result<()> {
    platform::service_uninstall(explicit_config)
}

/// Starts or restarts the installed background service.
pub fn service_start(explicit_config: Option<&Path>) -> Result<()> {
    platform::service_start(explicit_config)
}

/// Stops the running background service.
pub fn service_stop(explicit_config: Option<&Path>) -> Result<()> {
    platform::service_stop(explicit_config)
}

/// Queries the installation and runtime status of the background service.
pub fn service_status(explicit_config: Option<&Path>) -> Result<ServiceStatusInfo> {
    platform::service_status(explicit_config)
}

/// Reads up to `max_lines` trailing lines from the newest daily log and non-empty stderr/stdout logs.
pub fn read_service_logs(log_dir: &Path, max_lines: usize) -> Result<Vec<LogFileSnapshot>> {
    let mut targets = Vec::new();
    if let Some(daily) = latest_daily_log_file(log_dir) {
        targets.push(daily);
    }
    let stderr_log = log_dir.join(LAUNCHD_STDERR_LOG);
    if stderr_log.exists() && fs::metadata(&stderr_log).is_ok_and(|m| m.len() > 0) {
        targets.push(stderr_log);
    }
    let stdout_log = log_dir.join(LAUNCHD_STDOUT_LOG);
    if stdout_log.exists() && fs::metadata(&stdout_log).is_ok_and(|m| m.len() > 0) {
        targets.push(stdout_log);
    }

    let mut snapshots = Vec::with_capacity(targets.len());
    for path in targets {
        let bytes = fs::read(&path)?;
        let content = String::from_utf8_lossy(&bytes);
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let lines = tail_lines(&content, max_lines)
            .into_iter()
            .map(str::to_string)
            .collect();
        snapshots.push(LogFileSnapshot { name, path, lines });
    }
    Ok(snapshots)
}

/// Returns the newest matching `tasktwine.log` or `tasktwine.log.*` file inside `log_dir`.
pub fn latest_daily_log_file(log_dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(log_dir).ok()?;
    let mut matches: Vec<(String, PathBuf)> = entries
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file() {
                return None;
            }
            let name = entry.file_name().into_string().ok()?;
            if name == APP_LOG_PREFIX || name.starts_with("tasktwine.log.") {
                Some((name, path))
            } else {
                None
            }
        })
        .collect();
    matches.sort_by(|a, b| a.0.cmp(&b.0));
    matches.pop().map(|(_, path)| path)
}

/// Returns up to `max_lines` trailing lines from `content`.
pub fn tail_lines(content: &str, max_lines: usize) -> Vec<&str> {
    if max_lines == 0 {
        return Vec::new();
    }
    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].to_vec()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    struct TempLogDir(PathBuf);

    impl TempLogDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tasktwine-service-logs-{label}-{}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempLogDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn tail_lines_returns_expected_slice() {
        let sample = "line1\nline2\nline3\nline4\n";
        assert_eq!(tail_lines(sample, 0), Vec::<&str>::new());
        assert_eq!(tail_lines(sample, 2), vec!["line3", "line4"]);
        assert_eq!(
            tail_lines(sample, 10),
            vec!["line1", "line2", "line3", "line4"]
        );
        assert_eq!(tail_lines("", 5), Vec::<&str>::new());
    }

    #[test]
    fn latest_daily_log_file_selects_newest_matching_name() {
        let dir = TempLogDir::new("latest");
        fs::write(dir.0.join("tasktwine.log.2026-12-20"), "old").unwrap();
        fs::write(dir.0.join("tasktwine.log.2026-12-25"), "new").unwrap();
        fs::write(dir.0.join("other.log"), "ignore").unwrap();

        let latest = latest_daily_log_file(&dir.0).unwrap();
        assert_eq!(
            latest.file_name().and_then(|s| s.to_str()),
            Some("tasktwine.log.2026-12-25")
        );
    }

    #[test]
    fn read_service_logs_reads_daily_stderr_and_stdout_tails() {
        let missing = std::env::temp_dir().join(format!(
            "tasktwine-service-logs-missing-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        assert!(read_service_logs(&missing, 10).unwrap().is_empty());

        let dir = TempLogDir::new("read-all");
        fs::write(dir.0.join("tasktwine.log.2026-12-20"), "old-1\nold-2\n").unwrap();
        fs::write(
            dir.0.join("tasktwine.log.2026-12-25"),
            "app-1\napp-2\napp-3\napp-4\n",
        )
        .unwrap();
        fs::write(dir.0.join("other.log"), "ignore\n").unwrap();
        fs::write(dir.0.join(LAUNCHD_STDERR_LOG), "").unwrap();
        fs::write(dir.0.join(LAUNCHD_STDOUT_LOG), "").unwrap();

        let only_daily = read_service_logs(&dir.0, 2).unwrap();
        assert_eq!(only_daily.len(), 1);
        assert_eq!(only_daily[0].name, "tasktwine.log.2026-12-25");
        assert_eq!(only_daily[0].lines, vec!["app-3", "app-4"]);

        fs::write(dir.0.join(LAUNCHD_STDERR_LOG), "err-1\nerr-2\nerr-3\n").unwrap();
        fs::write(dir.0.join(LAUNCHD_STDOUT_LOG), "out-1\nout-2\nout-3\n").unwrap();

        let all = read_service_logs(&dir.0, 2).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].name, "tasktwine.log.2026-12-25");
        assert_eq!(all[0].lines, vec!["app-3", "app-4"]);
        assert_eq!(all[1].name, LAUNCHD_STDERR_LOG);
        assert_eq!(all[1].lines, vec!["err-2", "err-3"]);
        assert_eq!(all[2].name, LAUNCHD_STDOUT_LOG);
        assert_eq!(all[2].lines, vec!["out-2", "out-3"]);

        // Non-UTF-8 byte in stderr log must still produce a readable lossy snapshot.
        fs::write(dir.0.join(LAUNCHD_STDERR_LOG), b"err-ok\nbad-\xff-line\n").unwrap();
        let lossy = read_service_logs(&dir.0, 2).unwrap();
        assert_eq!(lossy[1].name, LAUNCHD_STDERR_LOG);
        assert_eq!(lossy[1].lines.len(), 2);
        assert_eq!(lossy[1].lines[0], "err-ok");
        assert!(lossy[1].lines[1].contains("bad-"));
    }
}
