//! LaunchAgent plist rendering, atomic installation, and `launchctl` lifecycle management.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "macos", test))]
use std::time::Duration;

use directories::BaseDirs;
use tasktwine_core::error::{Result, TaskTwineError};
use uuid::Uuid;

/// Default LaunchAgent label for the TaskTwine background daemon.
pub const LAUNCH_AGENT_LABEL: &str = "io.github.tashimotor.tasktwine";

#[cfg(any(target_os = "macos", test))]
const BOOTOUT_POLL_INTERVAL: Duration = Duration::from_millis(50);
#[cfg(any(target_os = "macos", test))]
const BOOTOUT_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(any(target_os = "macos", test))]
const BOOTSTRAP_RETRY_DELAYS: &[Duration] = &[
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(400),
    Duration::from_millis(500),
];

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct CommandOutcome {
    success: bool,
    detail: String,
}

#[cfg(any(target_os = "macos", test))]
trait LaunchctlOps {
    fn is_loaded(&mut self, target: &str) -> Result<bool>;
    fn bootout(&mut self, target: &str) -> Result<CommandOutcome>;
    fn bootstrap(&mut self, domain: &str, plist_path: &str) -> Result<CommandOutcome>;
    fn kickstart(&mut self, target: &str) -> Result<CommandOutcome>;
    fn sleep(&mut self, duration: Duration);
}

#[cfg(any(target_os = "macos", test))]
fn is_bootout_in_progress_error(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("operation already in progress")
        || lower.contains("operation now in progress")
        || lower.contains("boot-out failed: 36")
        || lower.contains("boot-out failed: 37")
}

#[cfg(any(target_os = "macos", test))]
fn is_retryable_bootstrap_error(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("operation already in progress")
        || lower.contains("operation now in progress")
        || lower.contains("bootstrap failed: 37")
        || lower.contains("bootstrap failed: 5")
        || lower.contains("input/output error")
}

#[cfg(any(target_os = "macos", test))]
fn bootout_and_wait(
    ops: &mut impl LaunchctlOps,
    label: &str,
    target: &str,
    poll_interval: Duration,
    timeout: Duration,
) -> Result<()> {
    if !ops.is_loaded(target)? {
        return Ok(());
    }
    let outcome = ops.bootout(target)?;
    if !outcome.success {
        if !ops.is_loaded(target)? {
            return Ok(());
        }
        if !is_bootout_in_progress_error(&outcome.detail) {
            return Err(TaskTwineError::Internal(format!(
                "launchctl bootout failed: {}",
                outcome.detail
            )));
        }
    }

    let mut waited = Duration::ZERO;
    while ops.is_loaded(target)? {
        if waited >= timeout || poll_interval.is_zero() {
            return Err(TaskTwineError::Internal(format!(
                "timed out waiting for LaunchAgent '{label}' to unload after launchctl bootout"
            )));
        }
        ops.sleep(poll_interval);
        waited = waited.saturating_add(poll_interval);
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
fn bootstrap_with_retry(
    ops: &mut impl LaunchctlOps,
    domain: &str,
    plist_path: &str,
    retry_delays: &[Duration],
) -> Result<std::result::Result<(), String>> {
    let mut attempt = 0usize;
    loop {
        let outcome = ops.bootstrap(domain, plist_path)?;
        if outcome.success {
            return Ok(Ok(()));
        }
        if attempt < retry_delays.len() && is_retryable_bootstrap_error(&outcome.detail) {
            ops.sleep(retry_delays[attempt]);
            attempt += 1;
            continue;
        }
        return Ok(Err(outcome.detail));
    }
}

#[cfg(any(target_os = "macos", test))]
fn install_with_ops(
    ops: &mut impl LaunchctlOps,
    label: &str,
    domain: &str,
    plist_path: &str,
    poll_interval: Duration,
    unload_timeout: Duration,
    retry_delays: &[Duration],
) -> Result<()> {
    let target = format!("{domain}/{label}");
    bootout_and_wait(ops, label, &target, poll_interval, unload_timeout)?;
    if let Err(detail) = bootstrap_with_retry(ops, domain, plist_path, retry_delays)? {
        return Err(TaskTwineError::Internal(format!(
            "launchctl bootstrap failed: {detail}"
        )));
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
fn stop_with_ops(
    ops: &mut impl LaunchctlOps,
    label: &str,
    domain: &str,
    poll_interval: Duration,
    unload_timeout: Duration,
) -> Result<()> {
    let target = format!("{domain}/{label}");
    bootout_and_wait(ops, label, &target, poll_interval, unload_timeout)
}

#[cfg(any(target_os = "macos", test))]
fn start_with_ops(
    ops: &mut impl LaunchctlOps,
    label: &str,
    domain: &str,
    plist_path: &str,
    plist_exists: bool,
    retry_delays: &[Duration],
) -> Result<()> {
    let target = format!("{domain}/{label}");
    if ops.is_loaded(&target)? {
        let outcome = ops.kickstart(&target)?;
        if !outcome.success {
            return Err(TaskTwineError::Internal(format!(
                "failed to start LaunchAgent '{label}': {}",
                outcome.detail
            )));
        }
        return Ok(());
    }
    if !plist_exists {
        return Err(TaskTwineError::NotFound(format!(
            "LaunchAgent plist not found at {plist_path}"
        )));
    }
    if let Err(detail) = bootstrap_with_retry(ops, domain, plist_path, retry_delays)? {
        return Err(TaskTwineError::Internal(format!(
            "failed to start LaunchAgent '{label}': {detail}"
        )));
    }
    Ok(())
}

/// Configuration describing a user LaunchAgent installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchAgentConfig {
    pub label: String,
    pub program_path: PathBuf,
    pub config_path: Option<PathBuf>,
    pub log_dir: PathBuf,
    pub plist_path: PathBuf,
}

/// Snapshot returned by [`status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchAgentStatus {
    pub label: String,
    pub installed: bool,
    pub loaded: bool,
    pub detail: Option<String>,
}

impl LaunchAgentConfig {
    /// Builds default LaunchAgent paths for an explicit user home directory.
    pub fn default_for_user_with_home(
        home_dir: &Path,
        program_path: PathBuf,
        config_path: Option<PathBuf>,
    ) -> Result<Self> {
        validate_absolute_path(home_dir, "home_dir")?;
        Ok(Self {
            label: LAUNCH_AGENT_LABEL.to_string(),
            program_path,
            config_path,
            log_dir: home_dir.join("Library").join("Logs").join("tasktwine"),
            plist_path: home_dir
                .join("Library")
                .join("LaunchAgents")
                .join(format!("{LAUNCH_AGENT_LABEL}.plist")),
        })
    }

    /// Builds default LaunchAgent paths for the current user (`~/Library/LaunchAgents/` and `~/Library/Logs/tasktwine/`).
    pub fn default_for_user(program_path: PathBuf, config_path: Option<PathBuf>) -> Result<Self> {
        let base_dirs = BaseDirs::new().ok_or_else(|| {
            TaskTwineError::Config("could not resolve user home directory".to_string())
        })?;
        Self::default_for_user_with_home(base_dirs.home_dir(), program_path, config_path)
    }

    /// Returns the stdout log file path under `log_dir`.
    pub fn stdout_log_path(&self) -> PathBuf {
        self.log_dir.join("launchd.out.log")
    }

    /// Returns the stderr log file path under `log_dir`.
    pub fn stderr_log_path(&self) -> PathBuf {
        self.log_dir.join("launchd.err.log")
    }

    /// Returns `(stdout_log_path, stderr_log_path)`.
    pub fn log_paths(&self) -> (PathBuf, PathBuf) {
        (self.stdout_log_path(), self.stderr_log_path())
    }
}

/// Returns `(stdout_log_path, stderr_log_path)` for `cfg`.
pub fn log_paths(cfg: &LaunchAgentConfig) -> (PathBuf, PathBuf) {
    cfg.log_paths()
}

/// Validates `cfg` and renders a LaunchAgent XML property list document.
pub fn render_plist(cfg: &LaunchAgentConfig) -> Result<String> {
    validate_label(&cfg.label)?;
    let program = validate_absolute_path(&cfg.program_path, "program_path")?;
    let config = cfg
        .config_path
        .as_deref()
        .map(|p| validate_absolute_path(p, "config_path"))
        .transpose()?;
    let _log_dir = validate_absolute_path(&cfg.log_dir, "log_dir")?;
    let _plist_path = validate_absolute_path(&cfg.plist_path, "plist_path")?;

    let stdout_path = cfg.stdout_log_path();
    let stderr_path = cfg.stderr_log_path();
    let stdout = validate_absolute_path(&stdout_path, "stdout_log_path")?;
    let stderr = validate_absolute_path(&stderr_path, "stderr_log_path")?;

    let mut args = format!(
        "        <string>{}</string>\n        <string>daemon</string>\n",
        escape_xml(program)
    );
    if let Some(config_path) = config {
        args.push_str("        <string>--config</string>\n");
        args.push_str(&format!(
            "        <string>{}</string>\n",
            escape_xml(config_path)
        ));
    }

    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{args}    </array>
    <key>KeepAlive</key>
    <true/>
    <key>RunAtLoad</key>
    <true/>
    <key>ProcessType</key>
    <string>Background</string>
    <key>StandardOutPath</key>
    <string>{stdout}</string>
    <key>StandardErrorPath</key>
    <string>{stderr}</string>
</dict>
</plist>
"#,
        label = escape_xml(&cfg.label),
        args = args,
        stdout = escape_xml(stdout),
        stderr = escape_xml(stderr),
    ))
}

/// Creates required directories and writes the rendered plist atomically to `cfg.plist_path`.
pub fn write_plist_atomic(cfg: &LaunchAgentConfig) -> Result<PathBuf> {
    let xml = render_plist(cfg)?;
    fs::create_dir_all(&cfg.log_dir)?;
    let parent = cfg
        .plist_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            TaskTwineError::Config("plist_path must have a parent directory".to_string())
        })?;
    fs::create_dir_all(parent)?;

    let file_name = cfg
        .plist_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("launchd.plist");
    let tmp_path = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4()));

    let write_result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(xml.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, &cfg.plist_path)?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result?;
    Ok(cfg.plist_path.clone())
}

/// Reads the first `<string>` inside `<key>ProgramArguments</key><array>` from `plist_path`.
///
/// Returns `Ok(None)` when `plist_path` does not exist or does not declare a program argument.
pub fn read_installed_program_path(plist_path: &Path) -> Result<Option<PathBuf>> {
    let contents = match fs::read_to_string(plist_path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };

    let Some((_, after_key)) = contents.split_once("<key>ProgramArguments</key>") else {
        return Ok(None);
    };
    let Some(after_array) = after_key.trim_start().strip_prefix("<array>") else {
        return Ok(None);
    };
    let Some((array_body, _)) = after_array.split_once("</array>") else {
        return Ok(None);
    };
    if array_body.trim_start().starts_with("<string/>") {
        return Ok(None);
    }
    let Some((_, after_open)) = array_body.split_once("<string>") else {
        return Ok(None);
    };
    let Some((raw_program, _)) = after_open.split_once("</string>") else {
        return Ok(None);
    };

    let program = unescape_xml(raw_program);
    if program.is_empty() {
        return Ok(None);
    }
    Ok(Some(PathBuf::from(program)))
}

/// Installs the LaunchAgent plist and bootstraps it in the current user's GUI launchd domain.
pub fn install(cfg: &LaunchAgentConfig) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let plist_path = write_plist_atomic(cfg)?;
        let plist_str = validate_absolute_path(&plist_path, "plist_path")?;
        let domain = gui_domain()?;
        install_with_ops(
            &mut imp::SystemLaunchctl,
            &cfg.label,
            &domain,
            plist_str,
            BOOTOUT_POLL_INTERVAL,
            BOOTOUT_WAIT_TIMEOUT,
            BOOTSTRAP_RETRY_DELAYS,
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cfg;
        Err(TaskTwineError::Internal(
            "launchd management is unavailable on this platform".to_string(),
        ))
    }
}

/// Unloads the LaunchAgent if loaded and removes its plist file if present.
pub fn uninstall(cfg: &LaunchAgentConfig) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        validate_label(&cfg.label)?;
        let _ = validate_absolute_path(&cfg.plist_path, "plist_path")?;
        stop(cfg)?;
        match fs::remove_file(&cfg.plist_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cfg;
        Err(TaskTwineError::Internal(
            "launchd management is unavailable on this platform".to_string(),
        ))
    }
}

/// Starts or restarts the LaunchAgent in the current user's GUI launchd domain.
pub fn start(cfg: &LaunchAgentConfig) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        validate_label(&cfg.label)?;
        let plist_str = validate_absolute_path(&cfg.plist_path, "plist_path")?;
        let domain = gui_domain()?;
        start_with_ops(
            &mut imp::SystemLaunchctl,
            &cfg.label,
            &domain,
            plist_str,
            cfg.plist_path.exists(),
            BOOTSTRAP_RETRY_DELAYS,
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cfg;
        Err(TaskTwineError::Internal(
            "launchd management is unavailable on this platform".to_string(),
        ))
    }
}

/// Stops (boots out) the LaunchAgent if currently loaded.
pub fn stop(cfg: &LaunchAgentConfig) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        validate_label(&cfg.label)?;
        let domain = gui_domain()?;
        stop_with_ops(
            &mut imp::SystemLaunchctl,
            &cfg.label,
            &domain,
            BOOTOUT_POLL_INTERVAL,
            BOOTOUT_WAIT_TIMEOUT,
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cfg;
        Err(TaskTwineError::Internal(
            "launchd management is unavailable on this platform".to_string(),
        ))
    }
}

/// Queries whether the LaunchAgent plist exists and whether launchd currently has it loaded.
pub fn status(cfg: &LaunchAgentConfig) -> Result<LaunchAgentStatus> {
    #[cfg(target_os = "macos")]
    {
        validate_label(&cfg.label)?;
        let domain = gui_domain()?;
        let target = format!("{domain}/{}", cfg.label);
        let output = imp::run_launchctl(&["print", &target])?;
        let loaded = output.status.success();
        let detail = if loaded {
            let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
            (!text.is_empty()).then_some(text)
        } else {
            let text = String::from_utf8_lossy(&output.stderr).trim().to_string();
            (!text.is_empty()).then_some(text)
        };
        Ok(LaunchAgentStatus {
            label: cfg.label.clone(),
            installed: cfg.plist_path.exists(),
            loaded,
            detail,
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cfg;
        Err(TaskTwineError::Internal(
            "launchd management is unavailable on this platform".to_string(),
        ))
    }
}

#[cfg(target_os = "macos")]
fn gui_domain() -> Result<String> {
    let uid = imp::current_uid()?;
    Ok(format!("gui/{uid}"))
}

fn validate_label(label: &str) -> Result<()> {
    if label.is_empty()
        || label
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '/' || c == '\\')
    {
        return Err(TaskTwineError::Config(format!(
            "invalid LaunchAgent label '{label}'"
        )));
    }
    Ok(())
}

fn validate_absolute_path<'a>(path: &'a Path, field: &str) -> Result<&'a str> {
    let raw = path
        .to_str()
        .ok_or_else(|| TaskTwineError::Config(format!("{field} must be valid UTF-8")))?;
    if raw.is_empty() {
        return Err(TaskTwineError::Config(format!("{field} must not be empty")));
    }
    if raw.chars().any(char::is_control) {
        return Err(TaskTwineError::Config(format!(
            "{field} must not contain control characters"
        )));
    }
    if !path.is_absolute() {
        return Err(TaskTwineError::Config(format!(
            "{field} must be an absolute path"
        )));
    }
    Ok(raw)
}

fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        let after_amp = &rest[amp_idx..];
        if let Some(tail) = after_amp.strip_prefix("&amp;") {
            out.push('&');
            rest = tail;
        } else if let Some(tail) = after_amp.strip_prefix("&lt;") {
            out.push('<');
            rest = tail;
        } else if let Some(tail) = after_amp.strip_prefix("&gt;") {
            out.push('>');
            rest = tail;
        } else if let Some(tail) = after_amp.strip_prefix("&quot;") {
            out.push('"');
            rest = tail;
        } else if let Some(tail) = after_amp.strip_prefix("&apos;") {
            out.push('\'');
            rest = tail;
        } else {
            out.push('&');
            rest = &after_amp[1..];
        }
    }
    out.push_str(rest);
    out
}

#[cfg(target_os = "macos")]
mod imp {
    use std::process::{Command, Output};
    use std::time::Duration;

    use tasktwine_core::error::{Result, TaskTwineError};

    use super::{CommandOutcome, LaunchctlOps};

    pub(super) struct SystemLaunchctl;

    impl LaunchctlOps for SystemLaunchctl {
        fn is_loaded(&mut self, target: &str) -> Result<bool> {
            Ok(run_launchctl(&["print", target])?.status.success())
        }

        fn bootout(&mut self, target: &str) -> Result<CommandOutcome> {
            run_launchctl_outcome(&["bootout", target])
        }

        fn bootstrap(&mut self, domain: &str, plist_path: &str) -> Result<CommandOutcome> {
            run_launchctl_outcome(&["bootstrap", domain, plist_path])
        }

        fn kickstart(&mut self, target: &str) -> Result<CommandOutcome> {
            run_launchctl_outcome(&["kickstart", "-k", target])
        }

        fn sleep(&mut self, duration: Duration) {
            std::thread::sleep(duration);
        }
    }

    pub(super) fn current_uid() -> Result<String> {
        let output = Command::new("id").arg("-u").output()?;
        if !output.status.success() {
            return Err(TaskTwineError::Internal(format!(
                "failed to determine current user ID: {}",
                command_error_summary(&output)
            )));
        }
        let uid = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if uid.is_empty() || !uid.bytes().all(|b| b.is_ascii_digit()) {
            return Err(TaskTwineError::Internal(format!(
                "unexpected user ID output '{uid}'"
            )));
        }
        Ok(uid)
    }

    pub(super) fn run_launchctl(args: &[&str]) -> Result<Output> {
        Ok(Command::new("launchctl").args(args).output()?)
    }

    fn run_launchctl_outcome(args: &[&str]) -> Result<CommandOutcome> {
        let output = run_launchctl(args)?;
        Ok(CommandOutcome {
            success: output.status.success(),
            detail: command_error_summary(&output),
        })
    }

    pub(super) fn command_error_summary(output: &Output) -> String {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if !stderr.is_empty() {
            return stderr;
        }
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !stdout.is_empty() {
            return stdout;
        }
        format!("exit status {}", output.status)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use uuid::Uuid;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("tasktwine-launchd-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_config(config_path: Option<PathBuf>) -> LaunchAgentConfig {
        LaunchAgentConfig {
            label: LAUNCH_AGENT_LABEL.to_string(),
            program_path: PathBuf::from("/Users/alice/.local/bin/tasktwine"),
            config_path,
            log_dir: PathBuf::from("/Users/alice/Library/Logs/tasktwine"),
            plist_path: PathBuf::from(
                "/Users/alice/Library/LaunchAgents/io.github.tashimotor.tasktwine.plist",
            ),
        }
    }

    #[test]
    fn default_for_user_with_home_builds_expected_paths() {
        let cfg = LaunchAgentConfig::default_for_user_with_home(
            Path::new("/Users/alice"),
            PathBuf::from("/Users/alice/.local/bin/tasktwine"),
            Some(PathBuf::from("/Users/alice/.config/tasktwine/config.toml")),
        )
        .unwrap();

        assert_eq!(cfg.label, LAUNCH_AGENT_LABEL);
        assert_eq!(
            cfg.plist_path,
            PathBuf::from("/Users/alice/Library/LaunchAgents/io.github.tashimotor.tasktwine.plist")
        );
        assert_eq!(
            cfg.log_dir,
            PathBuf::from("/Users/alice/Library/Logs/tasktwine")
        );
        assert_eq!(
            log_paths(&cfg),
            (
                PathBuf::from("/Users/alice/Library/Logs/tasktwine/launchd.out.log"),
                PathBuf::from("/Users/alice/Library/Logs/tasktwine/launchd.err.log"),
            )
        );
    }

    #[test]
    fn default_for_user_with_home_rejects_relative_or_empty_home() {
        for bad in ["", "relative/home", "/Users/alice\n"] {
            assert!(
                matches!(
                    LaunchAgentConfig::default_for_user_with_home(
                        Path::new(bad),
                        PathBuf::from("/usr/local/bin/tasktwine"),
                        None,
                    ),
                    Err(TaskTwineError::Config(_))
                ),
                "expected config error for home '{bad}'"
            );
        }
    }

    #[test]
    fn render_plist_without_config_contains_required_keys() {
        let xml = render_plist(&sample_config(None)).unwrap();

        assert!(xml.starts_with(r#"<?xml version="1.0" encoding="UTF-8"?>"#));
        assert!(xml.contains("<key>Label</key>"));
        assert!(xml.contains("<string>io.github.tashimotor.tasktwine</string>"));
        assert!(xml.contains("<key>ProgramArguments</key>"));
        assert!(xml.contains("<string>/Users/alice/.local/bin/tasktwine</string>"));
        assert!(xml.contains("<string>daemon</string>"));
        assert!(!xml.contains("--config"));
        assert!(xml.contains("<key>KeepAlive</key>\n    <true/>"));
        assert!(xml.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(xml.contains("<key>ProcessType</key>\n    <string>Background</string>"));
        assert!(xml.contains(
            "<key>StandardOutPath</key>\n    <string>/Users/alice/Library/Logs/tasktwine/launchd.out.log</string>"
        ));
        assert!(xml.contains(
            "<key>StandardErrorPath</key>\n    <string>/Users/alice/Library/Logs/tasktwine/launchd.err.log</string>"
        ));
    }

    #[test]
    fn render_plist_includes_config_argument_when_present() {
        let xml = render_plist(&sample_config(Some(PathBuf::from(
            "/etc/tasktwine/custom.toml",
        ))))
        .unwrap();

        assert!(xml.contains("<string>--config</string>"));
        assert!(xml.contains("<string>/etc/tasktwine/custom.toml</string>"));
    }

    #[test]
    fn render_plist_escapes_xml_special_characters() {
        let cfg = LaunchAgentConfig {
            label: LAUNCH_AGENT_LABEL.to_string(),
            program_path: PathBuf::from(r#"/Applications/A&B <bin> "1" '2'/tasktwine"#),
            config_path: Some(PathBuf::from(r#"/tmp/cfg&1<2>"3"'4'.toml"#)),
            log_dir: PathBuf::from(r#"/tmp/logs & <dir> "x" 'y'"#),
            plist_path: PathBuf::from("/tmp/test.plist"),
        };

        let xml = render_plist(&cfg).unwrap();
        assert!(
            xml.contains("/Applications/A&amp;B &lt;bin&gt; &quot;1&quot; &apos;2&apos;/tasktwine")
        );
        assert!(xml.contains("/tmp/cfg&amp;1&lt;2&gt;&quot;3&quot;&apos;4&apos;.toml"));
        assert!(
            xml.contains("/tmp/logs &amp; &lt;dir&gt; &quot;x&quot; &apos;y&apos;/launchd.out.log")
        );
        assert!(
            xml.contains("/tmp/logs &amp; &lt;dir&gt; &quot;x&quot; &apos;y&apos;/launchd.err.log")
        );
    }

    #[test]
    fn render_plist_rejects_relative_empty_and_control_char_paths() {
        let mut relative_program = sample_config(None);
        relative_program.program_path = PathBuf::from("bin/tasktwine");
        assert!(matches!(
            render_plist(&relative_program),
            Err(TaskTwineError::Config(_))
        ));

        let mut relative_config = sample_config(Some(PathBuf::from("config.toml")));
        assert!(matches!(
            render_plist(&relative_config),
            Err(TaskTwineError::Config(_))
        ));

        relative_config.config_path = Some(PathBuf::from(""));
        assert!(matches!(
            render_plist(&relative_config),
            Err(TaskTwineError::Config(_))
        ));

        let mut relative_logs = sample_config(None);
        relative_logs.log_dir = PathBuf::from("Library/Logs/tasktwine");
        assert!(matches!(
            render_plist(&relative_logs),
            Err(TaskTwineError::Config(_))
        ));

        let mut relative_plist = sample_config(None);
        relative_plist.plist_path = PathBuf::from("LaunchAgents/tasktwine.plist");
        assert!(matches!(
            render_plist(&relative_plist),
            Err(TaskTwineError::Config(_))
        ));

        for ctrl in ["\n", "\r", "\t", "\0", "\x1b"] {
            let mut bad_program = sample_config(None);
            bad_program.program_path = PathBuf::from(format!("/usr/bin/task{ctrl}mesh"));
            assert!(matches!(
                render_plist(&bad_program),
                Err(TaskTwineError::Config(_))
            ));

            let mut bad_cfg = sample_config(Some(PathBuf::from(format!("/tmp/c{ctrl}.toml"))));
            assert!(matches!(
                render_plist(&bad_cfg),
                Err(TaskTwineError::Config(_))
            ));
            bad_cfg.config_path = None;
            bad_cfg.log_dir = PathBuf::from(format!("/tmp/log{ctrl}dir"));
            assert!(matches!(
                render_plist(&bad_cfg),
                Err(TaskTwineError::Config(_))
            ));
        }

        let mut bad_label = sample_config(None);
        bad_label.label = "invalid label/name".to_string();
        assert!(matches!(
            render_plist(&bad_label),
            Err(TaskTwineError::Config(_))
        ));
    }

    #[test]
    fn write_plist_atomic_creates_dirs_writes_plist_and_leaves_no_temp_files() {
        let dir = TempDir::new();
        let plist_dir = dir.0.join("Library").join("LaunchAgents");
        let log_dir = dir.0.join("Library").join("Logs").join("tasktwine");
        let plist_path = plist_dir.join(format!("{LAUNCH_AGENT_LABEL}.plist"));
        let cfg = LaunchAgentConfig {
            label: LAUNCH_AGENT_LABEL.to_string(),
            program_path: dir.0.join("bin").join("tasktwine"),
            config_path: Some(dir.0.join("config.toml")),
            log_dir: log_dir.clone(),
            plist_path: plist_path.clone(),
        };

        let written = write_plist_atomic(&cfg).unwrap();
        assert_eq!(written, plist_path);
        assert!(log_dir.is_dir());
        assert_eq!(
            fs::read_to_string(&plist_path).unwrap(),
            render_plist(&cfg).unwrap()
        );

        let entries: Vec<_> = fs::read_dir(&plist_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);

        // Overwrite leaves a single plist file.
        let updated = LaunchAgentConfig {
            config_path: None,
            ..cfg
        };
        write_plist_atomic(&updated).unwrap();
        assert_eq!(
            fs::read_to_string(&plist_path).unwrap(),
            render_plist(&updated).unwrap()
        );
        let entries: Vec<_> = fs::read_dir(&plist_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);
    }

    struct MockLaunchctl {
        loaded_sequence: std::collections::VecDeque<bool>,
        last_loaded: bool,
        bootout_results: std::collections::VecDeque<CommandOutcome>,
        bootstrap_results: std::collections::VecDeque<CommandOutcome>,
        kickstart_results: std::collections::VecDeque<CommandOutcome>,
        fail_bootstrap_while_loaded: bool,
        calls: Vec<String>,
        sleeps: Vec<Duration>,
    }

    impl MockLaunchctl {
        fn new(loaded_sequence: impl Into<Vec<bool>>) -> Self {
            let seq: std::collections::VecDeque<bool> = loaded_sequence.into().into();
            let last_loaded = seq.back().copied().unwrap_or(false);
            Self {
                loaded_sequence: seq,
                last_loaded,
                bootout_results: std::collections::VecDeque::new(),
                bootstrap_results: std::collections::VecDeque::new(),
                kickstart_results: std::collections::VecDeque::new(),
                fail_bootstrap_while_loaded: false,
                calls: Vec::new(),
                sleeps: Vec::new(),
            }
        }

        fn current_loaded(&self) -> bool {
            self.loaded_sequence
                .front()
                .copied()
                .unwrap_or(self.last_loaded)
        }
    }

    impl LaunchctlOps for MockLaunchctl {
        fn is_loaded(&mut self, target: &str) -> Result<bool> {
            self.calls.push(format!("is_loaded:{target}"));
            let value = self.loaded_sequence.pop_front().unwrap_or(self.last_loaded);
            self.last_loaded = value;
            Ok(value)
        }

        fn bootout(&mut self, target: &str) -> Result<CommandOutcome> {
            self.calls.push(format!("bootout:{target}"));
            Ok(self.bootout_results.pop_front().unwrap_or(CommandOutcome {
                success: true,
                detail: String::new(),
            }))
        }

        fn bootstrap(&mut self, domain: &str, plist_path: &str) -> Result<CommandOutcome> {
            self.calls.push(format!("bootstrap:{domain}:{plist_path}"));
            if self.fail_bootstrap_while_loaded && self.current_loaded() {
                return Ok(CommandOutcome {
                    success: false,
                    detail: "Bootstrap failed: 37: Operation already in progress".to_string(),
                });
            }
            Ok(self
                .bootstrap_results
                .pop_front()
                .unwrap_or(CommandOutcome {
                    success: true,
                    detail: String::new(),
                }))
        }

        fn kickstart(&mut self, target: &str) -> Result<CommandOutcome> {
            self.calls.push(format!("kickstart:{target}"));
            Ok(self
                .kickstart_results
                .pop_front()
                .unwrap_or(CommandOutcome {
                    success: true,
                    detail: String::new(),
                }))
        }

        fn sleep(&mut self, duration: Duration) {
            self.calls.push(format!("sleep:{}ms", duration.as_millis()));
            self.sleeps.push(duration);
        }
    }

    #[test]
    fn install_waits_for_bootout_unload_before_bootstrap() {
        let mut ops = MockLaunchctl::new([true, true, true, false]);
        ops.fail_bootstrap_while_loaded = true;

        install_with_ops(
            &mut ops,
            LAUNCH_AGENT_LABEL,
            "gui/501",
            "/tmp/test.plist",
            Duration::from_millis(50),
            Duration::from_millis(500),
            BOOTSTRAP_RETRY_DELAYS,
        )
        .unwrap();

        assert_eq!(ops.sleeps.len(), 2);
        let bootout_idx = ops
            .calls
            .iter()
            .position(|c| c.starts_with("bootout:"))
            .unwrap();
        let bootstrap_idx = ops
            .calls
            .iter()
            .position(|c| c.starts_with("bootstrap:"))
            .unwrap();
        assert!(bootout_idx < bootstrap_idx);
        assert_eq!(
            ops.calls
                .iter()
                .filter(|c| c.starts_with("bootstrap:"))
                .count(),
            1
        );
    }

    #[test]
    fn install_retries_transient_bootstrap_errors() {
        let mut ops = MockLaunchctl::new([false]);
        ops.bootstrap_results.push_back(CommandOutcome {
            success: false,
            detail: "Bootstrap failed: 37: Operation already in progress".to_string(),
        });
        ops.bootstrap_results.push_back(CommandOutcome {
            success: false,
            detail: "Bootstrap failed: 5: Input/output error".to_string(),
        });
        ops.bootstrap_results.push_back(CommandOutcome {
            success: true,
            detail: String::new(),
        });

        install_with_ops(
            &mut ops,
            LAUNCH_AGENT_LABEL,
            "gui/501",
            "/tmp/test.plist",
            Duration::from_millis(50),
            Duration::from_millis(500),
            BOOTSTRAP_RETRY_DELAYS,
        )
        .unwrap();

        assert_eq!(ops.sleeps.len(), 2);
        assert_eq!(
            ops.calls
                .iter()
                .filter(|c| c.starts_with("bootstrap:"))
                .count(),
            3
        );
    }

    #[test]
    fn install_does_not_retry_permanent_bootstrap_error() {
        let mut ops = MockLaunchctl::new([false]);
        ops.bootstrap_results.push_back(CommandOutcome {
            success: false,
            detail: "Bootstrap failed: 125: Domain does not support specified action".to_string(),
        });

        let err = install_with_ops(
            &mut ops,
            LAUNCH_AGENT_LABEL,
            "gui/501",
            "/tmp/test.plist",
            Duration::from_millis(50),
            Duration::from_millis(500),
            BOOTSTRAP_RETRY_DELAYS,
        )
        .unwrap_err();

        assert!(matches!(err, TaskTwineError::Internal(_)));
        assert!(err.to_string().contains("launchctl bootstrap failed:"));
        assert!(ops.sleeps.is_empty());
        assert_eq!(
            ops.calls
                .iter()
                .filter(|c| c.starts_with("bootstrap:"))
                .count(),
            1
        );
    }

    #[test]
    fn install_errors_when_bootout_unload_times_out() {
        let mut ops = MockLaunchctl::new([true]);

        let err = install_with_ops(
            &mut ops,
            LAUNCH_AGENT_LABEL,
            "gui/501",
            "/tmp/test.plist",
            Duration::from_millis(50),
            Duration::from_millis(100),
            BOOTSTRAP_RETRY_DELAYS,
        )
        .unwrap_err();

        assert!(matches!(err, TaskTwineError::Internal(_)));
        assert!(err.to_string().contains("timed out waiting"));
        assert!(
            !ops.calls.iter().any(|c| c.starts_with("bootstrap:")),
            "expected zero bootstrap calls on unload timeout"
        );
    }

    #[test]
    fn stop_waits_for_unload_after_bootout() {
        let mut ops = MockLaunchctl::new([true, true, false]);

        stop_with_ops(
            &mut ops,
            LAUNCH_AGENT_LABEL,
            "gui/501",
            Duration::from_millis(50),
            Duration::from_millis(500),
        )
        .unwrap();

        assert_eq!(ops.sleeps.len(), 1);
    }

    #[test]
    fn stop_tolerates_service_disappearing_before_bootout_and_propagates_real_errors() {
        let mut disappeared = MockLaunchctl::new([true, false]);
        disappeared.bootout_results.push_back(CommandOutcome {
            success: false,
            detail: "Boot-out failed: 3: No such process".to_string(),
        });
        stop_with_ops(
            &mut disappeared,
            LAUNCH_AGENT_LABEL,
            "gui/501",
            Duration::from_millis(50),
            Duration::from_millis(500),
        )
        .unwrap();
        assert!(disappeared.sleeps.is_empty());

        let mut real_error = MockLaunchctl::new([true, true]);
        real_error.bootout_results.push_back(CommandOutcome {
            success: false,
            detail: "Boot-out failed: 1: Operation not permitted".to_string(),
        });
        let err = stop_with_ops(
            &mut real_error,
            LAUNCH_AGENT_LABEL,
            "gui/501",
            Duration::from_millis(50),
            Duration::from_millis(500),
        )
        .unwrap_err();
        assert!(matches!(err, TaskTwineError::Internal(_)));
        assert!(err.to_string().contains("launchctl bootout failed"));

        let mut in_progress = MockLaunchctl::new([true, true, true, false]);
        in_progress.bootout_results.push_back(CommandOutcome {
            success: false,
            detail: "Boot-out failed: 37: Operation already in progress".to_string(),
        });
        stop_with_ops(
            &mut in_progress,
            LAUNCH_AGENT_LABEL,
            "gui/501",
            Duration::from_millis(50),
            Duration::from_millis(500),
        )
        .unwrap();
        assert_eq!(in_progress.sleeps.len(), 1);
    }

    #[test]
    fn start_retries_transient_bootstrap_error_when_unloaded() {
        let mut ops = MockLaunchctl::new([false]);
        ops.bootstrap_results.push_back(CommandOutcome {
            success: false,
            detail: "Bootstrap failed: 37: Operation already in progress".to_string(),
        });
        ops.bootstrap_results.push_back(CommandOutcome {
            success: true,
            detail: String::new(),
        });

        start_with_ops(
            &mut ops,
            LAUNCH_AGENT_LABEL,
            "gui/501",
            "/tmp/test.plist",
            true,
            BOOTSTRAP_RETRY_DELAYS,
        )
        .unwrap();

        assert_eq!(ops.sleeps.len(), 1);
        assert_eq!(
            ops.calls
                .iter()
                .filter(|c| c.starts_with("bootstrap:"))
                .count(),
            2
        );
    }

    #[test]
    fn read_installed_program_path_parses_rendered_and_escaped_plist() {
        let dir = TempDir::new();

        let missing_plist = dir.0.join("missing.plist");
        assert_eq!(read_installed_program_path(&missing_plist).unwrap(), None);

        let plain_plist = dir.0.join("plain.plist");
        let plain_program = PathBuf::from("/Applications/TaskTwine.app/Contents/MacOS/tasktwine");
        let plain_cfg = LaunchAgentConfig {
            label: LAUNCH_AGENT_LABEL.to_string(),
            program_path: plain_program.clone(),
            config_path: None,
            log_dir: dir.0.join("logs"),
            plist_path: plain_plist.clone(),
        };
        write_plist_atomic(&plain_cfg).unwrap();
        assert_eq!(
            read_installed_program_path(&plain_plist).unwrap(),
            Some(plain_program)
        );

        let escaped_plist = dir.0.join("escaped.plist");
        let escaped_program = PathBuf::from(r#"/Applications/A&B <bin> '1' "2"/tasktwine"#);
        let escaped_cfg = LaunchAgentConfig {
            label: LAUNCH_AGENT_LABEL.to_string(),
            program_path: escaped_program.clone(),
            config_path: Some(dir.0.join("config.toml")),
            log_dir: dir.0.join("logs"),
            plist_path: escaped_plist.clone(),
        };
        write_plist_atomic(&escaped_cfg).unwrap();
        assert_eq!(
            read_installed_program_path(&escaped_plist).unwrap(),
            Some(escaped_program)
        );
    }
}
