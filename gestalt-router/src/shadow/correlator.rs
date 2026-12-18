//! Read-only correlation helpers between T3 projections and OpenCode state.
//!
//! T3 stores an OpenCode provider thread with an opaque `provider_thread_id`.
//! That opaque id is **not** the OpenCode `session_v2.id`. The verified link is
//! the native id embedded in the projection payload:
//!
//! * primary: `provider_threads.payload_json -> $.nativeThreadRef.nativeId`
//!   for rows with `provider = 'opencode'`;
//! * fallback: `run_attempts.payload_json -> $.nativeThreadId` for rows with
//!   `provider = 'opencode'`.
//!
//! The returned string is the **raw native OpenCode session id**. It is only
//! intended for internal correlation and must never be emitted into events or
//! metadata. Callers must pseudonymize it first (for example with
//! [`super::privacy::pseudonymize_session_id`]) to obtain the same alias that
//! the OpenCode shadow source uses for its events.
//!
//! Queries only project `json_extract(...)` of the specific native-id path; the
//! rest of `payload_json` is never read into Rust. Malformed payload JSON is
//! ignored via `json_valid(payload_json)` and falls back gracefully.

use super::sqlite_reader::{map_sqlite_error, ShadowSourceError};
use rusqlite::{Connection, OptionalExtension};

const PROVIDER_THREADS_TABLE: &str = "orchestration_v2_projection_provider_threads";
const RUN_ATTEMPTS_TABLE: &str = "orchestration_v2_projection_run_attempts";

fn non_empty_native_id(value: Option<String>) -> Option<String> {
    value.and_then(|raw| {
        if raw.trim().is_empty() {
            None
        } else {
            Some(raw)
        }
    })
}

/// Resolves the raw native OpenCode session id for a T3 `provider_thread_id`.
///
/// Returns a typed error for SQL failures. `Ok(None)` means no OpenCode
/// correlation exists, including when the payload is absent/malformed or when
/// the opaque `provider_thread_id` itself was supplied (it is never echoed or
/// used as a fallback result).
///
/// The returned id is raw and must only be used internally after
/// pseudonymization.
pub fn try_resolve_opencode_native_session_id(
    conn: &Connection,
    provider_thread_id: &str,
) -> Result<Option<String>, ShadowSourceError> {
    if provider_thread_id.trim().is_empty() {
        return Ok(None);
    }

    let primary_sql = format!(
        "SELECT json_extract(payload_json, '$.nativeThreadRef.nativeId') \
         FROM {PROVIDER_THREADS_TABLE} \
         WHERE provider_thread_id = ?1 \
           AND lower(COALESCE(provider, '')) = 'opencode' \
           AND json_valid(payload_json) \
           AND typeof(json_extract(payload_json, '$.nativeThreadRef.nativeId')) = 'text' \
         LIMIT 1"
    );
    let primary: Option<Option<String>> = conn
        .query_row(&primary_sql, [provider_thread_id], |row| row.get(0))
        .optional()
        .map_err(map_sqlite_error)?;
    if let Some(native_id) = non_empty_native_id(primary.flatten()) {
        return Ok(Some(native_id));
    }

    let fallback_sql = format!(
        "SELECT json_extract(payload_json, '$.nativeThreadId') \
         FROM {RUN_ATTEMPTS_TABLE} \
         WHERE provider_thread_id = ?1 \
           AND lower(COALESCE(provider, '')) = 'opencode' \
           AND json_valid(payload_json) \
           AND typeof(json_extract(payload_json, '$.nativeThreadId')) = 'text' \
         ORDER BY attempt_ordinal DESC, attempt_id DESC \
         LIMIT 1"
    );
    let fallback: Option<Option<String>> = conn
        .query_row(&fallback_sql, [provider_thread_id], |row| row.get(0))
        .optional()
        .map_err(map_sqlite_error)?;
    Ok(non_empty_native_id(fallback.flatten()))
}

/// Infallible convenience wrapper around
/// [`try_resolve_opencode_native_session_id`] returning `None` on SQL errors.
///
/// The returned id is raw and must be pseudonymized before any emission.
pub fn resolve_opencode_native_session_id(
    conn: &Connection,
    provider_thread_id: &str,
) -> Option<String> {
    try_resolve_opencode_native_session_id(conn, provider_thread_id)
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DB: AtomicU64 = AtomicU64::new(1);

    const SCHEMA: &str = "
        CREATE TABLE orchestration_v2_projection_provider_threads (
            provider_thread_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            owner_node_id TEXT,
            provider TEXT NOT NULL,
            provider_session_id TEXT,
            status TEXT,
            first_run_ordinal INTEGER,
            last_run_ordinal INTEGER,
            updated_at INTEGER,
            payload_json TEXT NOT NULL DEFAULT '{}',
            driver TEXT,
            provider_instance_id TEXT
        );
        CREATE TABLE orchestration_v2_projection_run_attempts (
            attempt_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            run_id TEXT NOT NULL,
            attempt_ordinal INTEGER NOT NULL DEFAULT 0,
            root_node_id TEXT,
            provider TEXT NOT NULL,
            provider_thread_id TEXT,
            provider_turn_id TEXT,
            status TEXT,
            payload_json TEXT NOT NULL DEFAULT '{}',
            provider_instance_id TEXT
        );
    ";

    struct TestDb {
        path: PathBuf,
        conn: Connection,
    }

    impl TestDb {
        fn new() -> Self {
            let id = NEXT_DB.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "gestalt_shadow_correlator_{}_{}.db",
                std::process::id(),
                id
            ));
            let _ = std::fs::remove_file(&path);
            let conn = Connection::open(&path).expect("open temp db");
            conn.execute_batch(SCHEMA).expect("create schema");
            Self { path, conn }
        }
    }

    impl Drop for TestDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn insert_provider_thread(
        db: &TestDb,
        provider_thread_id: &str,
        provider: &str,
        payload: &str,
    ) {
        db.conn
            .execute(
                "INSERT INTO orchestration_v2_projection_provider_threads \
                 (provider_thread_id, thread_id, provider, payload_json) \
                 VALUES (?1, 'thread-1', ?2, ?3)",
                rusqlite::params![provider_thread_id, provider, payload],
            )
            .expect("insert provider thread");
    }

    fn insert_attempt(
        db: &TestDb,
        attempt_id: &str,
        provider_thread_id: &str,
        provider: &str,
        attempt_ordinal: i64,
        payload: &str,
    ) {
        db.conn
            .execute(
                "INSERT INTO orchestration_v2_projection_run_attempts \
                 (attempt_id, thread_id, run_id, attempt_ordinal, provider, provider_thread_id, payload_json) \
                 VALUES (?1, 'thread-1', 'run-1', ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    attempt_id,
                    attempt_ordinal,
                    provider,
                    provider_thread_id,
                    payload
                ],
            )
            .expect("insert attempt");
    }

    #[test]
    fn resolves_native_id_from_provider_thread_payload() {
        let db = TestDb::new();
        insert_provider_thread(
            &db,
            "provider-thread-opaque",
            "opencode",
            r#"{"nativeThreadRef":{"nativeId":"ses_native_real"},"secret":"do-not-return"}"#,
        );
        assert_eq!(
            resolve_opencode_native_session_id(&db.conn, "provider-thread-opaque").as_deref(),
            Some("ses_native_real")
        );
        // Transaction derefs to Connection and works through the same API.
        let tx = db.conn.unchecked_transaction().expect("begin tx");
        assert_eq!(
            try_resolve_opencode_native_session_id(&tx, "provider-thread-opaque")
                .expect("query")
                .as_deref(),
            Some("ses_native_real")
        );
        drop(tx);
    }

    #[test]
    fn falls_back_to_run_attempt_native_thread_id() {
        let db = TestDb::new();
        insert_provider_thread(
            &db,
            "provider-thread-fallback",
            "opencode",
            r#"{"other":"value"}"#,
        );
        insert_attempt(
            &db,
            "attempt-1",
            "provider-thread-fallback",
            "opencode",
            1,
            r#"{"nativeThreadId":"ses_old"}"#,
        );
        insert_attempt(
            &db,
            "attempt-2",
            "provider-thread-fallback",
            "opencode",
            2,
            r#"{"nativeThreadId":"ses_latest"}"#,
        );
        assert_eq!(
            resolve_opencode_native_session_id(&db.conn, "provider-thread-fallback").as_deref(),
            Some("ses_latest")
        );
    }

    #[test]
    fn never_echoes_provider_thread_id_and_ignores_other_providers() {
        let db = TestDb::new();
        // Row exists with the opaque id but no native references.
        insert_provider_thread(&db, "provider-thread-empty", "opencode", r#"{}"#);
        assert_eq!(
            resolve_opencode_native_session_id(&db.conn, "provider-thread-empty"),
            None
        );
        // Unknown id returns None.
        assert_eq!(
            resolve_opencode_native_session_id(&db.conn, "does-not-exist"),
            None
        );
        // Non-opencode provider payload is ignored even when it has a native ref.
        insert_provider_thread(
            &db,
            "provider-thread-codex",
            "codex",
            r#"{"nativeThreadRef":{"nativeId":"ses_should_not_match"}}"#,
        );
        assert_eq!(
            resolve_opencode_native_session_id(&db.conn, "provider-thread-codex"),
            None
        );
        // Only provider_thread_id matching works; native id itself is not a key.
        assert_eq!(
            resolve_opencode_native_session_id(&db.conn, "ses_should_not_match"),
            None
        );
    }

    #[test]
    fn malformed_payload_and_non_string_native_ids_are_none_without_panic() {
        let db = TestDb::new();
        insert_provider_thread(&db, "provider-thread-bad-json", "opencode", "not-json{");
        assert_eq!(
            resolve_opencode_native_session_id(&db.conn, "provider-thread-bad-json"),
            None
        );
        insert_provider_thread(
            &db,
            "provider-thread-number",
            "opencode",
            r#"{"nativeThreadRef":{"nativeId":12345}}"#,
        );
        // SQLite json_extract returns an integer; row.get::<String> would fail,
        // but the optional string extraction treats it as no usable native id.
        assert_eq!(
            resolve_opencode_native_session_id(&db.conn, "provider-thread-number"),
            None
        );
        insert_attempt(
            &db,
            "attempt-blank",
            "provider-thread-blank",
            "opencode",
            1,
            r#"{"nativeThreadId":"   "}"#,
        );
        assert_eq!(
            resolve_opencode_native_session_id(&db.conn, "provider-thread-blank"),
            None
        );
    }
}
