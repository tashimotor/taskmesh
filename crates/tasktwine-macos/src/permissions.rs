//! macOS code-signing inspection, Info.plist checks, and System Settings / Finder helpers.

use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;

use tasktwine_core::error::{Result, TaskTwineError};

/// Code-signing status of a macOS executable binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinarySigningStatus {
    /// Binary is signed with a certificate authority (for example Developer ID or Apple Development).
    Signed { summary: String },
    /// Binary uses an ad-hoc signature (`Signature=adhoc`).
    AdHoc,
    /// Binary is unsigned or failed `codesign` inspection.
    Unsigned,
    /// Signing status could not be determined.
    Unknown(String),
}

/// Inspects the code-signing status of `path` using `codesign -dv --verbose=2`.
pub fn inspect_binary_signing(path: &Path) -> BinarySigningStatus {
    #[cfg(target_os = "macos")]
    {
        match Command::new("codesign")
            .args(["-dv", "--verbose=2"])
            .arg(path)
            .output()
        {
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                classify_codesign_output(output.status.success(), &stderr)
            }
            Err(err) => BinarySigningStatus::Unknown(format!("failed to invoke codesign: {err}")),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        BinarySigningStatus::Unknown("codesign is only available on macOS".to_string())
    }
}

/// Returns the enclosing `.app` bundle directory when `exe_path` has the layout `*.app/Contents/MacOS/<exe>`.
pub fn enclosing_app_bundle(exe_path: &Path) -> Option<PathBuf> {
    exe_path.file_name()?;
    let macos_dir = exe_path.parent()?;
    if macos_dir.file_name().and_then(|name| name.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|name| name.to_str()) != Some("Contents") {
        return None;
    }
    let bundle_dir = contents_dir.parent()?;
    if bundle_dir.extension().and_then(|ext| ext.to_str()) != Some("app") {
        return None;
    }
    Some(bundle_dir.to_path_buf())
}

/// Checks for `Contents/Info.plist` inside the enclosing `.app` bundle of `exe_path`.
///
/// Returns `None` when `exe_path` is not inside a `.app` bundle, `Some(Ok(path))` when
/// `Contents/Info.plist` exists, and `Some(Err(reason))` when it is missing.
pub fn inspect_app_bundle_info_plist(
    exe_path: &Path,
) -> Option<std::result::Result<PathBuf, String>> {
    let bundle_dir = enclosing_app_bundle(exe_path)?;
    let info_plist = bundle_dir.join("Contents").join("Info.plist");
    if info_plist.is_file() {
        Some(Ok(info_plist))
    } else {
        Some(Err(format!(
            "missing app bundle Info.plist at {}",
            info_plist.display()
        )))
    }
}

/// Checks whether `path` embeds a `(__TEXT,__info_plist)` Mach-O section using `otool -P`.
pub fn has_embedded_info_plist(path: &Path) -> std::result::Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        let output = Command::new("otool")
            .arg("-P")
            .arg(path)
            .output()
            .map_err(|err| format!("failed to invoke otool: {err}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(if stderr.is_empty() {
                format!("otool exited with {}", output.status)
            } else {
                stderr
            });
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(otool_output_has_info_plist(&stdout))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        Err("otool is only available on macOS".to_string())
    }
}

/// Opens macOS System Settings at Privacy & Security -> Full Disk Access.
pub fn open_full_disk_access_settings() -> Result<()> {
    open_macos_target(&[
        "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles".as_ref(),
    ])
}

/// Opens macOS System Settings at Privacy & Security -> Reminders.
pub fn open_reminders_settings() -> Result<()> {
    open_macos_target(&[
        "x-apple.systempreferences:com.apple.preference.security?Privacy_Reminders".as_ref(),
    ])
}

/// Reveals `path` in Finder via `open -R`.
pub fn reveal_in_finder(path: &Path) -> Result<()> {
    open_macos_target(&["-R".as_ref(), path.as_os_str()])
}

#[cfg(target_os = "macos")]
fn open_macos_target(args: &[&std::ffi::OsStr]) -> Result<()> {
    let output = Command::new("open").args(args).output()?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let detail = if stderr.is_empty() {
        format!("open exited with {}", output.status)
    } else {
        stderr
    };
    Err(TaskTwineError::Internal(detail))
}

#[cfg(not(target_os = "macos"))]
fn open_macos_target(_args: &[&std::ffi::OsStr]) -> Result<()> {
    Err(TaskTwineError::Internal(
        "macOS open helper is only available on macOS".to_string(),
    ))
}

fn classify_codesign_output(success: bool, stderr: &str) -> BinarySigningStatus {
    if !success {
        return BinarySigningStatus::Unsigned;
    }
    if stderr.lines().any(|line| line.trim() == "Signature=adhoc") {
        return BinarySigningStatus::AdHoc;
    }
    if let Some(authority) = stderr
        .lines()
        .find_map(|line| line.trim().strip_prefix("Authority="))
    {
        return BinarySigningStatus::Signed {
            summary: authority.trim().to_string(),
        };
    }
    let detail = stderr.trim();
    if detail.is_empty() {
        BinarySigningStatus::Unknown("no codesign metadata returned".to_string())
    } else {
        BinarySigningStatus::Unknown(detail.to_string())
    }
}

fn otool_output_has_info_plist(stdout: &str) -> bool {
    stdout.contains("(__TEXT,__info_plist)")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "tasktwine-permissions-test-{}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn enclosing_app_bundle_detects_macos_app_layout() {
        assert_eq!(
            enclosing_app_bundle(Path::new(
                "/Applications/TaskTwine.app/Contents/MacOS/tasktwine-app"
            )),
            Some(PathBuf::from("/Applications/TaskTwine.app"))
        );
        assert_eq!(
            enclosing_app_bundle(Path::new("/usr/local/bin/tasktwine")),
            None
        );
        assert_eq!(
            enclosing_app_bundle(Path::new(
                "/Applications/TaskTwine.app/Contents/Resources/tasktwine"
            )),
            None
        );
        assert_eq!(
            enclosing_app_bundle(Path::new(
                "/Applications/TaskTwine.app/Contents/MacOS/sub/tasktwine"
            )),
            None
        );
        assert_eq!(
            enclosing_app_bundle(Path::new("/Applications/.app/Contents/MacOS/tasktwine")),
            None
        );
    }

    #[test]
    fn inspect_app_bundle_info_plist_reports_present_missing_and_non_bundle() {
        let dir = TempDir::new();
        let macos_dir = dir.0.join("TaskTwine.app").join("Contents").join("MacOS");
        std::fs::create_dir_all(&macos_dir).unwrap();
        let exe_path = macos_dir.join("tasktwine-app");
        std::fs::write(&exe_path, b"").unwrap();

        let missing = inspect_app_bundle_info_plist(&exe_path);
        assert!(matches!(missing, Some(Err(_))));

        let info_plist = dir
            .0
            .join("TaskTwine.app")
            .join("Contents")
            .join("Info.plist");
        std::fs::write(&info_plist, b"<plist/>").unwrap();
        assert_eq!(
            inspect_app_bundle_info_plist(&exe_path),
            Some(Ok(info_plist))
        );

        assert_eq!(
            inspect_app_bundle_info_plist(Path::new("/usr/local/bin/tasktwine")),
            None
        );
    }

    #[test]
    fn parse_codesign_output_classifies_signed_adhoc_and_unsigned() {
        assert_eq!(
            classify_codesign_output(true, "Executable=/tmp/tasktwine\nSignature=adhoc\n"),
            BinarySigningStatus::AdHoc
        );
        assert_eq!(
            classify_codesign_output(
                true,
                "Executable=/tmp/tasktwine\nAuthority=Developer ID Application: Example (TEAM123)\n"
            ),
            BinarySigningStatus::Signed {
                summary: "Developer ID Application: Example (TEAM123)".to_string()
            }
        );
        assert_eq!(
            classify_codesign_output(false, "/tmp/tasktwine: code object is not signed at all\n"),
            BinarySigningStatus::Unsigned
        );
    }

    #[test]
    fn parse_otool_plist_output_detects_section() {
        let with_plist =
            "/tmp/tasktwine:\n(__TEXT,__info_plist) section\n<?xml version=\"1.0\"?>\n";
        let without_plist = "/tmp/tasktwine:\n";

        assert!(otool_output_has_info_plist(with_plist));
        assert!(!otool_output_has_info_plist(without_plist));
    }
}
