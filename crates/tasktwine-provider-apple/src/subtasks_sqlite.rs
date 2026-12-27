//! Optional read-only SQLite scanner for Apple Reminders subtask hierarchy.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use rusqlite::{Connection, OpenFlags};
use tasktwine_core::config::SubtasksSqliteMode;
use tasktwine_core::error::{Result, TaskTwineError};

const PROVIDER_ID: &str = "apple";
const ID_COLUMN_PRIORITY: [&str; 3] = [
    "ZCKIDENTIFIER",
    "ZDACALENDARITEMUNIQUEIDENTIFIER",
    "ZIDENTIFIER",
];

static WARNED_FALLBACK: AtomicBool = AtomicBool::new(false);

/// Result of reading subtask parent links from local Apple Reminders SQLite stores.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubtaskMapResult {
    /// Mapping from child external reminder identifier to parent external identifier.
    pub parents: HashMap<String, String>,
    /// Indicates whether at least one compatible `Data-*.sqlite` store was readable.
    pub available: bool,
}

/// Structured status of probing local Apple Reminders SQLite stores for subtask discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubtasksProbeStatus {
    /// At least one compatible `Data-*.sqlite` store was opened and verified.
    Available { readable_dbs: usize },
    /// Access to the Reminders store directory or database file was denied by permissions.
    PermissionDenied { path: PathBuf, detail: String },
    /// No compatible Reminders store was readable for a non-permission reason.
    Unavailable { detail: String },
}

/// Returns the default Apple Reminders CoreData store directory on macOS.
pub fn default_reminders_stores_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|dirs| {
        dirs.home_dir()
            .join("Library")
            .join("Group Containers")
            .join("group.com.apple.reminders")
            .join("Container_v1")
            .join("Stores")
    })
}

/// Probes local Apple Reminders SQLite stores and classifies availability, permission denial, or unavailability.
pub fn probe_subtasks_status(stores_dir: Option<&Path>) -> SubtasksProbeStatus {
    let Some(dir) = stores_dir
        .map(Path::to_path_buf)
        .or_else(default_reminders_stores_dir)
    else {
        return SubtasksProbeStatus::Unavailable {
            detail: "could not resolve Apple Reminders SQLite stores directory".to_string(),
        };
    };

    let paths = match scan_data_sqlite_files(&dir) {
        Ok(paths) => paths,
        Err(DirScanError::PermissionDenied(detail)) => {
            return SubtasksProbeStatus::PermissionDenied { path: dir, detail };
        }
        Err(DirScanError::Unavailable(detail)) => {
            return SubtasksProbeStatus::Unavailable { detail };
        }
    };

    if paths.is_empty() {
        return SubtasksProbeStatus::Unavailable {
            detail: format!("no Data-*.sqlite files found in '{}'", dir.display()),
        };
    }

    let mut readable_dbs = 0usize;
    let mut first_permission_denied: Option<(PathBuf, String)> = None;
    let mut errors = Vec::new();

    for path in paths {
        let conn = match open_read_only(&path) {
            Ok(conn) => conn,
            Err(err) => {
                let detail = format!("failed to open '{}': {err}", path.display());
                if is_sqlite_permission_error(&err) && first_permission_denied.is_none() {
                    first_permission_denied = Some((path, detail.clone()));
                }
                errors.push(detail);
                continue;
            }
        };

        match inspect_schema(&conn) {
            Ok(_) => readable_dbs += 1,
            Err(err) => {
                let detail = format!(
                    "incompatible schema in '{}': {}",
                    path.display(),
                    err.message
                );
                if err.is_permission && first_permission_denied.is_none() {
                    first_permission_denied = Some((path, detail.clone()));
                }
                errors.push(detail);
            }
        }
    }

    if readable_dbs > 0 {
        SubtasksProbeStatus::Available { readable_dbs }
    } else if let Some((path, detail)) = first_permission_denied {
        SubtasksProbeStatus::PermissionDenied { path, detail }
    } else {
        let detail = if errors.is_empty() {
            "no compatible Apple Reminders SQLite database was readable".to_string()
        } else {
            errors.join("; ")
        };
        SubtasksProbeStatus::Unavailable { detail }
    }
}

/// Checks whether at least one `Data-*.sqlite` store with a compatible `ZREMCDREMINDER` schema is readable.
pub fn probe_subtasks_available(stores_dir: Option<&Path>) -> bool {
    matches!(
        probe_subtasks_status(stores_dir),
        SubtasksProbeStatus::Available { .. }
    )
}

/// Scans `Data-*.sqlite` files in read-only mode to build `child_external_id -> parent_external_id`.
pub fn load_subtask_parents(
    mode: SubtasksSqliteMode,
    stores_dir: Option<&Path>,
) -> Result<SubtaskMapResult> {
    if mode == SubtasksSqliteMode::Off {
        return Ok(SubtaskMapResult::default());
    }

    let dir = match stores_dir
        .map(Path::to_path_buf)
        .or_else(default_reminders_stores_dir)
    {
        Some(path) => path,
        None => {
            return handle_unavailable(
                mode,
                "could not resolve Apple Reminders SQLite stores directory",
            );
        }
    };

    let paths = match list_data_sqlite_files(&dir) {
        Ok(paths) => paths,
        Err(message) => return handle_unavailable(mode, &message),
    };

    if paths.is_empty() {
        return handle_unavailable(
            mode,
            &format!("no Data-*.sqlite files found in '{}'", dir.display()),
        );
    }

    let mut parents = HashMap::new();
    let mut usable_dbs = 0usize;
    let mut errors = Vec::new();

    for path in paths {
        let conn = match open_read_only(&path) {
            Ok(conn) => conn,
            Err(err) => {
                errors.push(format!("failed to open '{}': {err}", path.display()));
                continue;
            }
        };

        let schema = match inspect_schema(&conn) {
            Ok(schema) => schema,
            Err(err) => {
                errors.push(format!(
                    "incompatible schema in '{}': {}",
                    path.display(),
                    err.message
                ));
                continue;
            }
        };

        match read_links_from_db(&conn, &schema, &mut parents) {
            Ok(()) => usable_dbs += 1,
            Err(err) => errors.push(format!("failed to query '{}': {err}", path.display())),
        }
    }

    if usable_dbs == 0 {
        let detail = if errors.is_empty() {
            "no compatible Apple Reminders SQLite database was readable".to_string()
        } else {
            errors.join("; ")
        };
        return handle_unavailable(mode, &detail);
    }

    if mode == SubtasksSqliteMode::Required && !errors.is_empty() {
        return Err(provider_error(errors.join("; ")));
    }

    if !errors.is_empty() {
        tracing::debug!(
            provider = PROVIDER_ID,
            errors = %errors.join("; "),
            "skipped one or more incompatible Apple Reminders SQLite stores"
        );
    }

    Ok(SubtaskMapResult {
        parents,
        available: true,
    })
}

struct ReminderSchema {
    id_columns: Vec<&'static str>,
    has_pk: bool,
    has_parent_fk: bool,
    has_ck_parent_id: bool,
    has_ck_id: bool,
    has_marked_for_deletion: bool,
}

impl ReminderSchema {
    fn id_expr(&self, alias: &str) -> String {
        let parts: Vec<String> = self
            .id_columns
            .iter()
            .map(|col| format!("NULLIF({alias}.{col}, '')"))
            .collect();
        if parts.len() == 1 {
            parts[0].clone()
        } else {
            format!("COALESCE({})", parts.join(", "))
        }
    }
}

enum DirScanError {
    PermissionDenied(String),
    Unavailable(String),
}

impl DirScanError {
    fn into_message(self) -> String {
        match self {
            Self::PermissionDenied(msg) | Self::Unavailable(msg) => msg,
        }
    }
}

struct InspectSchemaError {
    message: String,
    is_permission: bool,
}

impl InspectSchemaError {
    fn from_sqlite(err: rusqlite::Error) -> Self {
        Self {
            is_permission: is_sqlite_permission_error(&err),
            message: err.to_string(),
        }
    }

    fn incompatible(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            is_permission: false,
        }
    }
}

fn is_sqlite_permission_error(err: &rusqlite::Error) -> bool {
    if let rusqlite::Error::SqliteFailure(ffi_err, msg) = err {
        if matches!(
            ffi_err.code,
            rusqlite::ErrorCode::PermissionDenied
                | rusqlite::ErrorCode::CannotOpen
                | rusqlite::ErrorCode::AuthorizationForStatementDenied
        ) {
            return true;
        }
        if let Some(text) = msg
            && is_permission_message(text)
        {
            return true;
        }
    }
    is_permission_message(&err.to_string())
}

fn is_permission_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("authorization denied")
        || lower.contains("permission denied")
        || lower.contains("operation not permitted")
        || lower.contains("eperm")
        || lower.contains("eacces")
}

fn open_read_only(path: &Path) -> std::result::Result<Connection, rusqlite::Error> {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
}

fn scan_data_sqlite_files(dir: &Path) -> std::result::Result<Vec<PathBuf>, DirScanError> {
    let entries = fs::read_dir(dir).map_err(|err| {
        let message = format!("failed to read '{}': {err}", dir.display());
        if err.kind() == io::ErrorKind::PermissionDenied {
            DirScanError::PermissionDenied(message)
        } else {
            DirScanError::Unavailable(message)
        }
    })?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| {
            let message = format!("failed to read entry in '{}': {err}", dir.display());
            if err.kind() == io::ErrorKind::PermissionDenied {
                DirScanError::PermissionDenied(message)
            } else {
                DirScanError::Unavailable(message)
            }
        })?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with("Data-") && name.ends_with(".sqlite") {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

fn list_data_sqlite_files(dir: &Path) -> std::result::Result<Vec<PathBuf>, String> {
    scan_data_sqlite_files(dir).map_err(DirScanError::into_message)
}

fn inspect_schema(conn: &Connection) -> std::result::Result<ReminderSchema, InspectSchemaError> {
    let mut stmt = conn
        .prepare("PRAGMA table_info(ZREMCDREMINDER)")
        .map_err(InspectSchemaError::from_sqlite)?;
    let columns: HashSet<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(InspectSchemaError::from_sqlite)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(InspectSchemaError::from_sqlite)?
        .into_iter()
        .map(|name| name.to_ascii_uppercase())
        .collect();

    if columns.is_empty() {
        return Err(InspectSchemaError::incompatible(
            "table ZREMCDREMINDER not found",
        ));
    }

    let id_columns: Vec<&'static str> = ID_COLUMN_PRIORITY
        .into_iter()
        .filter(|col| columns.contains(*col))
        .collect();
    if id_columns.is_empty() {
        return Err(InspectSchemaError::incompatible(
            "no external identifier column found in ZREMCDREMINDER",
        ));
    }

    let has_pk = columns.contains("Z_PK");
    let has_parent_fk = columns.contains("ZPARENTREMINDER") && has_pk;
    let has_ck_parent_id = columns.contains("ZCKPARENTREMINDERIDENTIFIER");
    if !has_parent_fk && !has_ck_parent_id {
        return Err(InspectSchemaError::incompatible(
            "neither ZPARENTREMINDER (with Z_PK) nor ZCKPARENTREMINDERIDENTIFIER exists",
        ));
    }

    Ok(ReminderSchema {
        id_columns,
        has_pk,
        has_parent_fk,
        has_ck_parent_id,
        has_ck_id: columns.contains("ZCKIDENTIFIER"),
        has_marked_for_deletion: columns.contains("ZMARKEDFORDELETION"),
    })
}

fn read_links_from_db(
    conn: &Connection,
    schema: &ReminderSchema,
    out: &mut HashMap<String, String>,
) -> std::result::Result<(), rusqlite::Error> {
    if schema.has_parent_fk && schema.has_pk {
        let child_id = schema.id_expr("child");
        let parent_id = schema.id_expr("parent");
        let mut sql = format!(
            "SELECT {child_id}, {parent_id} \
             FROM ZREMCDREMINDER child \
             JOIN ZREMCDREMINDER parent ON child.ZPARENTREMINDER = parent.Z_PK \
             WHERE child.ZPARENTREMINDER IS NOT NULL"
        );
        if schema.has_marked_for_deletion {
            sql.push_str(
                " AND COALESCE(child.ZMARKEDFORDELETION, 0) = 0 \
                  AND COALESCE(parent.ZMARKEDFORDELETION, 0) = 0",
            );
        }
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
            ))
        })?;
        for row in rows {
            if let (Some(child), Some(parent)) = row?
                && !child.is_empty()
                && !parent.is_empty()
                && child != parent
            {
                out.insert(child, parent);
            }
        }
    }

    if schema.has_ck_parent_id {
        let child_id = schema.id_expr("child");
        let mut sql = format!(
            "SELECT {child_id}, NULLIF(child.ZCKPARENTREMINDERIDENTIFIER, '') \
             FROM ZREMCDREMINDER child \
             WHERE child.ZCKPARENTREMINDERIDENTIFIER IS NOT NULL \
               AND child.ZCKPARENTREMINDERIDENTIFIER != ''"
        );
        if schema.has_marked_for_deletion {
            sql.push_str(" AND COALESCE(child.ZMARKEDFORDELETION, 0) = 0");
            if schema.has_ck_id {
                sql.push_str(
                    " AND NOT EXISTS ( \
                        SELECT 1 FROM ZREMCDREMINDER p \
                        WHERE p.ZCKIDENTIFIER = child.ZCKPARENTREMINDERIDENTIFIER \
                          AND COALESCE(p.ZMARKEDFORDELETION, 0) != 0 \
                      )",
                );
            }
        }
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
            ))
        })?;
        for row in rows {
            if let (Some(child), Some(parent)) = row?
                && !child.is_empty()
                && !parent.is_empty()
                && child != parent
            {
                out.entry(child).or_insert(parent);
            }
        }
    }

    Ok(())
}

fn handle_unavailable(mode: SubtasksSqliteMode, reason: &str) -> Result<SubtaskMapResult> {
    match mode {
        SubtasksSqliteMode::Off => Ok(SubtaskMapResult::default()),
        SubtasksSqliteMode::Auto => {
            if !WARNED_FALLBACK.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    provider = PROVIDER_ID,
                    %reason,
                    "Apple Reminders SQLite subtask discovery unavailable; falling back to flat mode"
                );
            } else {
                tracing::debug!(
                    provider = PROVIDER_ID,
                    %reason,
                    "Apple Reminders SQLite subtask discovery unavailable"
                );
            }
            Ok(SubtaskMapResult::default())
        }
        SubtasksSqliteMode::Required => Err(provider_error(format!(
            "Apple Reminders SQLite subtask discovery required but unavailable: {reason}"
        ))),
    }
}

fn provider_error(message: String) -> TaskTwineError {
    TaskTwineError::Provider {
        provider: PROVIDER_ID.to_string(),
        message,
    }
}
