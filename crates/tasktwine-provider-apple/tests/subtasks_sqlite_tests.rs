use std::fs;
use std::path::PathBuf;

use rusqlite::Connection;
use tasktwine_core::config::{SnoozeSyncMode, SubtasksSqliteMode};
use tasktwine_core::provider::TaskProvider;
use tasktwine_provider_apple::{
    AppleRemindersProvider, RemindersAuthStatus, SubtasksProbeStatus, load_subtask_parents,
    probe_subtasks_available, probe_subtasks_status, reminders_authorization_status,
};
use uuid::Uuid;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("tasktwine-apple-sqlite-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn db_path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn zparentreminder_self_join_builds_map_and_filters_deleted() {
    let dir = TempDir::new();
    let db = dir.db_path("Data-0001.sqlite");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE ZREMCDREMINDER (
            Z_PK INTEGER PRIMARY KEY,
            ZCKIDENTIFIER TEXT,
            ZDACALENDARITEMUNIQUEIDENTIFIER TEXT,
            ZPARENTREMINDER INTEGER,
            ZMARKEDFORDELETION INTEGER DEFAULT 0
        );
        INSERT INTO ZREMCDREMINDER (Z_PK, ZCKIDENTIFIER, ZDACALENDARITEMUNIQUEIDENTIFIER, ZPARENTREMINDER, ZMARKEDFORDELETION) VALUES
            (1, 'parent-1', 'da-parent-1', NULL, 0),
            (2, 'child-1', NULL, 1, 0),
            (3, NULL, 'da-child-2', 1, 0),
            (4, 'deleted-child', NULL, 1, 1),
            (5, 'deleted-parent', NULL, NULL, 1),
            (6, 'orphan-of-deleted-parent', NULL, 5, 0),
            (7, 'root-only', NULL, NULL, 0);",
    )
    .unwrap();
    drop(conn);

    let result = load_subtask_parents(SubtasksSqliteMode::Auto, Some(&dir.0)).unwrap();
    assert!(result.available);
    assert_eq!(result.parents.len(), 2);
    assert_eq!(
        result.parents.get("child-1").map(String::as_str),
        Some("parent-1")
    );
    assert_eq!(
        result.parents.get("da-child-2").map(String::as_str),
        Some("parent-1")
    );
    assert!(!result.parents.contains_key("deleted-child"));
    assert!(!result.parents.contains_key("orphan-of-deleted-parent"));
    assert!(probe_subtasks_available(Some(&dir.0)));
}

#[test]
fn zckparentreminderidentifier_builds_map_and_filters_deleted_rows() {
    let dir = TempDir::new();
    let db = dir.db_path("Data-cloud.sqlite");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE ZREMCDREMINDER (
            Z_PK INTEGER PRIMARY KEY,
            ZCKIDENTIFIER TEXT,
            ZCKPARENTREMINDERIDENTIFIER TEXT,
            ZMARKEDFORDELETION INTEGER DEFAULT 0
        );
        INSERT INTO ZREMCDREMINDER (Z_PK, ZCKIDENTIFIER, ZCKPARENTREMINDERIDENTIFIER, ZMARKEDFORDELETION) VALUES
            (1, 'p-live', NULL, 0),
            (2, 'c-live', 'p-live', 0),
            (3, 'c-cross-shard', 'p-other-store', 0),
            (4, 'c-deleted', 'p-live', 1),
            (5, 'p-dead', NULL, 1),
            (6, 'c-of-dead', 'p-dead', 0),
            (7, 'c-empty', '', 0);",
    )
    .unwrap();
    drop(conn);

    let result = load_subtask_parents(SubtasksSqliteMode::Required, Some(&dir.0)).unwrap();
    assert!(result.available);
    assert_eq!(result.parents.len(), 2);
    assert_eq!(
        result.parents.get("c-live").map(String::as_str),
        Some("p-live")
    );
    assert_eq!(
        result.parents.get("c-cross-shard").map(String::as_str),
        Some("p-other-store")
    );
}

#[test]
fn both_parent_columns_prefer_zparentreminder_and_fill_from_ck_parent() {
    let dir = TempDir::new();
    let db = dir.db_path("Data-combined.sqlite");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE ZREMCDREMINDER (
            Z_PK INTEGER PRIMARY KEY,
            ZIDENTIFIER TEXT,
            ZCKIDENTIFIER TEXT,
            ZPARENTREMINDER INTEGER,
            ZCKPARENTREMINDERIDENTIFIER TEXT
        );
        INSERT INTO ZREMCDREMINDER (Z_PK, ZIDENTIFIER, ZCKIDENTIFIER, ZPARENTREMINDER, ZCKPARENTREMINDERIDENTIFIER) VALUES
            (1, 'id-p1', 'ck-p1', NULL, NULL),
            (2, 'id-c1', 'ck-c1', 1, 'ck-other'),
            (3, 'id-c2', 'ck-c2', NULL, 'ck-p1');",
    )
    .unwrap();
    drop(conn);

    let result = load_subtask_parents(SubtasksSqliteMode::Auto, Some(&dir.0)).unwrap();
    assert!(result.available);
    assert_eq!(
        result.parents.get("ck-c1").map(String::as_str),
        Some("ck-p1")
    );
    assert_eq!(
        result.parents.get("ck-c2").map(String::as_str),
        Some("ck-p1")
    );
}

#[test]
fn missing_directory_falls_back_in_auto_and_errors_in_required() {
    let missing = std::env::temp_dir().join(format!("tasktwine-missing-{}", Uuid::new_v4()));
    assert!(!missing.exists());

    let auto = load_subtask_parents(SubtasksSqliteMode::Auto, Some(&missing)).unwrap();
    assert!(!auto.available);
    assert!(auto.parents.is_empty());

    let req = load_subtask_parents(SubtasksSqliteMode::Required, Some(&missing));
    assert!(req.is_err());

    assert!(!probe_subtasks_available(Some(&missing)));
}

#[test]
fn empty_directory_without_data_sqlite_falls_back_or_errors() {
    let dir = TempDir::new();
    // Create an unrelated sqlite file to verify glob filtering.
    let conn = Connection::open(dir.db_path("Other.sqlite")).unwrap();
    conn.execute_batch("CREATE TABLE ZREMCDREMINDER (Z_PK INTEGER PRIMARY KEY);")
        .unwrap();
    drop(conn);

    let auto = load_subtask_parents(SubtasksSqliteMode::Auto, Some(&dir.0)).unwrap();
    assert!(!auto.available);
    assert!(auto.parents.is_empty());

    let req = load_subtask_parents(SubtasksSqliteMode::Required, Some(&dir.0));
    assert!(req.is_err());
}

#[test]
fn schema_mismatch_falls_back_in_auto_and_errors_in_required() {
    let dir = TempDir::new();
    let db = dir.db_path("Data-bad-schema.sqlite");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE ZREMCDREMINDER (
            Z_PK INTEGER PRIMARY KEY,
            ZTITLE TEXT
        );",
    )
    .unwrap();
    drop(conn);

    let auto = load_subtask_parents(SubtasksSqliteMode::Auto, Some(&dir.0)).unwrap();
    assert!(!auto.available);
    assert!(auto.parents.is_empty());

    let req = load_subtask_parents(SubtasksSqliteMode::Required, Some(&dir.0));
    assert!(req.is_err());

    assert!(!probe_subtasks_available(Some(&dir.0)));
}

#[test]
fn off_mode_skips_disk_even_when_directory_is_missing_or_corrupt() {
    let missing = std::env::temp_dir().join(format!("tasktwine-off-{}", Uuid::new_v4()));
    let result = load_subtask_parents(SubtasksSqliteMode::Off, Some(&missing)).unwrap();
    assert!(!result.available);
    assert!(result.parents.is_empty());

    let provider = AppleRemindersProvider::with_stores_dir(
        SubtasksSqliteMode::Off,
        SnoozeSyncMode::Reschedule,
        missing,
    );
    assert!(!provider.capabilities().subtasks_read);
}

#[test]
fn capabilities_reflect_subtasks_sqlite_availability() {
    let valid_dir = TempDir::new();
    let conn = Connection::open(valid_dir.db_path("Data-ok.sqlite")).unwrap();
    conn.execute_batch(
        "CREATE TABLE ZREMCDREMINDER (
            Z_PK INTEGER PRIMARY KEY,
            ZCKIDENTIFIER TEXT,
            ZPARENTREMINDER INTEGER
        );",
    )
    .unwrap();
    drop(conn);

    let enabled = AppleRemindersProvider::with_stores_dir(
        SubtasksSqliteMode::Auto,
        SnoozeSyncMode::Reschedule,
        valid_dir.0.clone(),
    );
    let caps = enabled.capabilities();
    assert!(caps.due_time);
    assert!(!caps.recurrence_read);
    assert!(!caps.recurrence_write);
    assert!(caps.subtasks_read);
    assert!(!caps.subtasks_write);
    assert!(caps.delete);
    assert!(caps.reopen);
    assert!(!caps.starred);
    assert!(caps.priority);
    assert!(caps.completed_history);
    assert!(caps.change_events);

    let missing_dir = std::env::temp_dir().join(format!("tasktwine-no-dir-{}", Uuid::new_v4()));
    let unavailable = AppleRemindersProvider::with_stores_dir(
        SubtasksSqliteMode::Auto,
        SnoozeSyncMode::Reschedule,
        missing_dir,
    );
    assert!(!unavailable.capabilities().subtasks_read);
}

#[test]
fn probe_subtasks_status_reports_available_for_valid_store() {
    let dir = TempDir::new();
    let conn = Connection::open(dir.db_path("Data-1.sqlite")).unwrap();
    conn.execute_batch(
        "CREATE TABLE ZREMCDREMINDER (
            Z_PK INTEGER PRIMARY KEY,
            ZCKIDENTIFIER TEXT,
            ZPARENTREMINDER INTEGER
        );",
    )
    .unwrap();
    drop(conn);

    assert_eq!(
        probe_subtasks_status(Some(&dir.0)),
        SubtasksProbeStatus::Available { readable_dbs: 1 }
    );
    assert!(probe_subtasks_available(Some(&dir.0)));
}

#[test]
fn probe_subtasks_status_reports_unavailable_for_missing_or_incompatible_store() {
    let missing = std::env::temp_dir().join(format!("tasktwine-missing-probe-{}", Uuid::new_v4()));
    assert!(matches!(
        probe_subtasks_status(Some(&missing)),
        SubtasksProbeStatus::Unavailable { .. }
    ));

    let empty = TempDir::new();
    assert!(matches!(
        probe_subtasks_status(Some(&empty.0)),
        SubtasksProbeStatus::Unavailable { .. }
    ));

    let incompatible = TempDir::new();
    let conn = Connection::open(incompatible.db_path("Data-1.sqlite")).unwrap();
    conn.execute_batch("CREATE TABLE OTHER_TABLE (id INTEGER PRIMARY KEY);")
        .unwrap();
    drop(conn);
    assert!(matches!(
        probe_subtasks_status(Some(&incompatible.0)),
        SubtasksProbeStatus::Unavailable { .. }
    ));
}

#[cfg(unix)]
struct ModeGuard {
    path: PathBuf,
    restore_mode: u32,
}

#[cfg(unix)]
impl ModeGuard {
    fn lock(path: PathBuf, restore_mode: u32) -> Self {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        Self { path, restore_mode }
    }
}

#[cfg(unix)]
impl Drop for ModeGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.restore_mode));
    }
}

#[cfg(unix)]
#[test]
fn probe_subtasks_status_reports_permission_denied_for_unreadable_store() {
    use std::io;

    let dir = TempDir::new();
    let _guard = ModeGuard::lock(dir.0.clone(), 0o700);

    match fs::read_dir(&dir.0) {
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {}
        Ok(_) => return,
        Err(err) => panic!("unexpected read_dir error on 0o000 directory: {err}"),
    }

    match probe_subtasks_status(Some(&dir.0)) {
        SubtasksProbeStatus::PermissionDenied { path, detail } => {
            assert_eq!(path, dir.0);
            assert!(!detail.is_empty());
        }
        other => panic!("expected PermissionDenied, got {other:?}"),
    }
}

#[cfg(unix)]
#[test]
fn probe_subtasks_status_reports_permission_denied_for_unreadable_sqlite_file() {
    use std::io;

    let dir = TempDir::new();
    let db = dir.db_path("Data-1.sqlite");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE ZREMCDREMINDER (
            Z_PK INTEGER PRIMARY KEY,
            ZCKIDENTIFIER TEXT,
            ZPARENTREMINDER INTEGER
        );",
    )
    .unwrap();
    drop(conn);

    let _guard = ModeGuard::lock(db.clone(), 0o600);

    match fs::File::open(&db) {
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {}
        Ok(_) => return,
        Err(err) => panic!("unexpected File::open error on 0o000 file: {err}"),
    }

    match probe_subtasks_status(Some(&dir.0)) {
        SubtasksProbeStatus::PermissionDenied { path, detail } => {
            assert_eq!(path, db);
            assert!(!detail.is_empty());
        }
        other => panic!("expected PermissionDenied, got {other:?}"),
    }
}

#[test]
fn reminders_authorization_status_is_callable_without_prompt() {
    let status = reminders_authorization_status();
    #[cfg(not(target_os = "macos"))]
    assert_eq!(status, RemindersAuthStatus::Unknown(0));
    #[cfg(target_os = "macos")]
    assert!(matches!(
        status,
        RemindersAuthStatus::FullAccess
            | RemindersAuthStatus::Denied
            | RemindersAuthStatus::Restricted
            | RemindersAuthStatus::WriteOnly
            | RemindersAuthStatus::NotDetermined
            | RemindersAuthStatus::Unknown(_)
    ));
}
