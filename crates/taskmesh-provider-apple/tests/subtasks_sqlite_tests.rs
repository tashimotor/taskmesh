use std::fs;
use std::path::PathBuf;

use rusqlite::Connection;
use taskmesh_core::config::{SnoozeSyncMode, SubtasksSqliteMode};
use taskmesh_core::provider::TaskProvider;
use taskmesh_provider_apple::{
    AppleRemindersProvider, load_subtask_parents, probe_subtasks_available,
};
use uuid::Uuid;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("taskmesh-apple-sqlite-{}", Uuid::new_v4()));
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
    let missing = std::env::temp_dir().join(format!("taskmesh-missing-{}", Uuid::new_v4()));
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
    let missing = std::env::temp_dir().join(format!("taskmesh-off-{}", Uuid::new_v4()));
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

    let missing_dir = std::env::temp_dir().join(format!("taskmesh-no-dir-{}", Uuid::new_v4()));
    let unavailable = AppleRemindersProvider::with_stores_dir(
        SubtasksSqliteMode::Auto,
        SnoozeSyncMode::Reschedule,
        missing_dir,
    );
    assert!(!unavailable.capabilities().subtasks_read);
}
