//! Durable state for the F08 SQLite shadow collector.
//!
//! [`ShadowStore`] is an additive layer on top of [`StateDb`] that persists
//! collector bookkeeping in the same local SQLite database used by the rest of
//! Gestalt state. Every table is created with `CREATE TABLE IF NOT EXISTS`, so
//! opening the store repeatedly (or after a crash/restart) is safe and never
//! mutates existing tables.
//!
//! Design notes:
//! - All timestamps are stored as fixed-width UTC RFC 3339 strings
//!   (`YYYY-MM-DDTHH:MM:SS.sssZ`) so lexicographic ordering matches time
//!   ordering. Write APIs accept [`DateTime<Utc>`] to make malformed values
//!   impossible; read structs expose the stored strings.
//! - Multi-step writes run inside `StateDb::execute_transaction`, which
//!   commits or rolls back atomically.
//! - JSON payloads are validated and capped at
//!   [`SHADOW_MAX_PAYLOAD_BYTES`] before they touch the database.
//! - No panics: every fallible path returns `anyhow::Result` with context.

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::{OptionalExtension, Row};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::statedb::StateDb;

/// Maximum accepted size (in bytes) for an opaque JSON payload.
pub const SHADOW_MAX_PAYLOAD_BYTES: usize = 16 * 1024;

/// Maximum accepted size (in bytes) for a serialized source cursor.
///
/// Cursors are internal collector state (dedup maps, tracked sessions, scan
/// watermarks) and legitimately grow much larger than event/aggregate payloads
/// (e.g. T3 projections with dozens of tracked threads/messages).
pub const SHADOW_MAX_CURSOR_BYTES: usize = 1024 * 1024;

/// Default retention for seen markers, receipts and delivered rows.
pub const SHADOW_DEFAULT_RETENTION_DAYS: i64 = 30;

/// Lease applied to claimed outbox / Xavier rows so a crashed worker's rows
/// become claimable again instead of being stuck forever.
pub const SHADOW_CLAIM_LEASE_SECS: i64 = 60;

/// Maximum number of `event_id` bind parameters per SQLite `IN (...)` batch query.
const XAVIER_DELIVERY_STATE_BATCH_CHUNK_SIZE: usize = 500;

/// Maximum number of `event_id` bind parameters per chunked `IN (...)` query
/// in [`ShadowStore::get_receipts_batch`], kept well below SQLite's parameter
/// limit.
const RECEIPT_LOOKUP_CHUNK_SIZE: usize = 500;

const SOURCE_COLUMNS: &str =
    "source, adapter_version, generation, status, last_probe_at, last_poll_at, last_error, updated_at";
const CURSOR_COLUMNS: &str = "source, entity, partition, cursor_json, updated_at";
const AGGREGATE_COLUMNS: &str = "source, session_id, window_start, kind, payload_json, updated_at";
const OUTBOX_COLUMNS: &str = "event_id, source, event_type, payload_json, created_at, attempts, next_attempt_at, last_error, state";
const RECEIPT_COLUMNS: &str = "event_id, source, timeline_seq, accepted_at";
const XAVIER_COLUMNS: &str = "event_id, source, state, remote_id, remote_status, attempts, next_attempt_at, last_error, created_at, updated_at, verified_at";

const SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS shadow_sources (
        source TEXT PRIMARY KEY,
        adapter_version TEXT NOT NULL,
        generation INTEGER NOT NULL DEFAULT 1,
        status TEXT,
        last_probe_at TEXT,
        last_poll_at TEXT,
        last_error TEXT,
        updated_at TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS shadow_cursors (
        source TEXT NOT NULL,
        entity TEXT NOT NULL,
        partition TEXT NOT NULL,
        cursor_json TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        PRIMARY KEY (source, entity, partition)
    );

    CREATE TABLE IF NOT EXISTS shadow_seen (
        source TEXT NOT NULL,
        event_id TEXT NOT NULL,
        seen_at TEXT NOT NULL,
        PRIMARY KEY (source, event_id)
    );

    CREATE INDEX IF NOT EXISTS idx_shadow_seen_seen_at ON shadow_seen(seen_at);

    CREATE TABLE IF NOT EXISTS shadow_aggregates (
        source TEXT NOT NULL,
        session_id TEXT NOT NULL,
        window_start TEXT NOT NULL,
        kind TEXT NOT NULL,
        payload_json TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        PRIMARY KEY (source, session_id, window_start, kind)
    );

    CREATE INDEX IF NOT EXISTS idx_shadow_aggregates_session
        ON shadow_aggregates(source, session_id);

    CREATE TABLE IF NOT EXISTS shadow_outbox (
        event_id TEXT PRIMARY KEY,
        source TEXT NOT NULL,
        event_type TEXT NOT NULL,
        payload_json TEXT NOT NULL,
        created_at TEXT NOT NULL,
        attempts INTEGER NOT NULL DEFAULT 0,
        next_attempt_at TEXT NOT NULL,
        last_error TEXT,
        state TEXT NOT NULL DEFAULT 'pending'
    );

    CREATE INDEX IF NOT EXISTS idx_shadow_outbox_due
        ON shadow_outbox(state, next_attempt_at);

    CREATE TABLE IF NOT EXISTS shadow_receipts (
        event_id TEXT PRIMARY KEY,
        source TEXT NOT NULL,
        timeline_seq INTEGER NOT NULL,
        accepted_at TEXT NOT NULL
    );

    CREATE INDEX IF NOT EXISTS idx_shadow_receipts_accepted_at
        ON shadow_receipts(accepted_at);

    CREATE TABLE IF NOT EXISTS xavier_deliveries (
        event_id TEXT PRIMARY KEY,
        source TEXT NOT NULL,
        state TEXT NOT NULL DEFAULT 'pending',
        remote_id TEXT,
        remote_status TEXT,
        attempts INTEGER NOT NULL DEFAULT 0,
        next_attempt_at TEXT NOT NULL,
        last_error TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        verified_at TEXT
    );

    CREATE INDEX IF NOT EXISTS idx_xavier_deliveries_due
        ON xavier_deliveries(state, next_attempt_at);
";

/// A collector source and its adapter generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowSource {
    /// Stable source name (e.g. `claude-code`).
    pub source: String,
    /// Version of the adapter that produced events for this source.
    pub adapter_version: String,
    /// Incremented whenever `adapter_version` changes.
    pub generation: i64,
    /// Optional collector status (e.g. `active`, `paused`).
    pub status: Option<String>,
    /// Last successful probe timestamp (UTC RFC 3339).
    pub last_probe_at: Option<String>,
    /// Last successful poll timestamp (UTC RFC 3339).
    pub last_poll_at: Option<String>,
    /// Last error observed for this source, cleared on a successful upsert.
    pub last_error: Option<String>,
    /// Last update timestamp (UTC RFC 3339).
    pub updated_at: String,
}

/// A resumable cursor for one source/entity/partition triple.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowCursor {
    /// Source name.
    pub source: String,
    /// Logical entity (file, session, ...).
    pub entity: String,
    /// Partition within the entity (e.g. `default`).
    pub partition: String,
    /// Opaque JSON cursor payload.
    pub cursor_json: String,
    /// Last update timestamp (UTC RFC 3339).
    pub updated_at: String,
}

/// A pre-aggregated payload for one source/session/window/kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowAggregate {
    /// Source name.
    pub source: String,
    /// Session identifier.
    pub session_id: String,
    /// Window start timestamp (UTC RFC 3339).
    pub window_start: String,
    /// Aggregate kind (e.g. `tokens`).
    pub kind: String,
    /// Opaque JSON payload.
    pub payload_json: String,
    /// Last update timestamp (UTC RFC 3339).
    pub updated_at: String,
}

/// One durable outbox event awaiting bus delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowOutboxItem {
    /// Unique event identifier (also the idempotency key).
    pub event_id: String,
    /// Source name.
    pub source: String,
    /// Event type.
    pub event_type: String,
    /// Opaque JSON payload.
    pub payload_json: String,
    /// Enqueue timestamp (UTC RFC 3339).
    pub created_at: String,
    /// Number of failed delivery attempts.
    pub attempts: i64,
    /// Earliest time this row may be claimed again (UTC RFC 3339).
    pub next_attempt_at: String,
    /// Last delivery error, if any.
    pub last_error: Option<String>,
    /// Lifecycle state: `pending`, `claimed`, `retry` or `acked`.
    pub state: String,
}

/// Receipt proving the bus accepted an event at a timeline sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowReceipt {
    /// Accepted event identifier.
    pub event_id: String,
    /// Source name.
    pub source: String,
    /// Assigned bus timeline sequence.
    pub timeline_seq: i64,
    /// Acceptance timestamp (UTC RFC 3339).
    pub accepted_at: String,
}

/// Input event entry for [`ShadowStore::record_page_and_cursor_batch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchPageEvent<'a> {
    /// Unique event identifier (also the idempotency key).
    pub event_id: &'a str,
    /// Event type.
    pub event_type: &'a str,
    /// Serialized JSON payload validated against [`SHADOW_MAX_PAYLOAD_BYTES`].
    pub payload_json: &'a str,
}

/// Summary of rows written by [`ShadowStore::record_page_and_cursor_batch`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BatchPageWriteOutcome {
    /// Number of seen markers newly inserted into `shadow_seen`.
    pub seen_inserted: usize,
    /// Number of outbox events newly inserted into `shadow_outbox`.
    pub outbox_enqueued: usize,
}

/// Per-item delivery outcome for [`ShadowStore::apply_outbox_outcomes_batch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchOutboxOutcome<'a> {
    /// Mark the outbox row as acknowledged (`state = 'acked'`).
    Acked {
        /// Event identifier.
        event_id: &'a str,
        /// Timestamp recorded in `next_attempt_at`.
        now: DateTime<Utc>,
    },
    /// Record a failed delivery attempt (`state = 'retry'`, `attempts = attempts + 1`).
    Failed {
        /// Event identifier.
        event_id: &'a str,
        /// Earliest time the row may be claimed again.
        next_attempt_at: DateTime<Utc>,
        /// Error message stored in `last_error`.
        error: &'a str,
    },
}

/// Summary of rows updated by [`ShadowStore::apply_outbox_outcomes_batch`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BatchOutboxUpdateOutcome {
    /// Number of outbox rows transitioned to `acked`.
    pub acked_updated: usize,
    /// Number of outbox rows transitioned to `retry`.
    pub failed_updated: usize,
}

/// Input entry for [`ShadowStore::record_receipts_and_enqueue_xavier_batch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchReceiptEntry<'a> {
    /// Unique shadow event identifier.
    pub event_id: &'a str,
    /// Source name recorded on both the receipt and Xavier delivery row.
    pub source: &'a str,
    /// Assigned bus timeline sequence.
    pub timeline_seq: i64,
}

/// Per-entry outcome of [`ShadowStore::record_receipts_and_enqueue_xavier_batch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchReceiptWriteOutcome {
    /// A new receipt was inserted and its pending Xavier delivery was enqueued.
    Inserted,
    /// A receipt for this `event_id` already existed (existing row included when found).
    AlreadyExists(Option<ShadowReceipt>),
}

/// Delivery state for forwarding an event to Xavier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XavierDelivery {
    /// Event identifier.
    pub event_id: String,
    /// Source name.
    pub source: String,
    /// Lifecycle state: `pending`, `claimed`, `retry`, `sent` or `verified`.
    pub state: String,
    /// Remote Xavier record id once accepted.
    pub remote_id: Option<String>,
    /// Remote status reported by Xavier.
    pub remote_status: Option<String>,
    /// Number of failed delivery attempts.
    pub attempts: i64,
    /// Earliest time this row may be claimed again (UTC RFC 3339).
    pub next_attempt_at: String,
    /// Last delivery error, if any.
    pub last_error: Option<String>,
    /// Enqueue timestamp (UTC RFC 3339).
    pub created_at: String,
    /// Last state transition timestamp (UTC RFC 3339).
    pub updated_at: String,
    /// Verification timestamp (UTC RFC 3339), set by `mark_xavier_verified`.
    pub verified_at: Option<String>,
}

/// Aggregate outbox counters used for lag/health reporting.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutboxStats {
    /// Rows in `pending` state.
    pub pending: i64,
    /// Rows currently leased by a worker.
    pub claimed: i64,
    /// Rows awaiting retry.
    pub retry: i64,
    /// Rows successfully acknowledged.
    pub acked: i64,
    /// Rows claimable at the supplied `now`.
    pub due: i64,
    /// Oldest claimable `created_at`, if any.
    pub oldest_due_at: Option<String>,
}

/// Aggregate Xavier delivery counters used for lag/health reporting.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct XavierDeliveryStats {
    /// Rows in `pending` state.
    pub pending: i64,
    /// Rows currently leased by a worker.
    pub claimed: i64,
    /// Rows awaiting retry.
    pub retry: i64,
    /// Rows accepted by Xavier but not verified.
    pub sent: i64,
    /// Rows verified by Xavier.
    pub verified: i64,
    /// Rows claimable at the supplied `now`.
    pub due: i64,
    /// Oldest claimable `created_at`, if any.
    pub oldest_due_at: Option<String>,
}

/// Number of rows removed by [`ShadowStore::prune_shadow_history`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneReport {
    /// Seen markers removed.
    pub seen: usize,
    /// Receipts removed.
    pub receipts: usize,
    /// Acknowledged outbox rows removed.
    pub outbox: usize,
    /// Sent/verified Xavier deliveries removed.
    pub xavier_deliveries: usize,
}

/// Durable shadow-collector state backed by [`StateDb`].
#[derive(Clone)]
pub struct ShadowStore {
    db: StateDb,
}

impl std::fmt::Debug for ShadowStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShadowStore").finish_non_exhaustive()
    }
}

impl ShadowStore {
    /// Wrap an existing [`StateDb`] and ensure the shadow tables exist.
    pub fn new(db: StateDb) -> Result<Self> {
        let store = Self { db };
        store.ensure_schema()?;
        Ok(store)
    }

    /// Open (or create) a SQLite database at `path` and ensure the shadow schema.
    ///
    /// This is the convenience entry point for the collector's local database
    /// and for tests; callers that already own a [`StateDb`] should use
    /// [`ShadowStore::new`].
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let db = StateDb::open(path)?;
        Self::new(db)
    }

    /// Access the underlying [`StateDb`].
    pub fn db(&self) -> &StateDb {
        &self.db
    }

    /// Create the additive shadow tables and indexes if they do not exist.
    ///
    /// Safe to call repeatedly and concurrently; existing tables are untouched.
    pub fn ensure_schema(&self) -> Result<()> {
        self.db
            .execute_transaction(|tx| {
                tx.execute_batch(SCHEMA_SQL)
                    .context("failed to create shadow store schema")
            })
            .context("failed to ensure shadow store schema")
    }

    // ── Sources ───────────────────────────────────────────────────────

    /// Insert or update a source.
    ///
    /// `generation` is incremented whenever `adapter_version` changes, which
    /// lets collectors invalidate cursors after an adapter upgrade. A `None`
    /// `last_error` clears a previously recorded error.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_source(
        &self,
        source: &str,
        adapter_version: &str,
        status: Option<&str>,
        last_probe_at: Option<DateTime<Utc>>,
        last_poll_at: Option<DateTime<Utc>>,
        last_error: Option<&str>,
    ) -> Result<ShadowSource> {
        require_non_empty("source", source)?;
        require_non_empty("adapter_version", adapter_version)?;

        let now = format_ts(Utc::now());
        let probe = last_probe_at.map(format_ts);
        let poll = last_poll_at.map(format_ts);

        self.db.execute_transaction(|tx| {
            tx.execute(
                "INSERT INTO shadow_sources
                    (source, adapter_version, generation, status, last_probe_at, last_poll_at, last_error, updated_at)
                 VALUES (?1, ?2, 1, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(source) DO UPDATE SET
                    adapter_version = excluded.adapter_version,
                    generation = shadow_sources.generation
                        + CASE WHEN shadow_sources.adapter_version <> excluded.adapter_version
                               THEN 1 ELSE 0 END,
                    status = COALESCE(excluded.status, shadow_sources.status),
                    last_probe_at = COALESCE(excluded.last_probe_at, shadow_sources.last_probe_at),
                    last_poll_at = COALESCE(excluded.last_poll_at, shadow_sources.last_poll_at),
                    last_error = excluded.last_error,
                    updated_at = excluded.updated_at",
                rusqlite::params![source, adapter_version, status, probe, poll, last_error, now],
            )
            .context("failed to upsert shadow source")?;

            tx.query_row(
                &format!("SELECT {SOURCE_COLUMNS} FROM shadow_sources WHERE source = ?1"),
                rusqlite::params![source],
                map_source,
            )
            .optional()
            .context("failed to read shadow source after upsert")?
            .ok_or_else(|| anyhow::anyhow!("shadow source {source} disappeared after upsert"))
        })
    }

    /// Fetch a source by name.
    pub fn get_source(&self, source: &str) -> Result<Option<ShadowSource>> {
        let conn = self.db.conn()?;
        conn.query_row(
            &format!("SELECT {SOURCE_COLUMNS} FROM shadow_sources WHERE source = ?1"),
            rusqlite::params![source],
            map_source,
        )
        .optional()
        .context("failed to read shadow source")
    }

    /// List all known sources, ordered by name.
    pub fn list_sources(&self) -> Result<Vec<ShadowSource>> {
        let conn = self.db.conn()?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {SOURCE_COLUMNS} FROM shadow_sources ORDER BY source ASC"
            ))
            .context("failed to prepare list_sources")?;
        let rows = stmt
            .query_map([], map_source)
            .context("failed to query shadow sources")?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to read shadow sources")
    }

    // ── Cursors ───────────────────────────────────────────────────────

    /// Insert or replace a cursor for `(source, entity, partition)`.
    pub fn upsert_cursor(
        &self,
        source: &str,
        entity: &str,
        partition: &str,
        cursor_json: &str,
        updated_at: DateTime<Utc>,
    ) -> Result<()> {
        require_non_empty("source", source)?;
        require_non_empty("entity", entity)?;
        require_non_empty("partition", partition)?;
        validate_json_payload_with_limit("cursor_json", cursor_json, SHADOW_MAX_CURSOR_BYTES)?;

        self.db.execute_transaction(|tx| {
            tx.execute(
                "INSERT INTO shadow_cursors (source, entity, partition, cursor_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(source, entity, partition) DO UPDATE SET
                    cursor_json = excluded.cursor_json,
                    updated_at = excluded.updated_at",
                rusqlite::params![
                    source,
                    entity,
                    partition,
                    cursor_json,
                    format_ts(updated_at)
                ],
            )
            .context("failed to upsert shadow cursor")?;
            Ok(())
        })
    }

    /// Fetch a cursor by exact key.
    pub fn get_cursor(
        &self,
        source: &str,
        entity: &str,
        partition: &str,
    ) -> Result<Option<ShadowCursor>> {
        let conn = self.db.conn()?;
        conn.query_row(
            &format!(
                "SELECT {CURSOR_COLUMNS} FROM shadow_cursors
                 WHERE source = ?1 AND entity = ?2 AND partition = ?3"
            ),
            rusqlite::params![source, entity, partition],
            map_cursor,
        )
        .optional()
        .context("failed to read shadow cursor")
    }

    /// List every cursor for a source.
    pub fn list_cursors(&self, source: &str) -> Result<Vec<ShadowCursor>> {
        let conn = self.db.conn()?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {CURSOR_COLUMNS} FROM shadow_cursors
                 WHERE source = ?1 ORDER BY entity ASC, partition ASC"
            ))
            .context("failed to prepare list_cursors")?;
        let rows = stmt
            .query_map(rusqlite::params![source], map_cursor)
            .context("failed to query shadow cursors")?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to read shadow cursors")
    }

    /// Delete a cursor. Returns `true` when a row was removed.
    pub fn delete_cursor(&self, source: &str, entity: &str, partition: &str) -> Result<bool> {
        self.db.execute_transaction(|tx| {
            let removed = tx
                .execute(
                    "DELETE FROM shadow_cursors
                     WHERE source = ?1 AND entity = ?2 AND partition = ?3",
                    rusqlite::params![source, entity, partition],
                )
                .context("failed to delete shadow cursor")?;
            Ok(removed > 0)
        })
    }

    // ── Seen markers ──────────────────────────────────────────────────

    /// Atomically record `event_id` as seen for `source`.
    ///
    /// Returns `true` when the marker was newly inserted and `false` when it
    /// was already present. Concurrent callers can never both observe `true`.
    pub fn mark_seen_if_new(
        &self,
        source: &str,
        event_id: &str,
        seen_at: DateTime<Utc>,
    ) -> Result<bool> {
        require_non_empty("source", source)?;
        require_non_empty("event_id", event_id)?;

        self.db.execute_transaction(|tx| {
            let inserted = tx
                .execute(
                    "INSERT OR IGNORE INTO shadow_seen (source, event_id, seen_at)
                     VALUES (?1, ?2, ?3)",
                    rusqlite::params![source, event_id, format_ts(seen_at)],
                )
                .context("failed to insert shadow seen marker")?;
            Ok(inserted > 0)
        })
    }

    /// Check whether an event was already seen for a source.
    pub fn is_seen(&self, source: &str, event_id: &str) -> Result<bool> {
        let conn = self.db.conn()?;
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM shadow_seen WHERE source = ?1 AND event_id = ?2 LIMIT 1",
                rusqlite::params![source, event_id],
                |row| row.get(0),
            )
            .optional()
            .context("failed to check shadow seen marker")?;
        Ok(found.is_some())
    }

    /// Total number of seen markers.
    pub fn seen_count(&self) -> Result<i64> {
        let conn = self.db.conn()?;
        conn.query_row("SELECT COUNT(*) FROM shadow_seen", [], |row| row.get(0))
            .context("failed to count shadow seen markers")
    }

    // ── Aggregates ────────────────────────────────────────────────────

    /// Insert or replace an aggregate payload.
    #[allow(clippy::too_many_arguments)]
    pub fn put_aggregate(
        &self,
        source: &str,
        session_id: &str,
        window_start: DateTime<Utc>,
        kind: &str,
        payload_json: &str,
        updated_at: DateTime<Utc>,
    ) -> Result<()> {
        require_non_empty("source", source)?;
        require_non_empty("session_id", session_id)?;
        require_non_empty("kind", kind)?;
        validate_json_payload("payload_json", payload_json)?;

        self.db.execute_transaction(|tx| {
            tx.execute(
                "INSERT INTO shadow_aggregates
                    (source, session_id, window_start, kind, payload_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(source, session_id, window_start, kind) DO UPDATE SET
                    payload_json = excluded.payload_json,
                    updated_at = excluded.updated_at",
                rusqlite::params![
                    source,
                    session_id,
                    format_ts(window_start),
                    kind,
                    payload_json,
                    format_ts(updated_at)
                ],
            )
            .context("failed to upsert shadow aggregate")?;
            Ok(())
        })
    }

    /// Fetch one aggregate by exact key.
    pub fn get_aggregate(
        &self,
        source: &str,
        session_id: &str,
        window_start: DateTime<Utc>,
        kind: &str,
    ) -> Result<Option<ShadowAggregate>> {
        let conn = self.db.conn()?;
        conn.query_row(
            &format!(
                "SELECT {AGGREGATE_COLUMNS} FROM shadow_aggregates
                 WHERE source = ?1 AND session_id = ?2 AND window_start = ?3 AND kind = ?4"
            ),
            rusqlite::params![source, session_id, format_ts(window_start), kind],
            map_aggregate,
        )
        .optional()
        .context("failed to read shadow aggregate")
    }

    /// List aggregates for a source, newest window first.
    pub fn list_aggregates(&self, source: &str, limit: i64) -> Result<Vec<ShadowAggregate>> {
        let conn = self.db.conn()?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {AGGREGATE_COLUMNS} FROM shadow_aggregates
                 WHERE source = ?1
                 ORDER BY window_start DESC, session_id ASC, kind ASC
                 LIMIT ?2"
            ))
            .context("failed to prepare list_aggregates")?;
        let rows = stmt
            .query_map(rusqlite::params![source, limit.max(0)], map_aggregate)
            .context("failed to query shadow aggregates")?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to read shadow aggregates")
    }

    /// List every aggregate belonging to one session.
    pub fn list_aggregates_for_session(
        &self,
        source: &str,
        session_id: &str,
    ) -> Result<Vec<ShadowAggregate>> {
        let conn = self.db.conn()?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {AGGREGATE_COLUMNS} FROM shadow_aggregates
                 WHERE source = ?1 AND session_id = ?2
                 ORDER BY window_start ASC, kind ASC"
            ))
            .context("failed to prepare list_aggregates_for_session")?;
        let rows = stmt
            .query_map(rusqlite::params![source, session_id], map_aggregate)
            .context("failed to query session aggregates")?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to read session aggregates")
    }

    /// Delete one aggregate. Returns `true` when a row was removed.
    pub fn delete_aggregate(
        &self,
        source: &str,
        session_id: &str,
        window_start: DateTime<Utc>,
        kind: &str,
    ) -> Result<bool> {
        self.db.execute_transaction(|tx| {
            let removed = tx
                .execute(
                    "DELETE FROM shadow_aggregates
                     WHERE source = ?1 AND session_id = ?2 AND window_start = ?3 AND kind = ?4",
                    rusqlite::params![source, session_id, format_ts(window_start), kind],
                )
                .context("failed to delete shadow aggregate")?;
            Ok(removed > 0)
        })
    }

    /// Delete every aggregate for a session (acknowledgement after flushing).
    pub fn delete_aggregates_for_session(&self, source: &str, session_id: &str) -> Result<usize> {
        self.db.execute_transaction(|tx| {
            let removed = tx
                .execute(
                    "DELETE FROM shadow_aggregates WHERE source = ?1 AND session_id = ?2",
                    rusqlite::params![source, session_id],
                )
                .context("failed to delete session aggregates")?;
            Ok(removed)
        })
    }

    // ── Outbox ────────────────────────────────────────────────────────

    /// Enqueue an outbox event idempotently.
    ///
    /// Returns `true` when the event was inserted and `false` when it already
    /// existed (no duplicate is created and the existing row is untouched).
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_outbox(
        &self,
        event_id: &str,
        source: &str,
        event_type: &str,
        payload_json: &str,
        created_at: DateTime<Utc>,
        next_attempt_at: DateTime<Utc>,
    ) -> Result<bool> {
        require_non_empty("event_id", event_id)?;
        require_non_empty("source", source)?;
        require_non_empty("event_type", event_type)?;
        validate_json_payload("payload_json", payload_json)?;

        self.db.execute_transaction(|tx| {
            let inserted = tx
                .execute(
                    "INSERT OR IGNORE INTO shadow_outbox
                        (event_id, source, event_type, payload_json, created_at, attempts, next_attempt_at, last_error, state)
                     VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, NULL, 'pending')",
                    rusqlite::params![
                        event_id,
                        source,
                        event_type,
                        payload_json,
                        format_ts(created_at),
                        format_ts(next_attempt_at)
                    ],
                )
                .context("failed to enqueue shadow outbox event")?;
            Ok(inserted > 0)
        })
    }

    /// Claim up to `limit` due outbox rows for delivery.
    ///
    /// Due rows are those in `pending`, `retry` or an expired `claimed` lease
    /// whose `next_attempt_at <= now`. Each claimed row gets a fresh lease of
    /// [`SHADOW_CLAIM_LEASE_SECS`] so a crashed worker cannot lose it.
    pub fn claim_due_outbox(
        &self,
        now: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<ShadowOutboxItem>> {
        let now_str = format_ts(now);
        let lease_until = format_ts(now + Duration::seconds(SHADOW_CLAIM_LEASE_SECS));
        let limit = limit.max(0);

        self.db.execute_transaction(|tx| {
            let mut items = {
                let mut stmt = tx
                    .prepare(&format!(
                        "SELECT {OUTBOX_COLUMNS} FROM shadow_outbox
                         WHERE state IN ('pending', 'retry', 'claimed')
                           AND next_attempt_at <= ?1
                         ORDER BY next_attempt_at ASC, created_at ASC
                         LIMIT ?2"
                    ))
                    .context("failed to prepare claim_due_outbox")?;
                let rows = stmt
                    .query_map(rusqlite::params![now_str, limit], map_outbox)
                    .context("failed to query due outbox rows")?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .context("failed to read due outbox rows")?
            };

            for item in &mut items {
                tx.execute(
                    "UPDATE shadow_outbox
                     SET state = 'claimed', next_attempt_at = ?2
                     WHERE event_id = ?1",
                    rusqlite::params![item.event_id, lease_until],
                )
                .context("failed to lease outbox event")?;
                item.state = "claimed".to_string();
                item.next_attempt_at = lease_until.clone();
            }
            Ok(items)
        })
    }

    /// Mark an outbox event as acknowledged (delivered).
    pub fn mark_outbox_acked(&self, event_id: &str, now: DateTime<Utc>) -> Result<bool> {
        self.db.execute_transaction(|tx| {
            let updated = tx
                .execute(
                    "UPDATE shadow_outbox
                     SET state = 'acked', last_error = NULL, next_attempt_at = ?2
                     WHERE event_id = ?1",
                    rusqlite::params![event_id, format_ts(now)],
                )
                .context("failed to ack outbox event")?;
            Ok(updated > 0)
        })
    }

    /// Record a failed delivery attempt.
    ///
    /// Increments `attempts`, moves the row to `retry`, and schedules the next
    /// attempt at `next_attempt_at`.
    pub fn mark_outbox_failed(
        &self,
        event_id: &str,
        next_attempt_at: DateTime<Utc>,
        error: &str,
    ) -> Result<bool> {
        self.db.execute_transaction(|tx| {
            let updated = tx
                .execute(
                    "UPDATE shadow_outbox
                     SET state = 'retry',
                         attempts = attempts + 1,
                         next_attempt_at = ?2,
                         last_error = ?3
                     WHERE event_id = ?1",
                    rusqlite::params![event_id, format_ts(next_attempt_at), error],
                )
                .context("failed to mark outbox event as failed")?;
            Ok(updated > 0)
        })
    }

    /// Atomically record seen markers, enqueue outbox events, and upsert the
    /// source cursor for a polled page inside a single SQLite transaction.
    ///
    /// All inputs (source, entity, partition, cursor JSON, and every event's
    /// identifiers and JSON payload) are validated before opening a transaction.
    /// An empty `events` slice still upserts the cursor in one transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn record_page_and_cursor_batch(
        &self,
        source: &str,
        entity: &str,
        partition: &str,
        cursor_json: &str,
        events: &[BatchPageEvent<'_>],
        now: DateTime<Utc>,
    ) -> Result<BatchPageWriteOutcome> {
        require_non_empty("source", source)?;
        require_non_empty("entity", entity)?;
        require_non_empty("partition", partition)?;
        validate_json_payload_with_limit("cursor_json", cursor_json, SHADOW_MAX_CURSOR_BYTES)?;
        for event in events {
            require_non_empty("event_id", event.event_id)?;
            require_non_empty("event_type", event.event_type)?;
            validate_json_payload("payload_json", event.payload_json)?;
        }

        let now_str = format_ts(now);
        self.db.execute_transaction(|tx| {
            let mut insert_seen_stmt = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO shadow_seen (source, event_id, seen_at)
                     VALUES (?1, ?2, ?3)",
                )
                .context("failed to prepare batched shadow seen insert")?;
            let mut enqueue_outbox_stmt = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO shadow_outbox
                        (event_id, source, event_type, payload_json, created_at, attempts, next_attempt_at, last_error, state)
                     VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, NULL, 'pending')",
                )
                .context("failed to prepare batched shadow outbox enqueue")?;
            let mut upsert_cursor_stmt = tx
                .prepare_cached(
                    "INSERT INTO shadow_cursors (source, entity, partition, cursor_json, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(source, entity, partition) DO UPDATE SET
                        cursor_json = excluded.cursor_json,
                        updated_at = excluded.updated_at",
                )
                .context("failed to prepare batched shadow cursor upsert")?;

            let mut outcome = BatchPageWriteOutcome::default();
            for event in events {
                let seen_inserted = insert_seen_stmt
                    .execute(rusqlite::params![source, event.event_id, &now_str])
                    .context("failed to insert shadow seen marker in batch")?;
                if seen_inserted > 0 {
                    outcome.seen_inserted += 1;
                }

                let outbox_inserted = enqueue_outbox_stmt
                    .execute(rusqlite::params![
                        event.event_id,
                        source,
                        event.event_type,
                        event.payload_json,
                        &now_str,
                        &now_str
                    ])
                    .context("failed to enqueue shadow outbox event in batch")?;
                if outbox_inserted > 0 {
                    outcome.outbox_enqueued += 1;
                }
            }

            upsert_cursor_stmt
                .execute(rusqlite::params![
                    source,
                    entity,
                    partition,
                    cursor_json,
                    &now_str
                ])
                .context("failed to upsert shadow cursor in batch")?;

            Ok(outcome)
        })
    }

    /// Apply a batch of acknowledged and failed outbox delivery outcomes inside
    /// a single SQLite transaction.
    ///
    /// When `outcomes` is empty, returns [`BatchOutboxUpdateOutcome::default`]
    /// without opening a transaction. All `event_id` values are validated
    /// before opening a transaction.
    pub fn apply_outbox_outcomes_batch(
        &self,
        outcomes: &[BatchOutboxOutcome<'_>],
    ) -> Result<BatchOutboxUpdateOutcome> {
        if outcomes.is_empty() {
            return Ok(BatchOutboxUpdateOutcome::default());
        }

        for outcome in outcomes {
            match outcome {
                BatchOutboxOutcome::Acked { event_id, .. }
                | BatchOutboxOutcome::Failed { event_id, .. } => {
                    require_non_empty("event_id", event_id)?;
                },
            }
        }

        self.db.execute_transaction(|tx| {
            let mut ack_stmt = tx
                .prepare_cached(
                    "UPDATE shadow_outbox
                     SET state = 'acked', last_error = NULL, next_attempt_at = ?2
                     WHERE event_id = ?1",
                )
                .context("failed to prepare batched outbox ack")?;
            let mut fail_stmt = tx
                .prepare_cached(
                    "UPDATE shadow_outbox
                     SET state = 'retry',
                         attempts = attempts + 1,
                         next_attempt_at = ?2,
                         last_error = ?3
                     WHERE event_id = ?1",
                )
                .context("failed to prepare batched outbox failure")?;

            let mut summary = BatchOutboxUpdateOutcome::default();
            for outcome in outcomes {
                match outcome {
                    BatchOutboxOutcome::Acked { event_id, now } => {
                        let updated = ack_stmt
                            .execute(rusqlite::params![event_id, format_ts(*now)])
                            .context("failed to ack outbox event in batch")?;
                        if updated > 0 {
                            summary.acked_updated += 1;
                        }
                    },
                    BatchOutboxOutcome::Failed {
                        event_id,
                        next_attempt_at,
                        error,
                    } => {
                        let updated = fail_stmt
                            .execute(rusqlite::params![
                                event_id,
                                format_ts(*next_attempt_at),
                                error
                            ])
                            .context("failed to mark outbox event as failed in batch")?;
                        if updated > 0 {
                            summary.failed_updated += 1;
                        }
                    },
                }
            }

            Ok(summary)
        })
    }

    /// Fetch one outbox row by event id.
    pub fn get_outbox(&self, event_id: &str) -> Result<Option<ShadowOutboxItem>> {
        let conn = self.db.conn()?;
        conn.query_row(
            &format!("SELECT {OUTBOX_COLUMNS} FROM shadow_outbox WHERE event_id = ?1"),
            rusqlite::params![event_id],
            map_outbox,
        )
        .optional()
        .context("failed to read shadow outbox event")
    }

    /// List outbox rows, optionally filtered by exact state.
    pub fn list_outbox(&self, state: Option<&str>, limit: i64) -> Result<Vec<ShadowOutboxItem>> {
        let conn = self.db.conn()?;
        let limit = limit.max(0);
        let mut items = Vec::new();
        match state {
            Some(state) => {
                let mut stmt = conn
                    .prepare(&format!(
                        "SELECT {OUTBOX_COLUMNS} FROM shadow_outbox
                         WHERE state = ?1 ORDER BY created_at ASC LIMIT ?2"
                    ))
                    .context("failed to prepare list_outbox by state")?;
                let rows = stmt
                    .query_map(rusqlite::params![state, limit], map_outbox)
                    .context("failed to query outbox rows by state")?;
                items.extend(
                    rows.collect::<rusqlite::Result<Vec<_>>>()
                        .context("failed to read outbox rows by state")?,
                );
            },
            None => {
                let mut stmt = conn
                    .prepare(&format!(
                        "SELECT {OUTBOX_COLUMNS} FROM shadow_outbox
                         ORDER BY created_at ASC LIMIT ?1"
                    ))
                    .context("failed to prepare list_outbox")?;
                let rows = stmt
                    .query_map(rusqlite::params![limit], map_outbox)
                    .context("failed to query outbox rows")?;
                items.extend(
                    rows.collect::<rusqlite::Result<Vec<_>>>()
                        .context("failed to read outbox rows")?,
                );
            },
        }
        Ok(items)
    }

    /// Compute outbox health counters at `now`.
    pub fn outbox_stats(&self, now: DateTime<Utc>) -> Result<OutboxStats> {
        let conn = self.db.conn()?;
        conn.query_row(
            "SELECT
                COALESCE(SUM(CASE WHEN state = 'pending' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN state = 'claimed' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN state = 'retry' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN state = 'acked' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN state IN ('pending', 'retry', 'claimed')
                                   AND next_attempt_at <= ?1 THEN 1 ELSE 0 END), 0),
                MIN(CASE WHEN state IN ('pending', 'retry', 'claimed')
                         THEN created_at END)
             FROM shadow_outbox",
            rusqlite::params![format_ts(now)],
            |row| {
                Ok(OutboxStats {
                    pending: row.get(0)?,
                    claimed: row.get(1)?,
                    retry: row.get(2)?,
                    acked: row.get(3)?,
                    due: row.get(4)?,
                    oldest_due_at: row.get(5)?,
                })
            },
        )
        .context("failed to compute outbox stats")
    }

    // ── Receipts ──────────────────────────────────────────────────────

    /// Insert an acceptance receipt.
    ///
    /// Returns `true` when inserted and `false` when a receipt for `event_id`
    /// already exists (the existing receipt is left untouched).
    pub fn insert_receipt(
        &self,
        event_id: &str,
        source: &str,
        timeline_seq: i64,
        accepted_at: DateTime<Utc>,
    ) -> Result<bool> {
        require_non_empty("event_id", event_id)?;
        require_non_empty("source", source)?;

        self.db.execute_transaction(|tx| {
            let inserted = tx
                .execute(
                    "INSERT OR IGNORE INTO shadow_receipts
                        (event_id, source, timeline_seq, accepted_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![event_id, source, timeline_seq, format_ts(accepted_at)],
                )
                .context("failed to insert shadow receipt")?;
            Ok(inserted > 0)
        })
    }

    /// Fetch a receipt by event id.
    pub fn get_receipt(&self, event_id: &str) -> Result<Option<ShadowReceipt>> {
        let conn = self.db.conn()?;
        conn.query_row(
            &format!("SELECT {RECEIPT_COLUMNS} FROM shadow_receipts WHERE event_id = ?1"),
            rusqlite::params![event_id],
            map_receipt,
        )
        .optional()
        .context("failed to read shadow receipt")
    }

    /// Fetch existing receipts for a slice of event ids using chunked `IN (...)`
    /// queries (at most 500 parameters per query).
    pub fn get_receipts_batch(&self, event_ids: &[&str]) -> Result<HashMap<String, ShadowReceipt>> {
        if event_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let mut seen = HashSet::with_capacity(event_ids.len());
        let unique_ids: Vec<&str> = event_ids
            .iter()
            .copied()
            .filter(|id| seen.insert(*id))
            .collect();

        let conn = self.db.conn()?;
        let mut results = HashMap::new();

        for chunk in unique_ids.chunks(RECEIPT_LOOKUP_CHUNK_SIZE) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT {RECEIPT_COLUMNS} FROM shadow_receipts WHERE event_id IN ({placeholders})"
            );
            let mut stmt = conn
                .prepare(&sql)
                .context("failed to prepare batched shadow receipt lookup")?;
            let rows = stmt
                .query_map(
                    rusqlite::params_from_iter(chunk.iter().copied()),
                    map_receipt,
                )
                .context("failed to query shadow receipts batch")?;
            for row in rows {
                let receipt = row.context("failed to read shadow receipt row in batch")?;
                results.insert(receipt.event_id.clone(), receipt);
            }
        }

        Ok(results)
    }

    /// Insert new acceptance receipts and enqueue pending Xavier deliveries for
    /// all newly inserted receipts inside a single SQLite transaction.
    ///
    /// Returns one [`BatchReceiptWriteOutcome`] per entry in the same order as
    /// `entries`. When `entries` is empty, returns `Ok(Vec::new())` without
    /// opening a transaction.
    pub fn record_receipts_and_enqueue_xavier_batch(
        &self,
        entries: &[BatchReceiptEntry<'_>],
        now: DateTime<Utc>,
    ) -> Result<Vec<BatchReceiptWriteOutcome>> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }

        for entry in entries {
            require_non_empty("event_id", entry.event_id)?;
            require_non_empty("source", entry.source)?;
        }

        let now_str = format_ts(now);
        self.db.execute_transaction(|tx| {
            let mut insert_receipt_stmt = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO shadow_receipts
                        (event_id, source, timeline_seq, accepted_at)
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .context("failed to prepare batched shadow receipt insert")?;
            let mut enqueue_xavier_stmt = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO xavier_deliveries
                        (event_id, source, state, remote_id, remote_status, attempts,
                         next_attempt_at, last_error, created_at, updated_at, verified_at)
                     VALUES (?1, ?2, 'pending', NULL, NULL, 0, ?3, NULL, ?4, ?4, NULL)",
                )
                .context("failed to prepare batched Xavier delivery enqueue")?;
            let mut select_receipt_stmt = tx
                .prepare_cached(&format!(
                    "SELECT {RECEIPT_COLUMNS} FROM shadow_receipts WHERE event_id = ?1"
                ))
                .context("failed to prepare conflict shadow receipt lookup")?;

            let mut outcomes = Vec::with_capacity(entries.len());
            for entry in entries {
                let inserted = insert_receipt_stmt
                    .execute(rusqlite::params![
                        entry.event_id,
                        entry.source,
                        entry.timeline_seq,
                        &now_str
                    ])
                    .context("failed to insert shadow receipt in batch")?;
                if inserted > 0 {
                    enqueue_xavier_stmt
                        .execute(rusqlite::params![
                            entry.event_id,
                            entry.source,
                            &now_str,
                            &now_str
                        ])
                        .context("failed to enqueue Xavier delivery in batch")?;
                    outcomes.push(BatchReceiptWriteOutcome::Inserted);
                } else {
                    let existing = select_receipt_stmt
                        .query_row(rusqlite::params![entry.event_id], map_receipt)
                        .optional()
                        .context("failed to read conflicting shadow receipt in batch")?;
                    outcomes.push(BatchReceiptWriteOutcome::AlreadyExists(existing));
                }
            }
            Ok(outcomes)
        })
    }

    /// Total number of receipts.
    pub fn receipt_count(&self) -> Result<i64> {
        let conn = self.db.conn()?;
        conn.query_row("SELECT COUNT(*) FROM shadow_receipts", [], |row| row.get(0))
            .context("failed to count shadow receipts")
    }

    // ── Xavier deliveries ─────────────────────────────────────────────

    /// Enqueue a Xavier delivery idempotently.
    ///
    /// Returns `true` when inserted and `false` when the event already exists.
    pub fn enqueue_xavier_delivery(
        &self,
        event_id: &str,
        source: &str,
        created_at: DateTime<Utc>,
        next_attempt_at: DateTime<Utc>,
    ) -> Result<bool> {
        require_non_empty("event_id", event_id)?;
        require_non_empty("source", source)?;

        self.db.execute_transaction(|tx| {
            let now = format_ts(created_at);
            let inserted = tx
                .execute(
                    "INSERT OR IGNORE INTO xavier_deliveries
                        (event_id, source, state, remote_id, remote_status, attempts,
                         next_attempt_at, last_error, created_at, updated_at, verified_at)
                     VALUES (?1, ?2, 'pending', NULL, NULL, 0, ?3, NULL, ?4, ?4, NULL)",
                    rusqlite::params![event_id, source, format_ts(next_attempt_at), now],
                )
                .context("failed to enqueue Xavier delivery")?;
            Ok(inserted > 0)
        })
    }

    /// Claim up to `limit` due Xavier deliveries, applying the same lease
    /// semantics as [`ShadowStore::claim_due_outbox`].
    pub fn claim_due_xavier_deliveries(
        &self,
        now: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<XavierDelivery>> {
        let now_str = format_ts(now);
        let lease_until = format_ts(now + Duration::seconds(SHADOW_CLAIM_LEASE_SECS));
        let limit = limit.max(0);

        self.db.execute_transaction(|tx| {
            let mut items = {
                let mut stmt = tx
                    .prepare(&format!(
                        "SELECT {XAVIER_COLUMNS} FROM xavier_deliveries
                         WHERE state IN ('pending', 'retry', 'claimed')
                           AND next_attempt_at <= ?1
                         ORDER BY next_attempt_at ASC, created_at ASC
                         LIMIT ?2"
                    ))
                    .context("failed to prepare claim_due_xavier_deliveries")?;
                let rows = stmt
                    .query_map(rusqlite::params![now_str, limit], map_xavier)
                    .context("failed to query due Xavier deliveries")?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .context("failed to read due Xavier deliveries")?
            };

            for item in &mut items {
                tx.execute(
                    "UPDATE xavier_deliveries
                     SET state = 'claimed', next_attempt_at = ?2
                     WHERE event_id = ?1",
                    rusqlite::params![item.event_id, lease_until],
                )
                .context("failed to lease Xavier delivery")?;
                item.state = "claimed".to_string();
                item.next_attempt_at = lease_until.clone();
            }
            Ok(items)
        })
    }

    /// Mark a delivery as accepted by Xavier (`sent`).
    pub fn mark_xavier_sent(
        &self,
        event_id: &str,
        remote_id: &str,
        remote_status: Option<&str>,
        updated_at: DateTime<Utc>,
    ) -> Result<bool> {
        self.db.execute_transaction(|tx| {
            let updated = tx
                .execute(
                    "UPDATE xavier_deliveries
                     SET state = 'sent',
                         remote_id = ?2,
                         remote_status = ?3,
                         last_error = NULL,
                         updated_at = ?4
                     WHERE event_id = ?1",
                    rusqlite::params![event_id, remote_id, remote_status, format_ts(updated_at)],
                )
                .context("failed to mark Xavier delivery as sent")?;
            Ok(updated > 0)
        })
    }

    /// Mark a delivery as verified by Xavier.
    pub fn mark_xavier_verified(&self, event_id: &str, verified_at: DateTime<Utc>) -> Result<bool> {
        let verified = format_ts(verified_at);
        self.db.execute_transaction(|tx| {
            let updated = tx
                .execute(
                    "UPDATE xavier_deliveries
                     SET state = 'verified',
                         verified_at = ?2,
                         updated_at = ?2
                     WHERE event_id = ?1",
                    rusqlite::params![event_id, verified],
                )
                .context("failed to mark Xavier delivery as verified")?;
            Ok(updated > 0)
        })
    }

    /// Schedule a retry after a failed Xavier delivery.
    pub fn mark_xavier_retry(
        &self,
        event_id: &str,
        next_attempt_at: DateTime<Utc>,
        error: &str,
        updated_at: DateTime<Utc>,
    ) -> Result<bool> {
        self.db.execute_transaction(|tx| {
            let updated = tx
                .execute(
                    "UPDATE xavier_deliveries
                     SET state = 'retry',
                         attempts = attempts + 1,
                         next_attempt_at = ?2,
                         last_error = ?3,
                         updated_at = ?4
                     WHERE event_id = ?1",
                    rusqlite::params![
                        event_id,
                        format_ts(next_attempt_at),
                        error,
                        format_ts(updated_at)
                    ],
                )
                .context("failed to schedule Xavier delivery retry")?;
            Ok(updated > 0)
        })
    }

    /// Fetch one Xavier delivery by event id.
    pub fn get_xavier_delivery(&self, event_id: &str) -> Result<Option<XavierDelivery>> {
        let conn = self.db.conn()?;
        conn.query_row(
            &format!("SELECT {XAVIER_COLUMNS} FROM xavier_deliveries WHERE event_id = ?1"),
            rusqlite::params![event_id],
            map_xavier,
        )
        .optional()
        .context("failed to read Xavier delivery")
    }

    /// Fetch Xavier delivery states for a batch of event ids.
    ///
    /// Splits `event_ids` into chunks of at most 500 parameters to stay well
    /// below SQLite's bind variable limit across all builds. Missing ids are
    /// omitted from the returned map.
    pub fn get_xavier_delivery_states(
        &self,
        event_ids: &[String],
    ) -> Result<HashMap<String, String>> {
        if event_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let mut states = HashMap::new();
        for chunk in event_ids.chunks(XAVIER_DELIVERY_STATE_BATCH_CHUNK_SIZE) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT event_id, state FROM xavier_deliveries WHERE event_id IN ({placeholders})"
            );
            let conn = self.db.conn()?;
            let mut stmt = conn
                .prepare(&sql)
                .context("failed to prepare get_xavier_delivery_states")?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .context("failed to query Xavier delivery states")?;
            for row in rows {
                let (event_id, state) = row.context("failed to read Xavier delivery state")?;
                states.insert(event_id, state);
            }
        }
        Ok(states)
    }

    /// List deliveries that still need work (`pending`, `retry`, `claimed`).
    pub fn list_pending_xavier_deliveries(&self, limit: i64) -> Result<Vec<XavierDelivery>> {
        let conn = self.db.conn()?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {XAVIER_COLUMNS} FROM xavier_deliveries
                 WHERE state IN ('pending', 'retry', 'claimed')
                 ORDER BY next_attempt_at ASC, created_at ASC
                 LIMIT ?1"
            ))
            .context("failed to prepare list_pending_xavier_deliveries")?;
        let rows = stmt
            .query_map(rusqlite::params![limit.max(0)], map_xavier)
            .context("failed to query pending Xavier deliveries")?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to read pending Xavier deliveries")
    }

    /// Compute Xavier delivery health counters at `now`.
    pub fn xavier_delivery_stats(&self, now: DateTime<Utc>) -> Result<XavierDeliveryStats> {
        let conn = self.db.conn()?;
        conn.query_row(
            "SELECT
                COALESCE(SUM(CASE WHEN state = 'pending' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN state = 'claimed' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN state = 'retry' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN state = 'sent' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN state = 'verified' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN state IN ('pending', 'retry', 'claimed')
                                   AND next_attempt_at <= ?1 THEN 1 ELSE 0 END), 0),
                MIN(CASE WHEN state IN ('pending', 'retry', 'claimed')
                         THEN created_at END)
             FROM xavier_deliveries",
            rusqlite::params![format_ts(now)],
            |row| {
                Ok(XavierDeliveryStats {
                    pending: row.get(0)?,
                    claimed: row.get(1)?,
                    retry: row.get(2)?,
                    sent: row.get(3)?,
                    verified: row.get(4)?,
                    due: row.get(5)?,
                    oldest_due_at: row.get(6)?,
                })
            },
        )
        .context("failed to compute Xavier delivery stats")
    }

    // ── Retention ─────────────────────────────────────────────────────

    /// Delete history older than `cutoff`.
    ///
    /// Removes seen markers, receipts, acknowledged outbox rows and
    /// sent/verified Xavier deliveries older than `cutoff`. Cursors, sources,
    /// aggregates and in-flight rows are never pruned.
    pub fn prune_shadow_history(&self, cutoff: DateTime<Utc>) -> Result<PruneReport> {
        let cutoff = format_ts(cutoff);
        self.db.execute_transaction(|tx| {
            let seen = tx
                .execute(
                    "DELETE FROM shadow_seen WHERE seen_at < ?1",
                    rusqlite::params![cutoff],
                )
                .context("failed to prune shadow seen markers")?;
            let receipts = tx
                .execute(
                    "DELETE FROM shadow_receipts WHERE accepted_at < ?1",
                    rusqlite::params![cutoff],
                )
                .context("failed to prune shadow receipts")?;
            let outbox = tx
                .execute(
                    "DELETE FROM shadow_outbox
                     WHERE state = 'acked' AND created_at < ?1",
                    rusqlite::params![cutoff],
                )
                .context("failed to prune acknowledged outbox rows")?;
            let xavier_deliveries = tx
                .execute(
                    "DELETE FROM xavier_deliveries
                     WHERE state IN ('sent', 'verified') AND updated_at < ?1",
                    rusqlite::params![cutoff],
                )
                .context("failed to prune Xavier deliveries")?;

            Ok(PruneReport {
                seen,
                receipts,
                outbox,
                xavier_deliveries,
            })
        })
    }

    /// Prune history older than [`SHADOW_DEFAULT_RETENTION_DAYS`] days.
    pub fn prune_shadow_history_default(&self) -> Result<PruneReport> {
        let cutoff = Utc::now() - Duration::days(SHADOW_DEFAULT_RETENTION_DAYS);
        self.prune_shadow_history(cutoff)
    }
}

// ── Helpers ───────────────────────────────────────────────────────────

fn format_ts(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn require_non_empty(field: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        bail!("{field} must not be empty");
    }
    Ok(())
}

fn validate_json_payload(field: &str, payload: &str) -> Result<()> {
    validate_json_payload_with_limit(field, payload, SHADOW_MAX_PAYLOAD_BYTES)
}

fn validate_json_payload_with_limit(field: &str, payload: &str, max_bytes: usize) -> Result<()> {
    if payload.len() > max_bytes {
        bail!(
            "{field} exceeds maximum size ({} > {} bytes)",
            payload.len(),
            max_bytes
        );
    }
    serde_json::from_str::<Value>(payload).with_context(|| format!("{field} is not valid JSON"))?;
    Ok(())
}

fn map_source(row: &Row<'_>) -> rusqlite::Result<ShadowSource> {
    Ok(ShadowSource {
        source: row.get(0)?,
        adapter_version: row.get(1)?,
        generation: row.get(2)?,
        status: row.get(3)?,
        last_probe_at: row.get(4)?,
        last_poll_at: row.get(5)?,
        last_error: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

fn map_cursor(row: &Row<'_>) -> rusqlite::Result<ShadowCursor> {
    Ok(ShadowCursor {
        source: row.get(0)?,
        entity: row.get(1)?,
        partition: row.get(2)?,
        cursor_json: row.get(3)?,
        updated_at: row.get(4)?,
    })
}

fn map_aggregate(row: &Row<'_>) -> rusqlite::Result<ShadowAggregate> {
    Ok(ShadowAggregate {
        source: row.get(0)?,
        session_id: row.get(1)?,
        window_start: row.get(2)?,
        kind: row.get(3)?,
        payload_json: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

fn map_outbox(row: &Row<'_>) -> rusqlite::Result<ShadowOutboxItem> {
    Ok(ShadowOutboxItem {
        event_id: row.get(0)?,
        source: row.get(1)?,
        event_type: row.get(2)?,
        payload_json: row.get(3)?,
        created_at: row.get(4)?,
        attempts: row.get(5)?,
        next_attempt_at: row.get(6)?,
        last_error: row.get(7)?,
        state: row.get(8)?,
    })
}

fn map_receipt(row: &Row<'_>) -> rusqlite::Result<ShadowReceipt> {
    Ok(ShadowReceipt {
        event_id: row.get(0)?,
        source: row.get(1)?,
        timeline_seq: row.get(2)?,
        accepted_at: row.get(3)?,
    })
}

fn map_xavier(row: &Row<'_>) -> rusqlite::Result<XavierDelivery> {
    Ok(XavierDelivery {
        event_id: row.get(0)?,
        source: row.get(1)?,
        state: row.get(2)?,
        remote_id: row.get(3)?,
        remote_status: row.get(4)?,
        attempts: row.get(5)?,
        next_attempt_at: row.get(6)?,
        last_error: row.get(7)?,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
        verified_at: row.get(10)?,
    })
}

// ── Tests ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::path::PathBuf;

    struct TempDb {
        path: PathBuf,
    }

    impl TempDb {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "gestalt_shadow_{tag}_{}_{}.db",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            Self { path }
        }

        fn store(&self) -> ShadowStore {
            ShadowStore::open(&self.path).expect("open shadow store")
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{}", self.path.display(), suffix));
            }
        }
    }

    fn ts(seconds: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .single()
            .expect("valid timestamp")
            + Duration::seconds(seconds)
    }

    fn table_names(store: &ShadowStore) -> Vec<String> {
        let conn = store.db().conn().expect("db conn");
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .expect("prepare table query");
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query tables");
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect tables")
    }

    #[test]
    fn ensure_schema_is_idempotent() {
        let temp = TempDb::new("schema");
        let store = temp.store();
        store.ensure_schema().expect("second ensure_schema");

        let tables = table_names(&store);
        for expected in [
            "shadow_sources",
            "shadow_cursors",
            "shadow_seen",
            "shadow_aggregates",
            "shadow_outbox",
            "shadow_receipts",
            "xavier_deliveries",
        ] {
            assert!(
                tables.iter().any(|t| t == expected),
                "missing table {expected}"
            );
        }

        // Re-opening the same DB must not fail or duplicate schema work.
        let reopened = temp.store();
        assert_eq!(table_names(&reopened).len(), tables.len());
    }

    #[test]
    fn source_upsert_tracks_generation_and_clears_errors() {
        let temp = TempDb::new("source");
        let store = temp.store();

        let first = store
            .upsert_source(
                "claude-code",
                "1.0.0",
                Some("active"),
                Some(ts(10)),
                None,
                Some("probe failed"),
            )
            .expect("first upsert");
        assert_eq!(first.generation, 1);
        assert_eq!(first.last_error.as_deref(), Some("probe failed"));

        let same = store
            .upsert_source("claude-code", "1.0.0", None, None, Some(ts(20)), None)
            .expect("same version upsert");
        assert_eq!(same.generation, 1, "same adapter version must not bump");
        assert!(same.last_error.is_none(), "success clears last_error");
        assert_eq!(same.status.as_deref(), Some("active"));
        assert_eq!(same.last_poll_at, Some(format_ts(ts(20))));

        let upgraded = store
            .upsert_source("claude-code", "2.0.0", None, None, None, None)
            .expect("upgrade upsert");
        assert_eq!(upgraded.generation, 2, "adapter change bumps generation");

        let sources = store.list_sources().expect("list sources");
        assert_eq!(sources.len(), 1);
        assert_eq!(store.get_source("missing").expect("get missing"), None);
    }

    #[test]
    fn cursor_roundtrip_and_json_validation() {
        let temp = TempDb::new("cursor");
        let store = temp.store();

        store
            .upsert_cursor(
                "claude-code",
                "session-1",
                "default",
                r#"{"offset":42}"#,
                ts(1),
            )
            .expect("upsert cursor");
        store
            .upsert_cursor(
                "claude-code",
                "session-1",
                "default",
                r#"{"offset":84}"#,
                ts(2),
            )
            .expect("update cursor");

        let cursor = store
            .get_cursor("claude-code", "session-1", "default")
            .expect("get cursor")
            .expect("cursor exists");
        assert_eq!(cursor.cursor_json, r#"{"offset":84}"#);
        assert_eq!(cursor.updated_at, format_ts(ts(2)));

        store
            .upsert_cursor("claude-code", "session-2", "default", "{}", ts(3))
            .expect("second cursor");
        assert_eq!(store.list_cursors("claude-code").expect("list").len(), 2);
        assert!(store
            .delete_cursor("claude-code", "session-2", "default")
            .expect("delete"));
        assert!(!store
            .delete_cursor("claude-code", "session-2", "default")
            .expect("delete again"));

        assert!(store
            .upsert_cursor("claude-code", "bad", "default", "not-json", ts(4))
            .is_err());

        // Cursors may exceed the generic event/aggregate payload cap (T3
        // projections track many threads) up to SHADOW_MAX_CURSOR_BYTES.
        let large_cursor = format!("{{\"data\":\"{}\"}}", "x".repeat(SHADOW_MAX_PAYLOAD_BYTES));
        store
            .upsert_cursor("t3", "t3", "v1", &large_cursor, ts(5))
            .expect("large cursor accepted");
        assert_eq!(
            store
                .get_cursor("t3", "t3", "v1")
                .expect("get large cursor")
                .expect("large cursor exists")
                .cursor_json
                .len(),
            large_cursor.len()
        );
        let too_large_cursor = format!("{{\"data\":\"{}\"}}", "x".repeat(SHADOW_MAX_CURSOR_BYTES));
        assert!(store
            .upsert_cursor("t3", "too-large", "v1", &too_large_cursor, ts(6))
            .is_err());
    }

    #[test]
    fn mark_seen_is_atomic_across_threads() {
        let temp = TempDb::new("seen");
        let store = temp.store();

        assert!(store
            .mark_seen_if_new("src", "evt-1", ts(1))
            .expect("first seen"));
        assert!(!store
            .mark_seen_if_new("src", "evt-1", ts(2))
            .expect("duplicate seen"));
        assert!(store.is_seen("src", "evt-1").expect("is_seen"));
        assert!(!store.is_seen("src", "evt-2").expect("is_seen missing"));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let store = store.clone();
            handles.push(std::thread::spawn(move || {
                store
                    .mark_seen_if_new("src", "evt-race", ts(3))
                    .expect("race insert")
            }));
        }
        let winners = handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .filter(|inserted| *inserted)
            .count();
        assert_eq!(winners, 1, "exactly one caller may insert the marker");
        assert_eq!(store.seen_count().expect("seen count"), 2);
    }

    #[test]
    fn aggregates_upsert_list_and_delete() {
        let temp = TempDb::new("aggregates");
        let store = temp.store();

        store
            .put_aggregate("src", "s1", ts(0), "tokens", r#"{"in":1}"#, ts(1))
            .expect("put first");
        store
            .put_aggregate("src", "s1", ts(0), "tokens", r#"{"in":2}"#, ts(2))
            .expect("update first");
        store
            .put_aggregate("src", "s1", ts(60), "cost", r#"{"usd":0.1}"#, ts(3))
            .expect("put second");
        store
            .put_aggregate("src", "s2", ts(0), "tokens", r#"{"in":9}"#, ts(4))
            .expect("put other session");

        let updated = store
            .get_aggregate("src", "s1", ts(0), "tokens")
            .expect("get aggregate")
            .expect("aggregate exists");
        assert_eq!(updated.payload_json, r#"{"in":2}"#);

        let listed = store.list_aggregates("src", 10).expect("list aggregates");
        assert_eq!(listed.len(), 3);
        assert_eq!(
            store
                .list_aggregates_for_session("src", "s1")
                .expect("session list")
                .len(),
            2
        );

        assert!(store
            .delete_aggregate("src", "s1", ts(0), "tokens")
            .expect("delete aggregate"));
        assert!(store
            .get_aggregate("src", "s1", ts(0), "tokens")
            .expect("get deleted")
            .is_none());
        assert_eq!(
            store
                .delete_aggregates_for_session("src", "s1")
                .expect("delete session"),
            1
        );

        assert!(store
            .put_aggregate("src", "s1", ts(0), "tokens", "not-json", ts(1))
            .is_err());
    }

    #[test]
    fn outbox_enqueue_claim_ack_and_retry() {
        let temp = TempDb::new("outbox");
        let store = temp.store();

        assert!(store
            .enqueue_outbox("evt-1", "src", "session", r#"{"a":1}"#, ts(0), ts(0))
            .expect("enqueue"));
        assert!(!store
            .enqueue_outbox("evt-1", "src", "session", r#"{"a":1}"#, ts(0), ts(0))
            .expect("duplicate enqueue"));
        assert_eq!(store.list_outbox(None, 10).expect("list").len(), 1);

        let claimed = store.claim_due_outbox(ts(1), 10).expect("claim");
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].state, "claimed");

        // A second claim before the lease expires must return nothing.
        assert!(store
            .claim_due_outbox(ts(2), 10)
            .expect("claim leased")
            .is_empty());

        assert!(store
            .mark_outbox_failed("evt-1", ts(30), "bus down")
            .expect("mark failed"));
        let failed = store
            .get_outbox("evt-1")
            .expect("get failed")
            .expect("row exists");
        assert_eq!(failed.state, "retry");
        assert_eq!(failed.attempts, 1);
        assert_eq!(failed.last_error.as_deref(), Some("bus down"));
        assert_eq!(failed.next_attempt_at, format_ts(ts(30)));

        assert!(store
            .claim_due_outbox(ts(10), 10)
            .expect("claim before retry")
            .is_empty());
        let retried = store.claim_due_outbox(ts(31), 10).expect("claim retry");
        assert_eq!(retried.len(), 1);
        assert_eq!(retried[0].attempts, 1);

        assert!(store.mark_outbox_acked("evt-1", ts(32)).expect("ack"));
        let acked = store
            .get_outbox("evt-1")
            .expect("get acked")
            .expect("row exists");
        assert_eq!(acked.state, "acked");

        let stats = store.outbox_stats(ts(33)).expect("stats");
        assert_eq!(stats.acked, 1);
        assert_eq!(stats.due, 0);
        assert!(!store
            .mark_outbox_acked("missing", ts(33))
            .expect("ack missing"));
    }

    #[test]
    fn receipts_are_idempotent() {
        let temp = TempDb::new("receipts");
        let store = temp.store();

        assert!(store
            .insert_receipt("evt-1", "src", 7, ts(1))
            .expect("insert receipt"));
        assert!(!store
            .insert_receipt("evt-1", "src", 99, ts(2))
            .expect("duplicate receipt"));

        let receipt = store
            .get_receipt("evt-1")
            .expect("get receipt")
            .expect("receipt exists");
        assert_eq!(receipt.timeline_seq, 7, "duplicate must not overwrite");
        assert_eq!(store.receipt_count().expect("count"), 1);
        assert!(store.get_receipt("missing").expect("get missing").is_none());
    }

    #[test]
    fn xavier_delivery_transitions() {
        let temp = TempDb::new("xavier");
        let store = temp.store();

        assert!(store
            .enqueue_xavier_delivery("evt-1", "src", ts(0), ts(0))
            .expect("enqueue xavier"));
        assert!(!store
            .enqueue_xavier_delivery("evt-1", "src", ts(0), ts(0))
            .expect("duplicate xavier"));
        assert!(store
            .enqueue_xavier_delivery("evt-2", "src", ts(0), ts(0))
            .expect("enqueue second"));

        let claimed = store
            .claim_due_xavier_deliveries(ts(1), 10)
            .expect("claim xavier");
        assert_eq!(claimed.len(), 2);

        assert!(store
            .mark_xavier_sent("evt-1", "remote-1", Some("accepted"), ts(2))
            .expect("mark sent"));
        let sent = store
            .get_xavier_delivery("evt-1")
            .expect("get sent")
            .expect("row exists");
        assert_eq!(sent.state, "sent");
        assert_eq!(sent.remote_id.as_deref(), Some("remote-1"));
        assert_eq!(sent.remote_status.as_deref(), Some("accepted"));

        assert!(store
            .mark_xavier_verified("evt-1", ts(3))
            .expect("mark verified"));
        let verified = store
            .get_xavier_delivery("evt-1")
            .expect("get verified")
            .expect("row exists");
        assert_eq!(verified.state, "verified");
        assert_eq!(verified.verified_at, Some(format_ts(ts(3))));

        assert!(store
            .mark_xavier_retry("evt-2", ts(40), "timeout", ts(4))
            .expect("mark retry"));
        let retried = store
            .get_xavier_delivery("evt-2")
            .expect("get retried")
            .expect("row exists");
        assert_eq!(retried.state, "retry");
        assert_eq!(retried.attempts, 1);
        assert_eq!(retried.last_error.as_deref(), Some("timeout"));

        let pending = store
            .list_pending_xavier_deliveries(10)
            .expect("list pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].event_id, "evt-2");

        let stats = store.xavier_delivery_stats(ts(5)).expect("stats");
        assert_eq!(stats.verified, 1);
        assert_eq!(stats.retry, 1);
        assert_eq!(stats.due, 0);

        assert!(
            store
                .claim_due_xavier_deliveries(ts(41), 10)
                .expect("claim retry")
                .len()
                == 1
        );
    }

    #[test]
    fn prune_respects_retention() {
        let temp = TempDb::new("prune");
        let store = temp.store();

        store
            .mark_seen_if_new("src", "old", ts(0))
            .expect("old seen");
        store
            .mark_seen_if_new("src", "new", ts(100))
            .expect("new seen");
        store
            .insert_receipt("old-evt", "src", 1, ts(0))
            .expect("old receipt");
        store
            .insert_receipt("new-evt", "src", 2, ts(100))
            .expect("new receipt");
        store
            .enqueue_outbox("old-out", "src", "t", "{}", ts(0), ts(0))
            .expect("old outbox");
        store
            .mark_outbox_acked("old-out", ts(0))
            .expect("ack old outbox");
        store
            .enqueue_outbox("new-out", "src", "t", "{}", ts(100), ts(100))
            .expect("new outbox");
        store
            .enqueue_xavier_delivery("old-xav", "src", ts(0), ts(0))
            .expect("old xavier");
        store
            .mark_xavier_sent("old-xav", "remote", None, ts(0))
            .expect("send old xavier");
        store
            .enqueue_xavier_delivery("new-xav", "src", ts(100), ts(100))
            .expect("new xavier");

        let report = store.prune_shadow_history(ts(50)).expect("prune");
        assert_eq!(report.seen, 1);
        assert_eq!(report.receipts, 1);
        assert_eq!(report.outbox, 1);
        assert_eq!(report.xavier_deliveries, 1);

        assert!(store.is_seen("src", "new").expect("new seen kept"));
        assert!(!store.is_seen("src", "old").expect("old seen pruned"));
        assert!(store.get_receipt("new-evt").expect("new receipt").is_some());
        assert!(store.get_receipt("old-evt").expect("old receipt").is_none());
        assert!(store.get_outbox("new-out").expect("new outbox").is_some());
        assert!(store.get_outbox("old-out").expect("old outbox").is_none());
        assert!(store
            .get_xavier_delivery("new-xav")
            .expect("new xavier")
            .is_some());
        assert!(store
            .get_xavier_delivery("old-xav")
            .expect("old xavier")
            .is_none());

        // In-flight rows are never pruned, even if old.
        store
            .enqueue_outbox("pending-old", "src", "t", "{}", ts(0), ts(0))
            .expect("pending outbox");
        let report = store.prune_shadow_history(ts(1000)).expect("prune again");
        assert_eq!(report.outbox, 0);
        assert!(store
            .get_outbox("pending-old")
            .expect("pending kept")
            .is_some());
    }

    #[test]
    fn oversized_or_invalid_payloads_are_rejected() {
        let temp = TempDb::new("validation");
        let store = temp.store();

        let oversized = format!("\"{}\"", "x".repeat(SHADOW_MAX_PAYLOAD_BYTES));
        assert!(store
            .put_aggregate("src", "s1", ts(0), "kind", &oversized, ts(0))
            .is_err());
        assert!(store
            .enqueue_outbox("evt", "src", "type", "not-json", ts(0), ts(0))
            .is_err());
        assert!(store
            .upsert_source("", "1.0", None, None, None, None)
            .is_err());
        assert!(store.mark_seen_if_new("src", "", ts(0)).is_err());

        // Rejected writes must not leave rows behind.
        assert_eq!(store.seen_count().expect("seen count"), 0);
        assert_eq!(store.list_outbox(None, 10).expect("outbox").len(), 0);
        assert_eq!(
            store.list_aggregates("src", 10).expect("aggregates").len(),
            0
        );
    }

    #[test]
    fn get_xavier_delivery_states_handles_empty_missing_duplicates_and_chunks() {
        use std::sync::atomic::Ordering;

        let temp = TempDb::new("xavier_batch_states");
        let store = temp.store();

        // Empty slice returns empty map without locking StateDb.
        let locks_before = store.db.metrics().conn_lock_count.load(Ordering::Relaxed);
        let empty = store
            .get_xavier_delivery_states(&[])
            .expect("empty batch query");
        assert!(empty.is_empty());
        assert_eq!(
            store.db.metrics().conn_lock_count.load(Ordering::Relaxed),
            locks_before,
            "empty input should not acquire DB lock"
        );

        // Seed deliveries across all states.
        store
            .enqueue_xavier_delivery("evt-pending", "src", ts(0), ts(0))
            .expect("enqueue pending");
        store
            .enqueue_xavier_delivery("evt-claimed", "src", ts(0), ts(0))
            .expect("enqueue claimed");
        store
            .enqueue_xavier_delivery("evt-retry", "src", ts(0), ts(0))
            .expect("enqueue retry");
        store
            .enqueue_xavier_delivery("evt-sent", "src", ts(0), ts(0))
            .expect("enqueue sent");
        store
            .enqueue_xavier_delivery("evt-verified", "src", ts(0), ts(0))
            .expect("enqueue verified");

        store
            .claim_due_xavier_deliveries(ts(1), 5)
            .expect("claim all");
        // Re-enqueue a fresh pending row after claiming the first batch.
        store
            .enqueue_xavier_delivery("evt-pending-2", "src", ts(2), ts(2))
            .expect("enqueue pending 2");
        store
            .mark_xavier_retry("evt-retry", ts(30), "err", ts(2))
            .expect("mark retry");
        store
            .mark_xavier_sent("evt-sent", "rem-1", Some("ok"), ts(2))
            .expect("mark sent");
        store
            .mark_xavier_sent("evt-verified", "rem-2", Some("ok"), ts(2))
            .expect("mark sent for verified");
        store
            .mark_xavier_verified("evt-verified", ts(3))
            .expect("mark verified");

        // Missing IDs and duplicate IDs.
        let query_ids = vec![
            "evt-pending-2".to_string(),
            "evt-claimed".to_string(),
            "evt-retry".to_string(),
            "evt-sent".to_string(),
            "evt-verified".to_string(),
            "evt-verified".to_string(), // duplicate
            "evt-missing-1".to_string(),
            "evt-missing-2".to_string(),
        ];
        let states = store
            .get_xavier_delivery_states(&query_ids)
            .expect("mixed batch query");
        assert_eq!(states.len(), 5);
        assert_eq!(
            states.get("evt-pending-2").map(String::as_str),
            Some("pending")
        );
        assert_eq!(
            states.get("evt-claimed").map(String::as_str),
            Some("claimed")
        );
        assert_eq!(states.get("evt-retry").map(String::as_str), Some("retry"));
        assert_eq!(states.get("evt-sent").map(String::as_str), Some("sent"));
        assert_eq!(
            states.get("evt-verified").map(String::as_str),
            Some("verified")
        );
        assert!(!states.contains_key("evt-missing-1"));
        assert!(!states.contains_key("evt-missing-2"));

        // Inputs larger than 500 IDs (1,150 IDs -> 3 chunks of 500, 500, 150).
        let total_ids = 1_150usize;
        let mut large_ids = Vec::with_capacity(total_ids);
        for i in 0..total_ids {
            let id = format!("evt-bulk-{i:04}");
            if i % 3 != 0 {
                store
                    .enqueue_xavier_delivery(&id, "src", ts(10), ts(10))
                    .expect("enqueue bulk");
                if i % 3 == 2 {
                    store
                        .mark_xavier_sent(&id, &format!("rem-{i}"), Some("ok"), ts(11))
                        .expect("mark bulk sent");
                    store
                        .mark_xavier_verified(&id, ts(12))
                        .expect("mark bulk verified");
                }
            }
            large_ids.push(id);
        }

        let locks_before = store.db.metrics().conn_lock_count.load(Ordering::Relaxed);
        let bulk_states = store
            .get_xavier_delivery_states(&large_ids)
            .expect("large batch query");
        let locks_used = store.db.metrics().conn_lock_count.load(Ordering::Relaxed) - locks_before;
        assert_eq!(locks_used, 3, "1,150 IDs should require exactly 3 chunks");

        let mut expected_present = 0usize;
        for (i, id) in large_ids.iter().enumerate() {
            match i % 3 {
                0 => assert!(!bulk_states.contains_key(id), "missing id {id}"),
                1 => {
                    expected_present += 1;
                    assert_eq!(bulk_states.get(id).map(String::as_str), Some("pending"));
                },
                _ => {
                    expected_present += 1;
                    assert_eq!(bulk_states.get(id).map(String::as_str), Some("verified"));
                },
            }
        }
        assert_eq!(bulk_states.len(), expected_present);
    }

    #[test]
    fn get_receipts_batch_empty_and_chunked_across_limit() {
        use std::sync::atomic::Ordering;

        let temp = TempDb::new("receipts_batch_chunked");
        let store = temp.store();

        // Empty input returns empty map with no DB error.
        assert!(store
            .get_receipts_batch(&[])
            .expect("empty lookup")
            .is_empty());

        // Insert 1,150 receipts in one batched write (spans 3 lookup chunks of 500).
        let total = 1_150usize;
        let ids: Vec<String> = (0..total).map(|i| format!("chunk-evt-{i}")).collect();
        let entries: Vec<BatchReceiptEntry<'_>> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| BatchReceiptEntry {
                event_id: id.as_str(),
                source: "claude-code",
                timeline_seq: (i as i64) + 10,
            })
            .collect();

        let writes_before = store.db().metrics().write_count.load(Ordering::SeqCst);
        let outcomes = store
            .record_receipts_and_enqueue_xavier_batch(&entries, ts(100))
            .expect("batch write");
        let writes_after = store.db().metrics().write_count.load(Ordering::SeqCst);

        assert_eq!(writes_after - writes_before, 1);
        assert_eq!(outcomes.len(), total);
        assert!(outcomes
            .iter()
            .all(|o| *o == BatchReceiptWriteOutcome::Inserted));

        // Build lookup slice with all existing IDs, some duplicates, and missing IDs.
        let missing: Vec<String> = (0..100).map(|i| format!("missing-evt-{i}")).collect();
        let mut query_ids: Vec<&str> = Vec::with_capacity(total + 105);
        query_ids.extend(ids.iter().map(String::as_str));
        query_ids.extend(ids.iter().take(5).map(String::as_str));
        query_ids.extend(missing.iter().map(String::as_str));

        let found = store
            .get_receipts_batch(&query_ids)
            .expect("chunked receipt lookup");
        assert_eq!(found.len(), total);
        for (i, id) in ids.iter().enumerate() {
            let receipt = found.get(id).expect("receipt present");
            assert_eq!(receipt.timeline_seq, (i as i64) + 10);
            assert_eq!(receipt.source, "claude-code");
        }
        for id in &missing {
            assert!(!found.contains_key(id));
        }
    }

    #[test]
    fn record_receipts_and_enqueue_xavier_batch_empty_conflicts_and_validation() {
        use std::sync::atomic::Ordering;

        let temp = TempDb::new("receipts_batch_conflicts");
        let store = temp.store();

        // Empty batch does not open a write transaction.
        let writes_before = store.db().metrics().write_count.load(Ordering::SeqCst);
        let empty = store
            .record_receipts_and_enqueue_xavier_batch(&[], ts(10))
            .expect("empty batch write");
        let writes_after = store.db().metrics().write_count.load(Ordering::SeqCst);
        assert!(empty.is_empty());
        assert_eq!(writes_after - writes_before, 0);

        // Pre-insert one receipt without a Xavier delivery row.
        assert!(store
            .insert_receipt("evt-existing", "opencode", 42, ts(5))
            .expect("seed receipt"));

        let entries = vec![
            BatchReceiptEntry {
                event_id: "evt-new-1",
                source: "claude-code",
                timeline_seq: 100,
            },
            BatchReceiptEntry {
                event_id: "evt-existing",
                source: "claude-code",
                timeline_seq: 101,
            },
            BatchReceiptEntry {
                event_id: "evt-new-2",
                source: "opencode",
                timeline_seq: 102,
            },
            BatchReceiptEntry {
                event_id: "evt-new-1",
                source: "claude-code",
                timeline_seq: 103,
            },
        ];

        let writes_before = store.db().metrics().write_count.load(Ordering::SeqCst);
        let outcomes = store
            .record_receipts_and_enqueue_xavier_batch(&entries, ts(20))
            .expect("batch write with conflicts");
        let writes_after = store.db().metrics().write_count.load(Ordering::SeqCst);

        assert_eq!(writes_after - writes_before, 1);
        assert_eq!(outcomes.len(), 4);
        assert_eq!(outcomes[0], BatchReceiptWriteOutcome::Inserted);
        match &outcomes[1] {
            BatchReceiptWriteOutcome::AlreadyExists(Some(existing)) => {
                assert_eq!(existing.event_id, "evt-existing");
                assert_eq!(existing.timeline_seq, 42);
            },
            other => panic!("expected AlreadyExists(Some(42)), got {other:?}"),
        }
        assert_eq!(outcomes[2], BatchReceiptWriteOutcome::Inserted);
        match &outcomes[3] {
            BatchReceiptWriteOutcome::AlreadyExists(Some(existing)) => {
                assert_eq!(existing.event_id, "evt-new-1");
                assert_eq!(existing.timeline_seq, 100);
            },
            other => panic!("expected AlreadyExists(Some(100)), got {other:?}"),
        }

        // Only newly inserted receipts enqueue pending Xavier deliveries.
        let d1 = store
            .get_xavier_delivery("evt-new-1")
            .expect("d1")
            .expect("evt-new-1 delivery");
        assert_eq!(d1.state, "pending");
        assert_eq!(d1.source, "claude-code");
        let d2 = store
            .get_xavier_delivery("evt-new-2")
            .expect("d2")
            .expect("evt-new-2 delivery");
        assert_eq!(d2.state, "pending");
        assert_eq!(d2.source, "opencode");
        assert!(store
            .get_xavier_delivery("evt-existing")
            .expect("existing delivery")
            .is_none());

        // Validation rejects empty event_id or source before touching DB.
        let writes_before = store.db().metrics().write_count.load(Ordering::SeqCst);
        assert!(store
            .record_receipts_and_enqueue_xavier_batch(
                &[BatchReceiptEntry {
                    event_id: "",
                    source: "claude-code",
                    timeline_seq: 1,
                }],
                ts(30)
            )
            .is_err());
        assert!(store
            .record_receipts_and_enqueue_xavier_batch(
                &[BatchReceiptEntry {
                    event_id: "evt-ok",
                    source: "  ",
                    timeline_seq: 1,
                }],
                ts(30)
            )
            .is_err());
        let writes_after = store.db().metrics().write_count.load(Ordering::SeqCst);
        assert_eq!(writes_after - writes_before, 0);
    }

    #[test]
    fn record_page_and_cursor_batch_persists_500_events_in_single_transaction() {
        use std::sync::atomic::Ordering;

        let temp = TempDb::new("page_batch_500");
        let store = temp.store();

        let count = 500usize;
        let ids: Vec<String> = (0..count).map(|i| format!("page-evt-{i:04}")).collect();
        let payloads: Vec<String> = (0..count)
            .map(|i| format!(r#"{{"agent":"shadow-opencode","event_type":"turn","seq":{i}}}"#))
            .collect();
        let batch_events: Vec<BatchPageEvent<'_>> = ids
            .iter()
            .zip(payloads.iter())
            .map(|(id, payload)| BatchPageEvent {
                event_id: id.as_str(),
                event_type: "turn",
                payload_json: payload.as_str(),
            })
            .collect();

        let writes_before = store.db().metrics().write_count.load(Ordering::SeqCst);
        let outcome = store
            .record_page_and_cursor_batch(
                "opencode",
                "opencode",
                "v1",
                r#"{"watermark":500}"#,
                &batch_events,
                ts(100),
            )
            .expect("batch persist 500 events");
        let writes_after = store.db().metrics().write_count.load(Ordering::SeqCst);

        assert_eq!(
            writes_after - writes_before,
            1,
            "persisting a 500-event page must execute exactly 1 SQLite write transaction"
        );
        assert_eq!(outcome.seen_inserted, count);
        assert_eq!(outcome.outbox_enqueued, count);
        assert_eq!(store.seen_count().expect("seen count"), count as i64);
        assert_eq!(
            store.outbox_stats(ts(100)).expect("stats").pending,
            count as i64
        );
        let cursor = store
            .get_cursor("opencode", "opencode", "v1")
            .expect("get cursor")
            .expect("cursor exists");
        assert_eq!(cursor.cursor_json, r#"{"watermark":500}"#);
        assert_eq!(cursor.updated_at, format_ts(ts(100)));

        // Re-running with duplicate events is idempotent and still updates cursor in 1 tx.
        let writes_before = store.db().metrics().write_count.load(Ordering::SeqCst);
        let dup_outcome = store
            .record_page_and_cursor_batch(
                "opencode",
                "opencode",
                "v1",
                r#"{"watermark":501}"#,
                &batch_events,
                ts(110),
            )
            .expect("idempotent re-persist");
        let writes_after = store.db().metrics().write_count.load(Ordering::SeqCst);

        assert_eq!(writes_after - writes_before, 1);
        assert_eq!(dup_outcome.seen_inserted, 0);
        assert_eq!(dup_outcome.outbox_enqueued, 0);
        assert_eq!(store.seen_count().expect("seen count"), count as i64);
        assert_eq!(
            store.outbox_stats(ts(110)).expect("stats").pending,
            count as i64
        );
        assert_eq!(
            store
                .get_cursor("opencode", "opencode", "v1")
                .expect("get updated cursor")
                .expect("cursor exists")
                .cursor_json,
            r#"{"watermark":501}"#
        );

        // Empty event slice still upserts the cursor in 1 transaction.
        let writes_before = store.db().metrics().write_count.load(Ordering::SeqCst);
        let empty_outcome = store
            .record_page_and_cursor_batch(
                "opencode",
                "opencode",
                "v1",
                r#"{"watermark":502}"#,
                &[],
                ts(120),
            )
            .expect("empty page cursor upsert");
        let writes_after = store.db().metrics().write_count.load(Ordering::SeqCst);
        assert_eq!(writes_after - writes_before, 1);
        assert_eq!(empty_outcome, BatchPageWriteOutcome::default());
        assert_eq!(
            store
                .get_cursor("opencode", "opencode", "v1")
                .expect("get empty-page cursor")
                .expect("cursor exists")
                .cursor_json,
            r#"{"watermark":502}"#
        );
    }

    #[test]
    fn batch_page_and_outbox_validation_fails_before_touching_sqlite() {
        use std::sync::atomic::Ordering;

        let temp = TempDb::new("batch_validation");
        let store = temp.store();

        let oversized_payload = format!("\"{}\"", "x".repeat(SHADOW_MAX_PAYLOAD_BYTES));
        let oversized_cursor = format!("{{\"data\":\"{}\"}}", "x".repeat(SHADOW_MAX_CURSOR_BYTES));

        let writes_before = store.db().metrics().write_count.load(Ordering::SeqCst);

        // Empty source / entity / partition.
        assert!(store
            .record_page_and_cursor_batch("", "opencode", "v1", "{}", &[], ts(1))
            .is_err());
        assert!(store
            .record_page_and_cursor_batch("opencode", "  ", "v1", "{}", &[], ts(1))
            .is_err());
        assert!(store
            .record_page_and_cursor_batch("opencode", "opencode", "", "{}", &[], ts(1))
            .is_err());

        // Invalid or oversized cursor JSON.
        assert!(store
            .record_page_and_cursor_batch("opencode", "opencode", "v1", "not-json", &[], ts(1))
            .is_err());
        assert!(store
            .record_page_and_cursor_batch(
                "opencode",
                "opencode",
                "v1",
                &oversized_cursor,
                &[],
                ts(1)
            )
            .is_err());

        // Valid first event followed by invalid second event: neither must be written.
        let bad_events_cases = [
            vec![
                BatchPageEvent {
                    event_id: "evt-ok",
                    event_type: "turn",
                    payload_json: r#"{"ok":true}"#,
                },
                BatchPageEvent {
                    event_id: "",
                    event_type: "turn",
                    payload_json: r#"{"ok":true}"#,
                },
            ],
            vec![
                BatchPageEvent {
                    event_id: "evt-ok",
                    event_type: "turn",
                    payload_json: r#"{"ok":true}"#,
                },
                BatchPageEvent {
                    event_id: "evt-2",
                    event_type: "  ",
                    payload_json: r#"{"ok":true}"#,
                },
            ],
            vec![
                BatchPageEvent {
                    event_id: "evt-ok",
                    event_type: "turn",
                    payload_json: r#"{"ok":true}"#,
                },
                BatchPageEvent {
                    event_id: "evt-2",
                    event_type: "turn",
                    payload_json: "not-json",
                },
            ],
            vec![
                BatchPageEvent {
                    event_id: "evt-ok",
                    event_type: "turn",
                    payload_json: r#"{"ok":true}"#,
                },
                BatchPageEvent {
                    event_id: "evt-2",
                    event_type: "turn",
                    payload_json: &oversized_payload,
                },
            ],
        ];
        for events in &bad_events_cases {
            assert!(store
                .record_page_and_cursor_batch("opencode", "opencode", "v1", "{}", events, ts(1))
                .is_err());
        }

        // Empty outbox outcome batch opens 0 transactions.
        let empty = store
            .apply_outbox_outcomes_batch(&[])
            .expect("empty outbox outcomes");
        assert_eq!(empty, BatchOutboxUpdateOutcome::default());

        // Empty event_id in outbox outcome fails before touching SQLite.
        assert!(store
            .apply_outbox_outcomes_batch(&[BatchOutboxOutcome::Acked {
                event_id: "",
                now: ts(2),
            }])
            .is_err());
        assert!(store
            .apply_outbox_outcomes_batch(&[BatchOutboxOutcome::Failed {
                event_id: "  ",
                next_attempt_at: ts(300),
                error: "boom",
            }])
            .is_err());

        let writes_after = store.db().metrics().write_count.load(Ordering::SeqCst);
        assert_eq!(
            writes_after - writes_before,
            0,
            "validation failures and empty outcome batches must not open write transactions"
        );
        assert_eq!(store.seen_count().expect("seen count"), 0);
        assert_eq!(store.list_outbox(None, 10).expect("outbox").len(), 0);
        assert!(store
            .get_cursor("opencode", "opencode", "v1")
            .expect("cursor")
            .is_none());
    }

    #[test]
    fn apply_outbox_outcomes_batch_updates_32_mixed_items_in_single_transaction() {
        use std::sync::atomic::Ordering;

        let temp = TempDb::new("outbox_batch_32");
        let store = temp.store();

        let count = 32usize;
        let ids: Vec<String> = (0..count).map(|i| format!("outbox-evt-{i:02}")).collect();
        let events: Vec<BatchPageEvent<'_>> = ids
            .iter()
            .map(|id| BatchPageEvent {
                event_id: id.as_str(),
                event_type: "turn",
                payload_json: r#"{"ok":true}"#,
            })
            .collect();
        store
            .record_page_and_cursor_batch("opencode", "opencode", "v1", "{}", &events, ts(10))
            .expect("seed 32 outbox items");

        let claimed = store.claim_due_outbox(ts(11), 32).expect("claim 32");
        assert_eq!(claimed.len(), count);

        // Build 20 acked + 12 failed + 1 missing event_id.
        let mut outcomes = Vec::with_capacity(count + 1);
        for (i, id) in ids.iter().enumerate() {
            if i % 3 == 0 {
                outcomes.push(BatchOutboxOutcome::Failed {
                    event_id: id.as_str(),
                    next_attempt_at: ts(315 + i as i64),
                    error: "bus receipt rejected event",
                });
            } else {
                outcomes.push(BatchOutboxOutcome::Acked {
                    event_id: id.as_str(),
                    now: ts(15),
                });
            }
        }
        outcomes.push(BatchOutboxOutcome::Acked {
            event_id: "nonexistent-evt",
            now: ts(15),
        });

        let writes_before = store.db().metrics().write_count.load(Ordering::SeqCst);
        let summary = store
            .apply_outbox_outcomes_batch(&outcomes)
            .expect("apply 32 mixed outcomes");
        let writes_after = store.db().metrics().write_count.load(Ordering::SeqCst);

        assert_eq!(
            writes_after - writes_before,
            1,
            "applying 32 mixed outbox outcomes must execute exactly 1 SQLite write transaction"
        );
        let expected_failed = (0..count).filter(|i| i % 3 == 0).count();
        let expected_acked = count - expected_failed;
        assert_eq!(summary.acked_updated, expected_acked);
        assert_eq!(summary.failed_updated, expected_failed);

        for (i, id) in ids.iter().enumerate() {
            let row = store
                .get_outbox(id)
                .expect("get outbox")
                .expect("row exists");
            if i % 3 == 0 {
                assert_eq!(row.state, "retry");
                assert_eq!(row.attempts, 1);
                assert_eq!(row.next_attempt_at, format_ts(ts(315 + i as i64)));
                assert_eq!(
                    row.last_error.as_deref(),
                    Some("bus receipt rejected event")
                );
            } else {
                assert_eq!(row.state, "acked");
                assert_eq!(row.attempts, 0);
                assert_eq!(row.next_attempt_at, format_ts(ts(15)));
                assert!(row.last_error.is_none());
            }
        }
    }

    #[test]
    fn bench_batch_vs_single_row_shadow_writes() {
        use std::sync::atomic::Ordering;
        use std::time::Instant;

        let page_size = 500usize;
        let flush_size = 32usize;
        let ids: Vec<String> = (0..page_size)
            .map(|i| format!("bench-evt-{i:04}"))
            .collect();
        let payloads: Vec<String> = (0..page_size)
            .map(|i| {
                format!(
                    r#"{{"agent":"shadow-opencode","event_type":"message","session":"s1","seq":{i}}}"#
                )
            })
            .collect();

        // Baseline: single-row transactions (2N + 1 for page, M for flush).
        let single_db = TempDb::new("bench_single");
        let single_store = single_db.store();
        let single_page_writes_before = single_store
            .db()
            .metrics()
            .write_count
            .load(Ordering::SeqCst);
        let single_page_start = Instant::now();
        for (id, payload) in ids.iter().zip(payloads.iter()) {
            single_store
                .mark_seen_if_new("opencode", id, ts(1))
                .expect("single seen");
            single_store
                .enqueue_outbox(id, "opencode", "message", payload, ts(1), ts(1))
                .expect("single enqueue");
        }
        single_store
            .upsert_cursor("opencode", "opencode", "v1", r#"{"watermark":500}"#, ts(1))
            .expect("single cursor");
        let single_page_elapsed = single_page_start.elapsed();
        let single_page_writes = single_store
            .db()
            .metrics()
            .write_count
            .load(Ordering::SeqCst)
            - single_page_writes_before;

        let single_claimed = single_store
            .claim_due_outbox(ts(2), flush_size as i64)
            .expect("single claim");
        let single_flush_writes_before = single_store
            .db()
            .metrics()
            .write_count
            .load(Ordering::SeqCst);
        let single_flush_start = Instant::now();
        for (idx, item) in single_claimed.iter().enumerate() {
            if idx % 4 == 0 {
                single_store
                    .mark_outbox_failed(&item.event_id, ts(302), "bus receipt rejected event")
                    .expect("single fail");
            } else {
                single_store
                    .mark_outbox_acked(&item.event_id, ts(2))
                    .expect("single ack");
            }
        }
        let single_flush_elapsed = single_flush_start.elapsed();
        let single_flush_writes = single_store
            .db()
            .metrics()
            .write_count
            .load(Ordering::SeqCst)
            - single_flush_writes_before;

        // Batched: 1 transaction for page, 1 transaction for flush.
        let batch_db = TempDb::new("bench_batch");
        let batch_store = batch_db.store();
        let batch_events: Vec<BatchPageEvent<'_>> = ids
            .iter()
            .zip(payloads.iter())
            .map(|(id, payload)| BatchPageEvent {
                event_id: id.as_str(),
                event_type: "message",
                payload_json: payload.as_str(),
            })
            .collect();
        let batch_page_writes_before = batch_store
            .db()
            .metrics()
            .write_count
            .load(Ordering::SeqCst);
        let batch_page_start = Instant::now();
        batch_store
            .record_page_and_cursor_batch(
                "opencode",
                "opencode",
                "v1",
                r#"{"watermark":500}"#,
                &batch_events,
                ts(1),
            )
            .expect("batch page");
        let batch_page_elapsed = batch_page_start.elapsed();
        let batch_page_writes = batch_store
            .db()
            .metrics()
            .write_count
            .load(Ordering::SeqCst)
            - batch_page_writes_before;

        let batch_claimed = batch_store
            .claim_due_outbox(ts(2), flush_size as i64)
            .expect("batch claim");
        let batch_outcomes: Vec<BatchOutboxOutcome<'_>> = batch_claimed
            .iter()
            .enumerate()
            .map(|(idx, item)| {
                if idx % 4 == 0 {
                    BatchOutboxOutcome::Failed {
                        event_id: &item.event_id,
                        next_attempt_at: ts(302),
                        error: "bus receipt rejected event",
                    }
                } else {
                    BatchOutboxOutcome::Acked {
                        event_id: &item.event_id,
                        now: ts(2),
                    }
                }
            })
            .collect();
        let batch_flush_writes_before = batch_store
            .db()
            .metrics()
            .write_count
            .load(Ordering::SeqCst);
        let batch_flush_start = Instant::now();
        batch_store
            .apply_outbox_outcomes_batch(&batch_outcomes)
            .expect("batch flush");
        let batch_flush_elapsed = batch_flush_start.elapsed();
        let batch_flush_writes = batch_store
            .db()
            .metrics()
            .write_count
            .load(Ordering::SeqCst)
            - batch_flush_writes_before;

        eprintln!(
            "[bench] 500-event page: single={} writes ({:?}) vs batch={} writes ({:?})",
            single_page_writes, single_page_elapsed, batch_page_writes, batch_page_elapsed
        );
        eprintln!(
            "[bench] 32-item flush: single={} writes ({:?}) vs batch={} writes ({:?})",
            single_flush_writes, single_flush_elapsed, batch_flush_writes, batch_flush_elapsed
        );

        assert_eq!(single_page_writes, (2 * page_size + 1) as u64);
        assert_eq!(batch_page_writes, 1);
        assert_eq!(single_flush_writes, flush_size as u64);
        assert_eq!(batch_flush_writes, 1);
    }
}
