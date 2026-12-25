//! LaunchAgent plist rendering, atomic installation, and `launchctl` lifecycle management.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use directories::BaseDirs;
use taskmesh_core::error::{Result, TaskMeshError};
use uuid::Uuid;

/// Default LaunchAgent label for the TaskMesh background daemon.
pub const LAUNCH_AGENT_LABEL: &str = "io.github.tashimotor.taskmesh";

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
            log_dir: home_dir.join("Library").join("Logs").join("taskmesh"),
            plist_path: home_dir
                .join("Library")
                .join("LaunchAgents")
                .join(format!("{LAUNCH_AGENT_LABEL}.plist")),
        })
    }

    /// Builds default LaunchAgent paths for the current user (`~/Library/LaunchAgents/` and `~/Library/Logs/taskmesh/`).
    pub fn default_for_user(program_path: PathBuf, config_path: Option<PathBuf>) -> Result<Self> {
        let base_dirs = BaseDirs::new().ok_or_else(|| {
            TaskMeshError::Config("could not resolve user home directory".to_string())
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
            TaskMeshError::Config("plist_path must have a parent directory".to_string())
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

/// Installs the LaunchAgent plist and bootstraps it in the current user's GUI launchd domain.
pub fn install(cfg: &LaunchAgentConfig) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let plist_path = write_plist_atomic(cfg)?;
        let plist_str = validate_absolute_path(&plist_path, "plist_path")?;
        let domain = gui_domain()?;
        let target = format!("{domain}/{}", cfg.label);

        if imp::is_loaded(&target)? {
            let _ = imp::run_launchctl(&["bootout", &target])?;
        }

        let output = imp::run_launchctl(&["bootstrap", &domain, plist_str])?;
        if !output.status.success() {
            return Err(TaskMeshError::Internal(format!(
                "launchctl bootstrap failed: {}",
                imp::command_error_summary(&output)
            )));
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cfg;
        Err(TaskMeshError::Internal(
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
        Err(TaskMeshError::Internal(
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
        let target = format!("{domain}/{}", cfg.label);

        let output = if imp::is_loaded(&target)? {
            imp::run_launchctl(&["kickstart", "-k", &target])?
        } else {
            if !cfg.plist_path.exists() {
                return Err(TaskMeshError::NotFound(format!(
                    "LaunchAgent plist not found at {}",
                    cfg.plist_path.display()
                )));
            }
            imp::run_launchctl(&["bootstrap", &domain, plist_str])?
        };
        if !output.status.success() {
            return Err(TaskMeshError::Internal(format!(
                "failed to start LaunchAgent '{}': {}",
                cfg.label,
                imp::command_error_summary(&output)
            )));
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cfg;
        Err(TaskMeshError::Internal(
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
        let target = format!("{domain}/{}", cfg.label);

        if !imp::is_loaded(&target)? {
            return Ok(());
        }
        let output = imp::run_launchctl(&["bootout", &target])?;
        if !output.status.success() {
            return Err(TaskMeshError::Internal(format!(
                "launchctl bootout failed: {}",
                imp::command_error_summary(&output)
            )));
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cfg;
        Err(TaskMeshError::Internal(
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
        Err(TaskMeshError::Internal(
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
        return Err(TaskMeshError::Config(format!(
            "invalid LaunchAgent label '{label}'"
        )));
    }
    Ok(())
}

fn validate_absolute_path<'a>(path: &'a Path, field: &str) -> Result<&'a str> {
    let raw = path
        .to_str()
        .ok_or_else(|| TaskMeshError::Config(format!("{field} must be valid UTF-8")))?;
    if raw.is_empty() {
        return Err(TaskMeshError::Config(format!("{field} must not be empty")));
    }
    if raw.chars().any(char::is_control) {
        return Err(TaskMeshError::Config(format!(
            "{field} must not contain control characters"
        )));
    }
    if !path.is_absolute() {
        return Err(TaskMeshError::Config(format!(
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

#[cfg(target_os = "macos")]
mod imp {
    use std::process::{Command, Output};

    use taskmesh_core::error::{Result, TaskMeshError};

    pub(super) fn current_uid() -> Result<String> {
        let output = Command::new("id").arg("-u").output()?;
        if !output.status.success() {
            return Err(TaskMeshError::Internal(format!(
                "failed to determine current user ID: {}",
                command_error_summary(&output)
            )));
        }
        let uid = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if uid.is_empty() || !uid.bytes().all(|b| b.is_ascii_digit()) {
            return Err(TaskMeshError::Internal(format!(
                "unexpected user ID output '{uid}'"
            )));
        }
        Ok(uid)
    }

    pub(super) fn run_launchctl(args: &[&str]) -> Result<Output> {
        Ok(Command::new("launchctl").args(args).output()?)
    }

    pub(super) fn is_loaded(target: &str) -> Result<bool> {
        Ok(run_launchctl(&["print", target])?.status.success())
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
                std::env::temp_dir().join(format!("taskmesh-launchd-test-{}", Uuid::new_v4()));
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
            program_path: PathBuf::from("/Users/alice/.local/bin/taskmesh"),
            config_path,
            log_dir: PathBuf::from("/Users/alice/Library/Logs/taskmesh"),
            plist_path: PathBuf::from(
                "/Users/alice/Library/LaunchAgents/io.github.tashimotor.taskmesh.plist",
            ),
        }
    }

    #[test]
    fn default_for_user_with_home_builds_expected_paths() {
        let cfg = LaunchAgentConfig::default_for_user_with_home(
            Path::new("/Users/alice"),
            PathBuf::from("/Users/alice/.local/bin/taskmesh"),
            Some(PathBuf::from("/Users/alice/.config/taskmesh/config.toml")),
        )
        .unwrap();

        assert_eq!(cfg.label, LAUNCH_AGENT_LABEL);
        assert_eq!(
            cfg.plist_path,
            PathBuf::from("/Users/alice/Library/LaunchAgents/io.github.tashimotor.taskmesh.plist")
        );
        assert_eq!(
            cfg.log_dir,
            PathBuf::from("/Users/alice/Library/Logs/taskmesh")
        );
        assert_eq!(
            log_paths(&cfg),
            (
                PathBuf::from("/Users/alice/Library/Logs/taskmesh/launchd.out.log"),
                PathBuf::from("/Users/alice/Library/Logs/taskmesh/launchd.err.log"),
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
                        PathBuf::from("/usr/local/bin/taskmesh"),
                        None,
                    ),
                    Err(TaskMeshError::Config(_))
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
        assert!(xml.contains("<string>io.github.tashimotor.taskmesh</string>"));
        assert!(xml.contains("<key>ProgramArguments</key>"));
        assert!(xml.contains("<string>/Users/alice/.local/bin/taskmesh</string>"));
        assert!(xml.contains("<string>daemon</string>"));
        assert!(!xml.contains("--config"));
        assert!(xml.contains("<key>KeepAlive</key>\n    <true/>"));
        assert!(xml.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(xml.contains("<key>ProcessType</key>\n    <string>Background</string>"));
        assert!(xml.contains(
            "<key>StandardOutPath</key>\n    <string>/Users/alice/Library/Logs/taskmesh/launchd.out.log</string>"
        ));
        assert!(xml.contains(
            "<key>StandardErrorPath</key>\n    <string>/Users/alice/Library/Logs/taskmesh/launchd.err.log</string>"
        ));
    }

    #[test]
    fn render_plist_includes_config_argument_when_present() {
        let xml = render_plist(&sample_config(Some(PathBuf::from(
            "/etc/taskmesh/custom.toml",
        ))))
        .unwrap();

        assert!(xml.contains("<string>--config</string>"));
        assert!(xml.contains("<string>/etc/taskmesh/custom.toml</string>"));
    }

    #[test]
    fn render_plist_escapes_xml_special_characters() {
        let cfg = LaunchAgentConfig {
            label: LAUNCH_AGENT_LABEL.to_string(),
            program_path: PathBuf::from(r#"/Applications/A&B <bin> "1" '2'/taskmesh"#),
            config_path: Some(PathBuf::from(r#"/tmp/cfg&1<2>"3"'4'.toml"#)),
            log_dir: PathBuf::from(r#"/tmp/logs & <dir> "x" 'y'"#),
            plist_path: PathBuf::from("/tmp/test.plist"),
        };

        let xml = render_plist(&cfg).unwrap();
        assert!(
            xml.contains("/Applications/A&amp;B &lt;bin&gt; &quot;1&quot; &apos;2&apos;/taskmesh")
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
        relative_program.program_path = PathBuf::from("bin/taskmesh");
        assert!(matches!(
            render_plist(&relative_program),
            Err(TaskMeshError::Config(_))
        ));

        let mut relative_config = sample_config(Some(PathBuf::from("config.toml")));
        assert!(matches!(
            render_plist(&relative_config),
            Err(TaskMeshError::Config(_))
        ));

        relative_config.config_path = Some(PathBuf::from(""));
        assert!(matches!(
            render_plist(&relative_config),
            Err(TaskMeshError::Config(_))
        ));

        let mut relative_logs = sample_config(None);
        relative_logs.log_dir = PathBuf::from("Library/Logs/taskmesh");
        assert!(matches!(
            render_plist(&relative_logs),
            Err(TaskMeshError::Config(_))
        ));

        let mut relative_plist = sample_config(None);
        relative_plist.plist_path = PathBuf::from("LaunchAgents/taskmesh.plist");
        assert!(matches!(
            render_plist(&relative_plist),
            Err(TaskMeshError::Config(_))
        ));

        for ctrl in ["\n", "\r", "\t", "\0", "\x1b"] {
            let mut bad_program = sample_config(None);
            bad_program.program_path = PathBuf::from(format!("/usr/bin/task{ctrl}mesh"));
            assert!(matches!(
                render_plist(&bad_program),
                Err(TaskMeshError::Config(_))
            ));

            let mut bad_cfg = sample_config(Some(PathBuf::from(format!("/tmp/c{ctrl}.toml"))));
            assert!(matches!(
                render_plist(&bad_cfg),
                Err(TaskMeshError::Config(_))
            ));
            bad_cfg.config_path = None;
            bad_cfg.log_dir = PathBuf::from(format!("/tmp/log{ctrl}dir"));
            assert!(matches!(
                render_plist(&bad_cfg),
                Err(TaskMeshError::Config(_))
            ));
        }

        let mut bad_label = sample_config(None);
        bad_label.label = "invalid label/name".to_string();
        assert!(matches!(
            render_plist(&bad_label),
            Err(TaskMeshError::Config(_))
        ));
    }

    #[test]
    fn write_plist_atomic_creates_dirs_writes_plist_and_leaves_no_temp_files() {
        let dir = TempDir::new();
        let plist_dir = dir.0.join("Library").join("LaunchAgents");
        let log_dir = dir.0.join("Library").join("Logs").join("taskmesh");
        let plist_path = plist_dir.join(format!("{LAUNCH_AGENT_LABEL}.plist"));
        let cfg = LaunchAgentConfig {
            label: LAUNCH_AGENT_LABEL.to_string(),
            program_path: dir.0.join("bin").join("taskmesh"),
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
}
