//! SQLite persistence layer for sync groups, canonical tasks, provider bindings, and run history.

use std::fs;
use std::path::Path;
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard};

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

use crate::error::{Result, TaskTwineError};
use crate::model::{CanonicalTask, RecurrenceRule, SyncReport, TaskSchedule, TriggerKind};

pub const SCHEMA_VERSION: i64 = 2;

const MIGRATION_V1_SQL: &str = r#"
CREATE TABLE sync_groups (
    id TEXT PRIMARY KEY,
    last_full_sync_at TEXT,
    last_incremental_sync_at TEXT,
    last_successful_sync_at TEXT,
    updated_at TEXT NOT NULL
);

CREATE TABLE canonical_tasks (
    id TEXT PRIMARY KEY,
    group_id TEXT NOT NULL,
    title TEXT NOT NULL,
    notes TEXT,
    completed INTEGER NOT NULL DEFAULT 0,
    completed_at TEXT,
    schedule_json TEXT NOT NULL,
    deadline_date TEXT,
    recurrence_json TEXT,
    starred INTEGER NOT NULL DEFAULT 0,
    priority INTEGER,
    parent_id TEXT,
    position TEXT,
    modified_at TEXT,
    deleted_at TEXT,
    updated_at TEXT NOT NULL,
    FOREIGN KEY (group_id) REFERENCES sync_groups(id) ON DELETE CASCADE
);
CREATE INDEX idx_canonical_tasks_group ON canonical_tasks(group_id);
CREATE INDEX idx_canonical_tasks_parent ON canonical_tasks(parent_id);

CREATE TABLE provider_bindings (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    group_id TEXT NOT NULL,
    canonical_id TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    list_id TEXT NOT NULL,
    remote_task_id TEXT NOT NULL,
    remote_parent_id TEXT,
    content_hash TEXT,
    remote_modified_at TEXT,
    last_synced_at TEXT,
    FOREIGN KEY (group_id) REFERENCES sync_groups(id) ON DELETE CASCADE,
    FOREIGN KEY (canonical_id) REFERENCES canonical_tasks(id) ON DELETE CASCADE,
    UNIQUE (provider_id, list_id, remote_task_id),
    UNIQUE (canonical_id, provider_id)
);
CREATE INDEX idx_provider_bindings_group ON provider_bindings(group_id);
CREATE INDEX idx_provider_bindings_canonical ON provider_bindings(canonical_id);

CREATE TABLE sync_runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    trigger TEXT NOT NULL,
    started_at TEXT NOT NULL,
    finished_at TEXT NOT NULL,
    dry_run INTEGER NOT NULL DEFAULT 0,
    success INTEGER NOT NULL,
    created_count INTEGER NOT NULL DEFAULT 0,
    updated_count INTEGER NOT NULL DEFAULT 0,
    completed_count INTEGER NOT NULL DEFAULT 0,
    reopened_count INTEGER NOT NULL DEFAULT 0,
    deleted_count INTEGER NOT NULL DEFAULT 0,
    conflicts_count INTEGER NOT NULL DEFAULT 0,
    skipped_count INTEGER NOT NULL DEFAULT 0,
    deletes_blocked INTEGER NOT NULL DEFAULT 0,
    elicitation_blocked INTEGER NOT NULL DEFAULT 0,
    warnings_json TEXT NOT NULL DEFAULT '[]',
    error_message TEXT
);
CREATE INDEX idx_sync_runs_started_at ON sync_runs(started_at DESC);
"#;

const MIGRATION_V2_SQL: &str = r#"
CREATE TABLE provider_bindings_v2 (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    group_id TEXT NOT NULL,
    canonical_id TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    list_id TEXT NOT NULL,
    remote_task_id TEXT NOT NULL,
    remote_parent_id TEXT,
    content_hash TEXT,
    remote_modified_at TEXT,
    last_synced_at TEXT,
    FOREIGN KEY (group_id) REFERENCES sync_groups(id) ON DELETE CASCADE,
    FOREIGN KEY (canonical_id) REFERENCES canonical_tasks(id) ON DELETE CASCADE,
    UNIQUE (provider_id, list_id, remote_task_id),
    UNIQUE (canonical_id, provider_id, list_id)
);
INSERT INTO provider_bindings_v2 (
    id,
    group_id,
    canonical_id,
    provider_id,
    list_id,
    remote_task_id,
    remote_parent_id,
    content_hash,
    remote_modified_at,
    last_synced_at
)
SELECT
    id,
    group_id,
    canonical_id,
    provider_id,
    list_id,
    remote_task_id,
    remote_parent_id,
    content_hash,
    remote_modified_at,
    last_synced_at
FROM provider_bindings;
DROP TABLE provider_bindings;
ALTER TABLE provider_bindings_v2 RENAME TO provider_bindings;
CREATE INDEX idx_provider_bindings_group ON provider_bindings(group_id);
CREATE INDEX idx_provider_bindings_canonical ON provider_bindings(canonical_id);
"#;

/// Sync watermark timestamps tracked per group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupState {
    pub id: String,
    pub last_full_sync_at: Option<DateTime<Utc>>,
    pub last_incremental_sync_at: Option<DateTime<Utc>>,
    pub last_successful_sync_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

/// Mapping between a canonical task and one provider's remote task identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderBinding {
    pub group_id: String,
    pub canonical_id: String,
    pub provider_id: String,
    pub list_id: String,
    pub remote_task_id: String,
    pub remote_parent_id: Option<String>,
    pub content_hash: Option<String>,
    pub remote_modified_at: Option<DateTime<Utc>>,
    pub last_synced_at: Option<DateTime<Utc>>,
}

/// Historical record of a completed or failed synchronization run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncRunRecord {
    pub id: Option<i64>,
    pub trigger: TriggerKind,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub dry_run: bool,
    pub success: bool,
    pub created: usize,
    pub updated: usize,
    pub completed: usize,
    pub reopened: usize,
    pub deleted: usize,
    pub conflicts: usize,
    pub skipped: usize,
    pub deletes_blocked: bool,
    pub elicitation_blocked: bool,
    pub warnings: Vec<String>,
    pub error_message: Option<String>,
}

impl SyncRunRecord {
    /// Builds a persistence record from an aggregated [`SyncReport`].
    pub fn from_report(report: &SyncReport, success: bool, error_message: Option<String>) -> Self {
        Self {
            id: None,
            trigger: report.trigger,
            started_at: report.started_at,
            finished_at: report.finished_at,
            dry_run: report.dry_run,
            success,
            created: report.created,
            updated: report.updated,
            completed: report.completed,
            reopened: report.reopened,
            deleted: report.deleted,
            conflicts: report.conflicts,
            skipped: report.skipped,
            deletes_blocked: report.deletes_blocked,
            elicitation_blocked: report.elicitation_blocked,
            warnings: report.warnings.clone(),
            error_message,
        }
    }
}

/// Thread-safe SQLite state store configured with WAL journaling and foreign-key enforcement.
pub struct StateStore {
    conn: Mutex<Connection>,
}

impl StateStore {
    /// Opens or creates a file-backed SQLite database, enables WAL mode, and applies migrations.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    /// Opens an existing SQLite database in read-only mode without migrating or changing journal mode.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
        let version = query_schema_version(&conn)?;
        ensure_supported_schema_version(version)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Opens an in-memory SQLite database and applies migrations.
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(mut conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;",
        )?;
        run_migrations(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| TaskTwineError::Internal("state store mutex poisoned".to_string()))
    }

    /// Returns the highest applied migration version.
    pub fn schema_version(&self) -> Result<i64> {
        let conn = self.lock()?;
        query_schema_version(&conn)
    }

    /// Ensures a `sync_groups` row exists and returns its stored state.
    pub fn ensure_group(&self, group_id: &str) -> Result<GroupState> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT OR IGNORE INTO sync_groups (id, updated_at) VALUES (?1, ?2)",
            params![group_id, format_ts(Utc::now())],
        )?;
        get_group_state_locked(&conn, group_id)?
            .ok_or_else(|| TaskTwineError::NotFound(format!("sync group '{group_id}'")))
    }

    /// Loads watermark state for a group, returning `Ok(None)` when absent.
    pub fn get_group_state(&self, group_id: &str) -> Result<Option<GroupState>> {
        let conn = self.lock()?;
        get_group_state_locked(&conn, group_id)
    }

    /// Lists watermark state for all sync groups ordered by group ID.
    pub fn list_group_states(&self) -> Result<Vec<GroupState>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, last_full_sync_at, last_incremental_sync_at, last_successful_sync_at, updated_at
             FROM sync_groups
             ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map([], read_raw_group_state)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(decode_group_state).collect()
    }

    /// Clears `last_full_sync_at` for a group so the next sync performs a full reconcile.
    pub fn reset_group_full_sync(&self, group_id: &str) -> Result<bool> {
        let conn = self.lock()?;
        let updated = conn.execute(
            "UPDATE sync_groups SET last_full_sync_at = NULL, updated_at = ?2 WHERE id = ?1",
            params![group_id, format_ts(Utc::now())],
        )?;
        Ok(updated > 0)
    }

    /// Deletes a sync group and its cascaded canonical tasks and provider bindings.
    pub fn delete_group(&self, group_id: &str) -> Result<bool> {
        let conn = self.lock()?;
        let deleted = conn.execute("DELETE FROM sync_groups WHERE id = ?1", params![group_id])?;
        Ok(deleted > 0)
    }

    /// Inserts or updates a group's watermark timestamps.
    pub fn update_group_state(&self, state: &GroupState) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO sync_groups (
                id,
                last_full_sync_at,
                last_incremental_sync_at,
                last_successful_sync_at,
                updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5)
            ON CONFLICT(id) DO UPDATE SET
                last_full_sync_at = excluded.last_full_sync_at,
                last_incremental_sync_at = excluded.last_incremental_sync_at,
                last_successful_sync_at = excluded.last_successful_sync_at,
                updated_at = excluded.updated_at",
            params![
                state.id,
                format_opt_ts(state.last_full_sync_at),
                format_opt_ts(state.last_incremental_sync_at),
                format_opt_ts(state.last_successful_sync_at),
                format_ts(state.updated_at),
            ],
        )?;
        Ok(())
    }

    /// Inserts or updates a canonical task row.
    pub fn upsert_canonical_task(&self, task: &CanonicalTask) -> Result<()> {
        let schedule_json = serde_json::to_string(&task.schedule)?;
        let recurrence_json = task
            .recurrence
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let deadline_date = task.deadline_date.map(|d| d.format("%Y-%m-%d").to_string());
        let priority = task.priority.map(i64::from);
        let updated_at = format_ts(Utc::now());

        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO canonical_tasks (
                id,
                group_id,
                title,
                notes,
                completed,
                completed_at,
                schedule_json,
                deadline_date,
                recurrence_json,
                starred,
                priority,
                parent_id,
                position,
                modified_at,
                deleted_at,
                updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
            ON CONFLICT(id) DO UPDATE SET
                group_id = excluded.group_id,
                title = excluded.title,
                notes = excluded.notes,
                completed = excluded.completed,
                completed_at = excluded.completed_at,
                schedule_json = excluded.schedule_json,
                deadline_date = excluded.deadline_date,
                recurrence_json = excluded.recurrence_json,
                starred = excluded.starred,
                priority = excluded.priority,
                parent_id = excluded.parent_id,
                position = excluded.position,
                modified_at = excluded.modified_at,
                deleted_at = excluded.deleted_at,
                updated_at = excluded.updated_at",
            params![
                task.id,
                task.group_id,
                task.title,
                task.notes,
                i64::from(task.completed),
                format_opt_ts(task.completed_at),
                schedule_json,
                deadline_date,
                recurrence_json,
                i64::from(task.starred),
                priority,
                task.parent_id,
                task.position,
                format_opt_ts(task.modified_at),
                format_opt_ts(task.deleted_at),
                updated_at,
            ],
        )?;
        Ok(())
    }

    /// Fetches a canonical task by ID.
    pub fn get_canonical_task(&self, id: &str) -> Result<Option<CanonicalTask>> {
        let conn = self.lock()?;
        let raw = conn
            .query_row(
                "SELECT
                    id, group_id, title, notes, completed, completed_at,
                    schedule_json, deadline_date, recurrence_json, starred,
                    priority, parent_id, position, modified_at, deleted_at
                 FROM canonical_tasks
                 WHERE id = ?1",
                params![id],
                read_raw_canonical_task,
            )
            .optional()?;
        raw.map(decode_canonical_task).transpose()
    }

    /// Lists canonical tasks in a group, optionally including tombstoned rows.
    pub fn list_canonical_tasks(
        &self,
        group_id: &str,
        include_deleted: bool,
    ) -> Result<Vec<CanonicalTask>> {
        let sql = if include_deleted {
            "SELECT
                id, group_id, title, notes, completed, completed_at,
                schedule_json, deadline_date, recurrence_json, starred,
                priority, parent_id, position, modified_at, deleted_at
             FROM canonical_tasks
             WHERE group_id = ?1
             ORDER BY id ASC"
        } else {
            "SELECT
                id, group_id, title, notes, completed, completed_at,
                schedule_json, deadline_date, recurrence_json, starred,
                priority, parent_id, position, modified_at, deleted_at
             FROM canonical_tasks
             WHERE group_id = ?1 AND deleted_at IS NULL
             ORDER BY id ASC"
        };
        let conn = self.lock()?;
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt
            .query_map(params![group_id], read_raw_canonical_task)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(decode_canonical_task).collect()
    }

    /// Inserts or updates a provider binding keyed by `(canonical_id, provider_id, list_id)`.
    pub fn upsert_binding(&self, binding: &ProviderBinding) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO provider_bindings (
                group_id,
                canonical_id,
                provider_id,
                list_id,
                remote_task_id,
                remote_parent_id,
                content_hash,
                remote_modified_at,
                last_synced_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            ON CONFLICT(canonical_id, provider_id, list_id) DO UPDATE SET
                group_id = excluded.group_id,
                remote_task_id = excluded.remote_task_id,
                remote_parent_id = excluded.remote_parent_id,
                content_hash = excluded.content_hash,
                remote_modified_at = excluded.remote_modified_at,
                last_synced_at = excluded.last_synced_at",
            params![
                binding.group_id,
                binding.canonical_id,
                binding.provider_id,
                binding.list_id,
                binding.remote_task_id,
                binding.remote_parent_id,
                binding.content_hash,
                format_opt_ts(binding.remote_modified_at),
                format_opt_ts(binding.last_synced_at),
            ],
        )?;
        Ok(())
    }

    /// Finds a binding by remote identity `(provider_id, list_id, remote_task_id)`.
    pub fn get_binding_by_remote(
        &self,
        provider_id: &str,
        list_id: &str,
        remote_task_id: &str,
    ) -> Result<Option<ProviderBinding>> {
        let conn = self.lock()?;
        let raw = conn
            .query_row(
                "SELECT
                    group_id, canonical_id, provider_id, list_id, remote_task_id,
                    remote_parent_id, content_hash, remote_modified_at, last_synced_at
                 FROM provider_bindings
                 WHERE provider_id = ?1 AND list_id = ?2 AND remote_task_id = ?3",
                params![provider_id, list_id, remote_task_id],
                read_raw_binding,
            )
            .optional()?;
        raw.map(decode_binding).transpose()
    }

    /// Lists all provider bindings attached to a canonical task.
    pub fn get_bindings_for_canonical(&self, canonical_id: &str) -> Result<Vec<ProviderBinding>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT
                group_id, canonical_id, provider_id, list_id, remote_task_id,
                remote_parent_id, content_hash, remote_modified_at, last_synced_at
             FROM provider_bindings
             WHERE canonical_id = ?1
             ORDER BY provider_id ASC, list_id ASC",
        )?;
        let rows = stmt
            .query_map(params![canonical_id], read_raw_binding)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(decode_binding).collect()
    }

    /// Lists all provider bindings belonging to a sync group.
    pub fn list_bindings_for_group(&self, group_id: &str) -> Result<Vec<ProviderBinding>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT
                group_id, canonical_id, provider_id, list_id, remote_task_id,
                remote_parent_id, content_hash, remote_modified_at, last_synced_at
             FROM provider_bindings
             WHERE group_id = ?1
             ORDER BY canonical_id ASC, provider_id ASC, list_id ASC",
        )?;
        let rows = stmt
            .query_map(params![group_id], read_raw_binding)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(decode_binding).collect()
    }

    /// Deletes a provider binding, returning `true` when a row was removed.
    pub fn delete_binding(
        &self,
        canonical_id: &str,
        provider_id: &str,
        list_id: &str,
    ) -> Result<bool> {
        let conn = self.lock()?;
        let deleted = conn.execute(
            "DELETE FROM provider_bindings WHERE canonical_id = ?1 AND provider_id = ?2 AND list_id = ?3",
            params![canonical_id, provider_id, list_id],
        )?;
        Ok(deleted > 0)
    }

    /// Inserts a sync run record and returns its assigned row ID.
    pub fn record_sync_run(&self, record: &SyncRunRecord) -> Result<i64> {
        let warnings_json = serde_json::to_string(&record.warnings)?;
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO sync_runs (
                trigger, started_at, finished_at, dry_run, success,
                created_count, updated_count, completed_count, reopened_count,
                deleted_count, conflicts_count, skipped_count,
                deletes_blocked, elicitation_blocked, warnings_json, error_message
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9,
                ?10, ?11, ?12,
                ?13, ?14, ?15, ?16
            )",
            params![
                record.trigger.as_str(),
                format_ts(record.started_at),
                format_ts(record.finished_at),
                i64::from(record.dry_run),
                i64::from(record.success),
                usize_to_i64(record.created, "created")?,
                usize_to_i64(record.updated, "updated")?,
                usize_to_i64(record.completed, "completed")?,
                usize_to_i64(record.reopened, "reopened")?,
                usize_to_i64(record.deleted, "deleted")?,
                usize_to_i64(record.conflicts, "conflicts")?,
                usize_to_i64(record.skipped, "skipped")?,
                i64::from(record.deletes_blocked),
                i64::from(record.elicitation_blocked),
                warnings_json,
                record.error_message,
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Returns the most recent sync run records, newest first.
    pub fn list_recent_sync_runs(&self, limit: usize) -> Result<Vec<SyncRunRecord>> {
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT
                id, trigger, started_at, finished_at, dry_run, success,
                created_count, updated_count, completed_count, reopened_count,
                deleted_count, conflicts_count, skipped_count,
                deletes_blocked, elicitation_blocked, warnings_json, error_message
             FROM sync_runs
             ORDER BY started_at DESC, id DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit_i64], read_raw_sync_run)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(decode_sync_run).collect()
    }
}

fn query_schema_version(conn: &Connection) -> Result<i64> {
    let version: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |r| r.get(0),
    )?;
    Ok(version)
}

fn ensure_supported_schema_version(current_version: i64) -> Result<()> {
    if current_version > SCHEMA_VERSION {
        return Err(TaskTwineError::Validation(format!(
            "unsupported database schema version {current_version}; max supported is {SCHEMA_VERSION}"
        )));
    }
    Ok(())
}

fn run_migrations(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            applied_at TEXT NOT NULL
        );",
    )?;
    let current_version = query_schema_version(&tx)?;
    ensure_supported_schema_version(current_version)?;
    if current_version < 1 {
        tx.execute_batch(MIGRATION_V1_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
            params![1_i64, format_ts(Utc::now())],
        )?;
    }
    if current_version < 2 {
        tx.execute_batch(MIGRATION_V2_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
            params![2_i64, format_ts(Utc::now())],
        )?;
    }
    tx.commit()?;
    Ok(())
}

type RawGroupState = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
);

fn read_raw_group_state(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawGroupState> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

fn decode_group_state((id, full, inc, ok, updated): RawGroupState) -> Result<GroupState> {
    Ok(GroupState {
        id,
        last_full_sync_at: parse_opt_ts(full)?,
        last_incremental_sync_at: parse_opt_ts(inc)?,
        last_successful_sync_at: parse_opt_ts(ok)?,
        updated_at: parse_ts(&updated)?,
    })
}

fn get_group_state_locked(conn: &Connection, group_id: &str) -> Result<Option<GroupState>> {
    let raw = conn
        .query_row(
            "SELECT id, last_full_sync_at, last_incremental_sync_at, last_successful_sync_at, updated_at
             FROM sync_groups
             WHERE id = ?1",
            params![group_id],
            read_raw_group_state,
        )
        .optional()?;
    raw.map(decode_group_state).transpose()
}

struct RawCanonicalTask {
    id: String,
    group_id: String,
    title: String,
    notes: Option<String>,
    completed: i64,
    completed_at: Option<String>,
    schedule_json: String,
    deadline_date: Option<String>,
    recurrence_json: Option<String>,
    starred: i64,
    priority: Option<i64>,
    parent_id: Option<String>,
    position: Option<String>,
    modified_at: Option<String>,
    deleted_at: Option<String>,
}

fn read_raw_canonical_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawCanonicalTask> {
    Ok(RawCanonicalTask {
        id: row.get(0)?,
        group_id: row.get(1)?,
        title: row.get(2)?,
        notes: row.get(3)?,
        completed: row.get(4)?,
        completed_at: row.get(5)?,
        schedule_json: row.get(6)?,
        deadline_date: row.get(7)?,
        recurrence_json: row.get(8)?,
        starred: row.get(9)?,
        priority: row.get(10)?,
        parent_id: row.get(11)?,
        position: row.get(12)?,
        modified_at: row.get(13)?,
        deleted_at: row.get(14)?,
    })
}

fn decode_canonical_task(raw: RawCanonicalTask) -> Result<CanonicalTask> {
    let schedule: TaskSchedule = serde_json::from_str(&raw.schedule_json)?;
    let recurrence: Option<RecurrenceRule> = raw
        .recurrence_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?;
    let deadline_date = raw
        .deadline_date
        .as_deref()
        .map(|s| {
            NaiveDate::parse_from_str(s, "%Y-%m-%d").map_err(|e| {
                TaskTwineError::Validation(format!("invalid deadline_date '{s}': {e}"))
            })
        })
        .transpose()?;
    let priority = raw
        .priority
        .map(|p| {
            u8::try_from(p)
                .map_err(|_| TaskTwineError::Validation(format!("priority out of range: {p}")))
        })
        .transpose()?;

    Ok(CanonicalTask {
        id: raw.id,
        group_id: raw.group_id,
        title: raw.title,
        notes: raw.notes,
        completed: raw.completed != 0,
        completed_at: parse_opt_ts(raw.completed_at)?,
        schedule,
        deadline_date,
        recurrence,
        starred: raw.starred != 0,
        priority,
        parent_id: raw.parent_id,
        position: raw.position,
        modified_at: parse_opt_ts(raw.modified_at)?,
        deleted_at: parse_opt_ts(raw.deleted_at)?,
    })
}

struct RawBinding {
    group_id: String,
    canonical_id: String,
    provider_id: String,
    list_id: String,
    remote_task_id: String,
    remote_parent_id: Option<String>,
    content_hash: Option<String>,
    remote_modified_at: Option<String>,
    last_synced_at: Option<String>,
}

fn read_raw_binding(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawBinding> {
    Ok(RawBinding {
        group_id: row.get(0)?,
        canonical_id: row.get(1)?,
        provider_id: row.get(2)?,
        list_id: row.get(3)?,
        remote_task_id: row.get(4)?,
        remote_parent_id: row.get(5)?,
        content_hash: row.get(6)?,
        remote_modified_at: row.get(7)?,
        last_synced_at: row.get(8)?,
    })
}

fn decode_binding(raw: RawBinding) -> Result<ProviderBinding> {
    Ok(ProviderBinding {
        group_id: raw.group_id,
        canonical_id: raw.canonical_id,
        provider_id: raw.provider_id,
        list_id: raw.list_id,
        remote_task_id: raw.remote_task_id,
        remote_parent_id: raw.remote_parent_id,
        content_hash: raw.content_hash,
        remote_modified_at: parse_opt_ts(raw.remote_modified_at)?,
        last_synced_at: parse_opt_ts(raw.last_synced_at)?,
    })
}

struct RawSyncRun {
    id: i64,
    trigger: String,
    started_at: String,
    finished_at: String,
    dry_run: i64,
    success: i64,
    created_count: i64,
    updated_count: i64,
    completed_count: i64,
    reopened_count: i64,
    deleted_count: i64,
    conflicts_count: i64,
    skipped_count: i64,
    deletes_blocked: i64,
    elicitation_blocked: i64,
    warnings_json: String,
    error_message: Option<String>,
}

fn read_raw_sync_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawSyncRun> {
    Ok(RawSyncRun {
        id: row.get(0)?,
        trigger: row.get(1)?,
        started_at: row.get(2)?,
        finished_at: row.get(3)?,
        dry_run: row.get(4)?,
        success: row.get(5)?,
        created_count: row.get(6)?,
        updated_count: row.get(7)?,
        completed_count: row.get(8)?,
        reopened_count: row.get(9)?,
        deleted_count: row.get(10)?,
        conflicts_count: row.get(11)?,
        skipped_count: row.get(12)?,
        deletes_blocked: row.get(13)?,
        elicitation_blocked: row.get(14)?,
        warnings_json: row.get(15)?,
        error_message: row.get(16)?,
    })
}

fn decode_sync_run(raw: RawSyncRun) -> Result<SyncRunRecord> {
    let warnings: Vec<String> = serde_json::from_str(&raw.warnings_json)?;
    Ok(SyncRunRecord {
        id: Some(raw.id),
        trigger: TriggerKind::from_str(&raw.trigger)?,
        started_at: parse_ts(&raw.started_at)?,
        finished_at: parse_ts(&raw.finished_at)?,
        dry_run: raw.dry_run != 0,
        success: raw.success != 0,
        created: i64_to_usize(raw.created_count, "created_count")?,
        updated: i64_to_usize(raw.updated_count, "updated_count")?,
        completed: i64_to_usize(raw.completed_count, "completed_count")?,
        reopened: i64_to_usize(raw.reopened_count, "reopened_count")?,
        deleted: i64_to_usize(raw.deleted_count, "deleted_count")?,
        conflicts: i64_to_usize(raw.conflicts_count, "conflicts_count")?,
        skipped: i64_to_usize(raw.skipped_count, "skipped_count")?,
        deletes_blocked: raw.deletes_blocked != 0,
        elicitation_blocked: raw.elicitation_blocked != 0,
        warnings,
        error_message: raw.error_message,
    })
}

fn format_ts(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn format_opt_ts(dt: Option<DateTime<Utc>>) -> Option<String> {
    dt.map(format_ts)
}

fn parse_ts(s: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| TaskTwineError::Validation(format!("invalid RFC 3339 timestamp '{s}': {e}")))
}

fn parse_opt_ts(s: Option<String>) -> Result<Option<DateTime<Utc>>> {
    s.as_deref().map(parse_ts).transpose()
}

fn usize_to_i64(value: usize, field: &str) -> Result<i64> {
    i64::try_from(value)
        .map_err(|_| TaskTwineError::Validation(format!("{field} overflows SQLite INTEGER")))
}

fn i64_to_usize(value: i64, field: &str) -> Result<usize> {
    usize::try_from(value)
        .map_err(|_| TaskTwineError::Validation(format!("{field} is negative: {value}")))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use chrono::{NaiveDate, NaiveTime};
    use uuid::Uuid;

    use super::*;
    use crate::model::{DailySchedule, RecurrenceRule, TaskSchedule};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("tasktwine-store-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_task(id: &str, group_id: &str, deleted_at: Option<DateTime<Utc>>) -> CanonicalTask {
        CanonicalTask {
            id: id.to_string(),
            group_id: group_id.to_string(),
            title: format!("Task {id}"),
            notes: Some("notes".to_string()),
            completed: false,
            completed_at: None,
            schedule: TaskSchedule::Timed {
                date: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
                time: NaiveTime::from_hms_opt(10, 15, 0).unwrap(),
                timezone: "UTC".to_string(),
            },
            deadline_date: NaiveDate::from_ymd_opt(2026, 12, 26),
            recurrence: Some(RecurrenceRule {
                interval: Some(1),
                daily_schedule: Some(DailySchedule {}),
                ..Default::default()
            }),
            starred: true,
            priority: Some(5),
            parent_id: None,
            position: Some("0001".to_string()),
            modified_at: Some(DateTime::from_timestamp(1_800_000_000, 123_000_000).unwrap()),
            deleted_at,
        }
    }

    #[test]
    fn open_enables_wal_foreign_keys_and_runs_migrations_idempotently() {
        let dir = TempDir::new();
        let db_path = dir.0.join("nested").join("state.sqlite3");

        let store = StateStore::open(&db_path).unwrap();
        assert_eq!(store.schema_version().unwrap(), 2);
        drop(store);

        // Re-opening runs migrations idempotently and preserves connection pragmas.
        let store = StateStore::open(&db_path).unwrap();
        assert_eq!(store.schema_version().unwrap(), 2);
        {
            let conn = store.lock().unwrap();
            let journal_mode: String = conn
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap();
            let busy_timeout: i64 = conn
                .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
                .unwrap();
            let foreign_keys: i64 = conn
                .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
                .unwrap();
            assert_eq!(journal_mode.to_lowercase(), "wal");
            assert_eq!(busy_timeout, 5000);
            assert_eq!(foreign_keys, 1);
        }
    }

    #[test]
    fn open_rejects_newer_schema_version() {
        let dir = TempDir::new();
        let db_path = dir.0.join("future.sqlite3");

        let store = StateStore::open(&db_path).unwrap();
        {
            let conn = store.lock().unwrap();
            conn.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
                params![SCHEMA_VERSION + 1, format_ts(Utc::now())],
            )
            .unwrap();
        }
        drop(store);

        let err = match StateStore::open(&db_path) {
            Ok(_) => panic!("expected error when schema version exceeds supported version"),
            Err(err) => err,
        };
        assert!(
            err.to_string()
                .contains("unsupported database schema version"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn group_state_crud_and_timestamps() {
        let store = StateStore::open_in_memory().unwrap();
        assert!(store.get_group_state("default").unwrap().is_none());

        let initial = store.ensure_group("default").unwrap();
        assert_eq!(initial.id, "default");
        assert!(initial.last_full_sync_at.is_none());

        let t1 = DateTime::from_timestamp(1_800_000_100, 500_000_000).unwrap();
        let t2 = DateTime::from_timestamp(1_800_000_200, 0).unwrap();
        let updated = GroupState {
            id: "default".to_string(),
            last_full_sync_at: Some(t1),
            last_incremental_sync_at: Some(t2),
            last_successful_sync_at: Some(t2),
            updated_at: t2,
        };
        store.update_group_state(&updated).unwrap();
        assert_eq!(store.get_group_state("default").unwrap(), Some(updated));
    }

    #[test]
    fn canonical_task_crud_and_foreign_key_enforcement() {
        let store = StateStore::open_in_memory().unwrap();
        let orphan = sample_task("c-orphan", "missing-group", None);
        assert!(store.upsert_canonical_task(&orphan).is_err());

        store.ensure_group("g1").unwrap();
        let active = sample_task("c1", "g1", None);
        let deleted = sample_task(
            "c2",
            "g1",
            Some(DateTime::from_timestamp(1_800_000_500, 0).unwrap()),
        );
        store.upsert_canonical_task(&active).unwrap();
        store.upsert_canonical_task(&deleted).unwrap();

        assert_eq!(
            store.get_canonical_task("c1").unwrap(),
            Some(active.clone())
        );
        assert!(store.get_canonical_task("missing").unwrap().is_none());
        assert_eq!(
            store.list_canonical_tasks("g1", false).unwrap(),
            vec![active.clone()]
        );
        assert_eq!(store.list_canonical_tasks("g1", true).unwrap().len(), 2);

        let mut modified = active;
        modified.title = "Updated title".to_string();
        modified.completed = true;
        modified.completed_at = Some(DateTime::from_timestamp(1_800_000_600, 0).unwrap());
        store.upsert_canonical_task(&modified).unwrap();
        assert_eq!(store.get_canonical_task("c1").unwrap(), Some(modified));
    }

    #[test]
    fn provider_binding_crud_and_uniqueness_constraints() {
        let store = StateStore::open_in_memory().unwrap();
        store.ensure_group("g1").unwrap();
        store
            .upsert_canonical_task(&sample_task("c1", "g1", None))
            .unwrap();
        store
            .upsert_canonical_task(&sample_task("c2", "g1", None))
            .unwrap();

        let synced_at = DateTime::from_timestamp(1_800_000_300, 0).unwrap();
        let google_binding = ProviderBinding {
            group_id: "g1".to_string(),
            canonical_id: "c1".to_string(),
            provider_id: "google:default".to_string(),
            list_id: "~default".to_string(),
            remote_task_id: "gt-1".to_string(),
            remote_parent_id: None,
            content_hash: Some("hash-1".to_string()),
            remote_modified_at: Some(synced_at),
            last_synced_at: Some(synced_at),
        };
        let apple_binding = ProviderBinding {
            group_id: "g1".to_string(),
            canonical_id: "c1".to_string(),
            provider_id: "apple".to_string(),
            list_id: "list-a".to_string(),
            remote_task_id: "ap-1".to_string(),
            remote_parent_id: Some("ap-parent".to_string()),
            content_hash: Some("hash-1".to_string()),
            remote_modified_at: None,
            last_synced_at: Some(synced_at),
        };
        store.upsert_binding(&google_binding).unwrap();
        store.upsert_binding(&apple_binding).unwrap();

        assert_eq!(
            store
                .get_binding_by_remote("google:default", "~default", "gt-1")
                .unwrap(),
            Some(google_binding.clone())
        );
        assert_eq!(store.get_bindings_for_canonical("c1").unwrap().len(), 2);
        assert_eq!(store.list_bindings_for_group("g1").unwrap().len(), 2);

        // Remote identity cannot be bound to a second canonical task.
        let duplicate_remote = ProviderBinding {
            canonical_id: "c2".to_string(),
            ..google_binding.clone()
        };
        assert!(store.upsert_binding(&duplicate_remote).is_err());

        // Upserting by (canonical_id, provider_id, list_id) updates the existing binding.
        let updated_google = ProviderBinding {
            content_hash: Some("hash-2".to_string()),
            ..google_binding
        };
        store.upsert_binding(&updated_google).unwrap();
        assert_eq!(
            store
                .get_binding_by_remote("google:default", "~default", "gt-1")
                .unwrap(),
            Some(updated_google)
        );

        assert!(store.delete_binding("c1", "apple", "list-a").unwrap());
        assert!(!store.delete_binding("c1", "apple", "list-a").unwrap());
        assert_eq!(store.get_bindings_for_canonical("c1").unwrap().len(), 1);
    }

    #[test]
    fn migration_v1_to_v2_preserves_rows_and_allows_same_provider_lists() {
        let dir = TempDir::new();
        let db_path = dir.0.join("v1.sqlite3");

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA busy_timeout = 5000;
                 PRAGMA journal_mode = WAL;
                 PRAGMA foreign_keys = ON;
                 CREATE TABLE schema_migrations (
                     version INTEGER PRIMARY KEY,
                     applied_at TEXT NOT NULL
                 );",
            )
            .unwrap();
            conn.execute_batch(MIGRATION_V1_SQL).unwrap();
            let now = format_ts(Utc::now());
            conn.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (1, ?1)",
                params![now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sync_groups (id, updated_at) VALUES ('g1', ?1)",
                params![now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO canonical_tasks (
                    id, group_id, title, completed, schedule_json, starred, updated_at
                ) VALUES ('c1', 'g1', 'Existing task', 0, '\"Unscheduled\"', 0, ?1)",
                params![now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO provider_bindings (
                    group_id, canonical_id, provider_id, list_id, remote_task_id, content_hash
                ) VALUES ('g1', 'c1', 'apple', 'list-a', 'ap-1', 'hash-a')",
                [],
            )
            .unwrap();
        }

        let store = StateStore::open(&db_path).unwrap();
        assert_eq!(store.schema_version().unwrap(), 2);
        {
            let conn = store.lock().unwrap();
            let foreign_keys: i64 = conn
                .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
                .unwrap();
            assert_eq!(foreign_keys, 1);
        }

        let seeded = store
            .get_binding_by_remote("apple", "list-a", "ap-1")
            .unwrap()
            .expect("seeded v1 binding must survive migration");
        assert_eq!(seeded.canonical_id, "c1");
        assert_eq!(seeded.content_hash.as_deref(), Some("hash-a"));

        // Second binding for the same (canonical_id, provider_id) on a different list succeeds.
        let list_b_binding = ProviderBinding {
            group_id: "g1".to_string(),
            canonical_id: "c1".to_string(),
            provider_id: "apple".to_string(),
            list_id: "list-b".to_string(),
            remote_task_id: "ap-2".to_string(),
            remote_parent_id: None,
            content_hash: Some("hash-b".to_string()),
            remote_modified_at: None,
            last_synced_at: None,
        };
        store.upsert_binding(&list_b_binding).unwrap();
        assert_eq!(store.get_bindings_for_canonical("c1").unwrap().len(), 2);

        // Duplicate (provider_id, list_id, remote_task_id) still violates UNIQUE constraint.
        store
            .upsert_canonical_task(&sample_task("c2", "g1", None))
            .unwrap();
        let dup_remote = ProviderBinding {
            canonical_id: "c2".to_string(),
            ..list_b_binding.clone()
        };
        assert!(store.upsert_binding(&dup_remote).is_err());

        // delete_binding removes only the specified list_id.
        assert!(store.delete_binding("c1", "apple", "list-a").unwrap());
        let remaining = store.get_bindings_for_canonical("c1").unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].list_id, "list-b");
    }

    #[test]
    fn delete_group_cascades_tasks_and_bindings_only_for_target_group() {
        let store = StateStore::open_in_memory().unwrap();
        store.ensure_group("g1").unwrap();
        store.ensure_group("g2").unwrap();
        store
            .upsert_canonical_task(&sample_task("c1", "g1", None))
            .unwrap();
        store
            .upsert_canonical_task(&sample_task("c2", "g2", None))
            .unwrap();
        store
            .upsert_binding(&ProviderBinding {
                group_id: "g1".to_string(),
                canonical_id: "c1".to_string(),
                provider_id: "apple".to_string(),
                list_id: "list-a".to_string(),
                remote_task_id: "ap-1".to_string(),
                remote_parent_id: None,
                content_hash: Some("h1".to_string()),
                remote_modified_at: None,
                last_synced_at: None,
            })
            .unwrap();
        store
            .upsert_binding(&ProviderBinding {
                group_id: "g2".to_string(),
                canonical_id: "c2".to_string(),
                provider_id: "apple".to_string(),
                list_id: "list-b".to_string(),
                remote_task_id: "ap-2".to_string(),
                remote_parent_id: None,
                content_hash: Some("h2".to_string()),
                remote_modified_at: None,
                last_synced_at: None,
            })
            .unwrap();

        assert!(store.delete_group("g1").unwrap());
        assert!(!store.delete_group("g1").unwrap());

        assert!(store.get_group_state("g1").unwrap().is_none());
        assert!(store.list_canonical_tasks("g1", true).unwrap().is_empty());
        assert!(store.list_bindings_for_group("g1").unwrap().is_empty());

        assert!(store.get_group_state("g2").unwrap().is_some());
        assert_eq!(store.list_canonical_tasks("g2", true).unwrap().len(), 1);
        assert_eq!(store.list_bindings_for_group("g2").unwrap().len(), 1);
    }

    #[test]
    fn reset_group_full_sync_and_list_group_states() {
        let store = StateStore::open_in_memory().unwrap();
        let t1 = DateTime::from_timestamp(1_800_000_100, 0).unwrap();
        let t2 = DateTime::from_timestamp(1_800_000_200, 0).unwrap();

        store
            .update_group_state(&GroupState {
                id: "zeta".to_string(),
                last_full_sync_at: Some(t1),
                last_incremental_sync_at: Some(t2),
                last_successful_sync_at: Some(t2),
                updated_at: t2,
            })
            .unwrap();
        store
            .update_group_state(&GroupState {
                id: "alpha".to_string(),
                last_full_sync_at: Some(t1),
                last_incremental_sync_at: Some(t1),
                last_successful_sync_at: Some(t2),
                updated_at: t2,
            })
            .unwrap();

        assert!(!store.reset_group_full_sync("missing").unwrap());
        assert!(store.reset_group_full_sync("zeta").unwrap());

        let states = store.list_group_states().unwrap();
        assert_eq!(states.len(), 2);
        assert_eq!(states[0].id, "alpha");
        assert_eq!(states[0].last_full_sync_at, Some(t1));
        assert_eq!(states[1].id, "zeta");
        assert_eq!(states[1].last_full_sync_at, None);
        assert_eq!(states[1].last_incremental_sync_at, Some(t2));
        assert_eq!(states[1].last_successful_sync_at, Some(t2));
    }

    #[test]
    fn sync_run_records_round_trip_newest_first() {
        let store = StateStore::open_in_memory().unwrap();
        let t1 = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let t2 = DateTime::from_timestamp(1_800_000_060, 0).unwrap();
        let t3 = DateTime::from_timestamp(1_800_000_120, 0).unwrap();

        let r1 = SyncRunRecord {
            id: None,
            trigger: TriggerKind::Manual,
            started_at: t1,
            finished_at: t2,
            dry_run: true,
            success: true,
            created: 1,
            updated: 2,
            completed: 3,
            reopened: 4,
            deleted: 0,
            conflicts: 1,
            skipped: 5,
            deletes_blocked: true,
            elicitation_blocked: false,
            warnings: vec!["warn-1".to_string()],
            error_message: None,
        };
        let r2 = SyncRunRecord {
            id: None,
            trigger: TriggerKind::Poll,
            started_at: t2,
            finished_at: t3,
            dry_run: false,
            success: false,
            created: 0,
            updated: 0,
            completed: 0,
            reopened: 0,
            deleted: 0,
            conflicts: 0,
            skipped: 0,
            deletes_blocked: false,
            elicitation_blocked: true,
            warnings: vec![],
            error_message: Some("re-auth needed".to_string()),
        };

        let id1 = store.record_sync_run(&r1).unwrap();
        let id2 = store.record_sync_run(&r2).unwrap();
        assert!(id2 > id1);

        let recent = store.list_recent_sync_runs(10).unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].id, Some(id2));
        assert_eq!(recent[0].trigger, TriggerKind::Poll);
        assert!(!recent[0].success);
        assert!(recent[0].elicitation_blocked);
        assert_eq!(recent[0].error_message.as_deref(), Some("re-auth needed"));
        assert_eq!(recent[1].id, Some(id1));
        assert_eq!(recent[1].warnings, vec!["warn-1"]);
        assert!(recent[1].deletes_blocked);

        assert_eq!(store.list_recent_sync_runs(1).unwrap().len(), 1);
    }

    #[test]
    fn open_read_only_keeps_v1_unchanged_without_wal_and_reads_status_tables() {
        let dir = TempDir::new();
        let db_path = dir.0.join("v1-ro.sqlite3");
        let wal_path = dir.0.join("v1-ro.sqlite3-wal");
        let shm_path = dir.0.join("v1-ro.sqlite3-shm");
        let now = format_ts(Utc::now());

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA busy_timeout = 5000;
                 PRAGMA foreign_keys = ON;
                 CREATE TABLE schema_migrations (
                     version INTEGER PRIMARY KEY,
                     applied_at TEXT NOT NULL
                 );",
            )
            .unwrap();
            conn.execute_batch(MIGRATION_V1_SQL).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (1, ?1)",
                params![now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sync_groups (id, last_successful_sync_at, updated_at) VALUES ('g1', ?1, ?1)",
                params![now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sync_runs (
                    trigger, started_at, finished_at, dry_run, success,
                    created_count, updated_count, completed_count, reopened_count,
                    deleted_count, conflicts_count, skipped_count,
                    deletes_blocked, elicitation_blocked, warnings_json, error_message
                ) VALUES ('manual', ?1, ?1, 0, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, '[]', NULL)",
                params![now],
            )
            .unwrap();
        }

        let before_bytes = fs::read(&db_path).unwrap();
        assert!(!wal_path.exists());
        assert!(!shm_path.exists());

        let store = StateStore::open_read_only(&db_path).unwrap();
        assert_eq!(store.schema_version().unwrap(), 1);
        let groups = store.list_group_states().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].id, "g1");
        let runs = store.list_recent_sync_runs(5).unwrap();
        assert_eq!(runs.len(), 1);
        assert!(runs[0].success);
        drop(store);

        let after_bytes = fs::read(&db_path).unwrap();
        assert_eq!(after_bytes, before_bytes);
        assert!(!wal_path.exists());
        assert!(!shm_path.exists());
    }

    #[test]
    fn open_read_only_rejects_future_schema_version() {
        let dir = TempDir::new();
        let db_path = dir.0.join("future.sqlite3");
        let future_version = SCHEMA_VERSION + 1;

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_migrations (
                     version INTEGER PRIMARY KEY,
                     applied_at TEXT NOT NULL
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
                params![future_version, format_ts(Utc::now())],
            )
            .unwrap();
        }

        let err = match StateStore::open_read_only(&db_path) {
            Ok(_) => panic!("expected error for future schema version"),
            Err(err) => err,
        };
        assert!(matches!(err, TaskTwineError::Validation(_)));
        assert!(err.to_string().contains(&future_version.to_string()));
    }
}
