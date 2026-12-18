//! Read-only SQLite access for shadow sources.
//!
//! Connections are opened with `SQLITE_OPEN_READ_ONLY`, `PRAGMA query_only=ON`
//! and a configurable `busy_timeout`. This module never writes, checkpoints,
//! migrates, vacuums, creates indexes, or uses `immutable=1`.

use rusqlite::{Connection, ErrorCode, OpenFlags, Transaction};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// Typed errors returned by the SQLite shadow source.
#[derive(Debug, thiserror::Error)]
pub enum ShadowSourceError {
    #[error("invalid sqlite path: {0}")]
    InvalidPath(String),
    #[error("sqlite path traversal rejected: {0}")]
    PathTraversal(String),
    #[error("sqlite database open failed: {0}")]
    OpenFailed(String),
    #[error("sqlite schema incompatible: {0}")]
    IncompatibleSchema(String),
    #[error("sqlite database busy: {0}")]
    Busy(String),
    #[error("sqlite query failed: {0}")]
    Query(String),
    #[error("invalid shadow cursor: {0}")]
    InvalidCursor(String),
    #[error("shadow privacy/size error: {0}")]
    Privacy(String),
}

impl ShadowSourceError {
    /// True for transient lock/busy errors that can be retried safely.
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Busy(_))
    }
}

/// Validates a configured path, expanding a leading `~/` via HOME/USERPROFILE.
///
/// Rejects empty paths, NUL bytes, missing file names, and any `..` component.
pub fn validate_sqlite_path(raw: &str) -> Result<PathBuf, ShadowSourceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ShadowSourceError::InvalidPath(
            "path must not be empty".to_string(),
        ));
    }
    if trimmed.contains('\0') {
        return Err(ShadowSourceError::InvalidPath(
            "path contains NUL byte".to_string(),
        ));
    }

    let expanded: PathBuf = if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .ok_or_else(|| {
                ShadowSourceError::InvalidPath("cannot expand ~ without HOME/USERPROFILE".into())
            })?;
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(trimmed)
    };

    if expanded
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(ShadowSourceError::PathTraversal(
            "parent directory components are not allowed".to_string(),
        ));
    }
    if expanded.file_name().is_none() {
        return Err(ShadowSourceError::InvalidPath(
            "path must point to a database file".to_string(),
        ));
    }
    Ok(expanded)
}

/// Maps a rusqlite error into a typed [`ShadowSourceError`].
pub fn map_sqlite_error(err: rusqlite::Error) -> ShadowSourceError {
    match &err {
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(
                code.code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
            ) =>
        {
            ShadowSourceError::Busy(err.to_string())
        },
        _ => ShadowSourceError::Query(err.to_string()),
    }
}

/// Read-only SQLite connection wrapper with short-retry read transactions.
pub struct SqliteReader {
    path: PathBuf,
    conn: Connection,
    busy_timeout_ms: u64,
}

const MAX_BUSY_RETRIES: usize = 3;

impl SqliteReader {
    /// Opens `path` read-only, sets `busy_timeout`, enforces `query_only=ON`,
    /// and validates the minimal OpenCode schema.
    pub fn open(path: &Path, busy_timeout_ms: u64) -> Result<Self, ShadowSourceError> {
        open_reader(path, busy_timeout_ms, true)
    }

    /// Opens `path` read-only with `busy_timeout` and `query_only=ON` without
    /// applying the OpenCode-specific schema validation.
    ///
    /// Used by other SQLite shadow sources (for example the T3 projection
    /// source) that validate their own schema before reading.
    pub fn open_unvalidated(
        path: &Path,
        busy_timeout_ms: u64,
    ) -> Result<Self, ShadowSourceError> {
        open_reader(path, busy_timeout_ms, false)
    }

    /// Path this reader was opened with.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Configured busy timeout in milliseconds.
    pub fn busy_timeout_ms(&self) -> u64 {
        self.busy_timeout_ms
    }

    /// Runs `f` inside a short read transaction, retrying transient busy errors.
    ///
    /// The transaction is rolled back on error or drop; nothing is written.
    pub fn with_read_tx<T>(
        &mut self,
        mut f: impl FnMut(&Transaction<'_>) -> Result<T, ShadowSourceError>,
    ) -> Result<T, ShadowSourceError> {
        let mut last_err: Option<ShadowSourceError> = None;
        for attempt in 0..MAX_BUSY_RETRIES {
            let tx = match self.conn.transaction() {
                Ok(tx) => tx,
                Err(e) => {
                    let mapped = map_sqlite_error(e);
                    if mapped.is_busy() {
                        last_err = Some(mapped);
                        if attempt + 1 < MAX_BUSY_RETRIES {
                            std::thread::sleep(Duration::from_millis(15));
                        }
                        continue;
                    }
                    return Err(mapped);
                },
            };

            match f(&tx) {
                Ok(value) => {
                    if let Err(e) = tx.commit() {
                        let mapped = map_sqlite_error(e);
                        if mapped.is_busy() {
                            last_err = Some(mapped);
                            if attempt + 1 < MAX_BUSY_RETRIES {
                                std::thread::sleep(Duration::from_millis(15));
                            }
                            continue;
                        }
                        return Err(mapped);
                    }
                    return Ok(value);
                },
                Err(e) => {
                    // Dropping tx rolls back the read transaction.
                    if e.is_busy() {
                        last_err = Some(e);
                        if attempt + 1 < MAX_BUSY_RETRIES {
                            std::thread::sleep(Duration::from_millis(15));
                        }
                        continue;
                    }
                    return Err(e);
                },
            }
        }
        Err(last_err
            .unwrap_or_else(|| ShadowSourceError::Busy("exhausted busy retries".to_string())))
    }
}

fn open_reader(
    path: &Path,
    busy_timeout_ms: u64,
    validate_opencode: bool,
) -> Result<SqliteReader, ShadowSourceError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags).map_err(|e| match &e {
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(
                code.code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
            ) =>
        {
            ShadowSourceError::Busy(e.to_string())
        },
        _ => ShadowSourceError::OpenFailed(e.to_string()),
    })?;

    conn.busy_timeout(Duration::from_millis(busy_timeout_ms))
        .map_err(map_sqlite_error)?;
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(map_sqlite_error)?;

    if validate_opencode {
        validate_schema(&conn)?;
    }

    Ok(SqliteReader {
        path: path.to_path_buf(),
        conn,
        busy_timeout_ms,
    })
}

fn validate_schema(conn: &Connection) -> Result<(), ShadowSourceError> {
    for table in ["session_v2", "session_message", "session_part"] {
        let exists: Option<String> = conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table],
                |row| row.get(0),
            )
            .ok();
        if exists.is_none() {
            return Err(ShadowSourceError::IncompatibleSchema(format!(
                "missing required table {table}"
            )));
        }
    }

    require_columns(
        conn,
        "session_v2",
        &[
            "id",
            "model",
            "time_created",
            "time_updated",
            "time_busy",
            "time_idle",
            "time_archived",
            "idle_outcome",
        ],
    )?;
    require_columns(
        conn,
        "session_message",
        &["id", "session_id", "type", "time_created", "time_updated"],
    )?;
    require_columns(
        conn,
        "session_part",
        &[
            "message_id",
            "session_id",
            "ordinal",
            "type",
            "time_created",
            "time_updated",
            "data",
        ],
    )?;
    Ok(())
}

fn require_columns(
    conn: &Connection,
    table: &str,
    required: &[&str],
) -> Result<(), ShadowSourceError> {
    let pragma = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&pragma).map_err(map_sqlite_error)?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(map_sqlite_error)?;
    let mut present = Vec::new();
    for name in rows {
        present.push(name.map_err(map_sqlite_error)?);
    }
    for col in required {
        if !present.iter().any(|p| p.eq_ignore_ascii_case(col)) {
            return Err(ShadowSourceError::IncompatibleSchema(format!(
                "table {table} missing column {col}"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_and_traversal_paths() {
        assert!(matches!(
            validate_sqlite_path("   "),
            Err(ShadowSourceError::InvalidPath(_))
        ));
        assert!(matches!(
            validate_sqlite_path(""),
            Err(ShadowSourceError::InvalidPath(_))
        ));
        assert!(matches!(
            validate_sqlite_path("../secret.db"),
            Err(ShadowSourceError::PathTraversal(_))
        ));
        assert!(matches!(
            validate_sqlite_path("/tmp/foo/../bar.db"),
            Err(ShadowSourceError::PathTraversal(_))
        ));
        assert!(validate_sqlite_path("/tmp/opencode.db").is_ok());
    }

    #[test]
    fn busy_and_locked_errors_are_typed_as_retryable() {
        let busy = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(5),
            Some("database is busy".to_string()),
        );
        let mapped = map_sqlite_error(busy);
        assert!(mapped.is_busy());
        assert!(matches!(mapped, ShadowSourceError::Busy(_)));

        let locked = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(6),
            Some("database table is locked".to_string()),
        );
        let mapped = map_sqlite_error(locked);
        assert!(mapped.is_busy());
        assert!(matches!(mapped, ShadowSourceError::Busy(_)));
    }

    #[test]
    fn incompatible_database_is_typed_error() {
        let path =
            std::env::temp_dir().join(format!("gestalt_shadow_incompat_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let conn = Connection::open(&path).expect("create temp db");
        conn.execute_batch("CREATE TABLE unrelated (id TEXT PRIMARY KEY);")
            .expect("create schema");
        drop(conn);

        let err = SqliteReader::open(&path, 100).err();
        assert!(matches!(
            err,
            Some(ShadowSourceError::IncompatibleSchema(_))
        ));
        let _ = std::fs::remove_file(&path);
    }
}
