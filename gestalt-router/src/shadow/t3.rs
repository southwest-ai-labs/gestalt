//! T3 Code projection SQLite shadow source.
//!
//! Read-only, deterministic cursor polling over the T3 Code orchestration v2
//! projection tables (`orchestration_v2_projection_*`). Only explicit control
//! columns are selected; `title`, `search_text` and `payload_json` are never
//! selected by this module. OpenCode correlation uses a separate helper that
//! projects only `$.nativeThreadRef.nativeId` / `$.nativeThreadId` through
//! `json_extract` (see [`super::correlator`]).
//!
//! Message and turn-item rows are never emitted individually. They are
//! aggregated into per-thread logical activity windows (`session_activity`)
//! with counters only. Run lifecycle transitions are consolidated as
//! `run_started` / `run_finished` / `run_failed`.
//!
//! Authority per provider: OpenCode activity is already emitted by
//! [`super::opencode::OpenCodeSource`], so T3 activity from `provider = 'opencode'`
//! is excluded by default (`include_opencode = false`). It can be enabled with
//! [`T3Source::with_include_opencode`] for diagnostics while keeping the same
//! pseudonymized session alias via the correlator. Other providers (for
//! example `antigravity`) use T3 projections as the consolidated authority.
//!
//! All events are built through [`super::privacy::build_event`]: summaries are
//! template-only and redacted/truncated to 240 chars, metadata is bounded to
//! 2 KiB and the whole event to 4 KiB. Native ids are pseudonymized before
//! emission; raw ids and content never appear in summaries, metadata or bus
//! events. States remain conservative (`Running` / `Pending`), never
//! `Success` or `Crashed`, and no Gestalt `run_id` is invented.

use super::aggregate::{record_pending, window_start_ms, ActivityCounts};
use super::correlator::try_resolve_opencode_native_session_id;
use super::opencode::{KeyCursor, PollLimits};
use super::privacy::{
    build_event, pseudonymize_session_id, sanitize_model, truncate_chars, EventContext,
};
use super::sqlite_reader::{
    map_sqlite_error, validate_sqlite_path, ShadowSourceError, SqliteReader,
};
use super::{
    ShadowEvent, SqliteShadowConfig, SqliteSourceConfig, DEFAULT_PSEUDONYM_SALT_ENV,
    FALLBACK_PSEUDONYM_SALT,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

/// Cursor wire schema version.
pub const T3_CURSOR_SCHEMA_VERSION: u32 = 1;

const THREADS_TABLE: &str = "orchestration_v2_projection_threads";
const PROVIDER_THREADS_TABLE: &str = "orchestration_v2_projection_provider_threads";
const PROVIDER_SESSIONS_TABLE: &str = "orchestration_v2_projection_provider_sessions";
const RUNS_TABLE: &str = "orchestration_v2_projection_runs";
const RUN_ATTEMPTS_TABLE: &str = "orchestration_v2_projection_run_attempts";
const MESSAGES_TABLE: &str = "orchestration_v2_projection_messages";
const TURN_ITEMS_TABLE: &str = "orchestration_v2_projection_turn_items";
const METADATA_TABLE: &str = "orchestration_v2_projection_metadata";

const MAX_SEEN_ENTRIES: usize = 4096;
const SEED_ROW_LIMIT: usize = 10_000;
const SEED_CHUNK: usize = 1000;

const ACTIVE_RUN_STATUS_SQL: &str =
    "('running', 'queued', 'in_progress', 'pending', 'starting', 'streaming', 'waiting', 'requested')";

/// SQL expression converting a timestamp column to epoch milliseconds.
///
/// The real T3 projection schema stores timestamps as ISO-8601 UTC text with
/// millisecond precision (for example `2026-12-18T15:34:52.232Z`). Legacy
/// fixtures and older databases may use integer epoch milliseconds (or the
/// textual form of an integer). NULL, empty and malformed values yield NULL so
/// callers can treat them as absent without raising a SQLite type error.
fn ts_ms_opt_sql(col: &str) -> String {
    format!(
        "(CASE \
           WHEN {col} IS NULL THEN NULL \
           WHEN typeof({col}) = 'integer' THEN {col} \
           WHEN typeof({col}) = 'real' THEN CAST({col} AS INTEGER) \
           WHEN typeof({col}) = 'text' THEN \
             CASE \
               WHEN trim({col}) = '' THEN NULL \
               WHEN trim({col}) GLOB '[0-9]*' AND trim({col}) NOT GLOB '*[^0-9]*' \
                 THEN CAST(trim({col}) AS INTEGER) \
               ELSE CAST(round(unixepoch(trim({col}), 'subsec') * 1000.0) AS INTEGER) \
             END \
           ELSE NULL \
         END)"
    )
}

/// Non-null variant of [`ts_ms_opt_sql`]: NULL/empty/malformed become 0.
fn ts_ms_sql(col: &str) -> String {
    format!("COALESCE({}, 0)", ts_ms_opt_sql(col))
}

fn thread_columns() -> String {
    format!(
        "thread_id, default_provider, active_provider_thread_id, {}, {}, {}, {}",
        ts_ms_sql("created_at"),
        ts_ms_sql("updated_at"),
        ts_ms_opt_sql("archived_at"),
        ts_ms_opt_sql("deleted_at"),
    )
}

fn provider_thread_columns() -> String {
    format!(
        "provider_thread_id, thread_id, provider, status, {}",
        ts_ms_sql("updated_at"),
    )
}

fn provider_session_columns() -> String {
    format!(
        "provider_session_id, thread_id, provider, status, model, {}",
        ts_ms_sql("updated_at"),
    )
}

fn run_columns() -> String {
    format!(
        "run_id, thread_id, provider, provider_thread_id, status, {}, {}",
        ts_ms_sql("requested_at"),
        ts_ms_opt_sql("completed_at"),
    )
}

fn run_wm_sql() -> String {
    format!(
        "COALESCE({}, {}, 0)",
        ts_ms_opt_sql("completed_at"),
        ts_ms_opt_sql("requested_at"),
    )
}

fn message_select() -> String {
    format!(
        "SELECT m.message_id, m.thread_id, m.run_id, m.role, \
         CASE WHEN lower(CAST(COALESCE(m.streaming, 0) AS TEXT)) IN ('1', 'true', 't', 'yes') \
              THEN 1 ELSE 0 END, \
         {}, {}, \
         COALESCE(r.provider, t.default_provider, '') \
         FROM orchestration_v2_projection_messages m \
         LEFT JOIN orchestration_v2_projection_runs r ON r.run_id = m.run_id \
         LEFT JOIN orchestration_v2_projection_threads t ON t.thread_id = m.thread_id",
        ts_ms_sql("m.created_at"),
        ts_ms_sql("m.updated_at"),
    )
}

fn turn_item_select() -> String {
    format!(
        "SELECT ti.turn_item_id, ti.thread_id, ti.run_id, \
         COALESCE(ti.\"type\", ''), COALESCE(ti.status, ''), {}, \
         COALESCE(pt.provider, r.provider, t.default_provider, '') \
         FROM orchestration_v2_projection_turn_items ti \
         LEFT JOIN orchestration_v2_projection_provider_threads pt \
           ON pt.provider_thread_id = ti.provider_thread_id AND pt.thread_id = ti.thread_id \
         LEFT JOIN orchestration_v2_projection_runs r ON r.run_id = ti.run_id \
         LEFT JOIN orchestration_v2_projection_threads t ON t.thread_id = ti.thread_id",
        ts_ms_sql("ti.updated_at"),
    )
}

fn default_t3_cursor_schema() -> u32 {
    T3_CURSOR_SCHEMA_VERSION
}

/// In-progress active-only bootstrap state persisted across pages.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct T3BootstrapProgress {
    pub bootstrap_ms: i64,
    pub threads_after_id: String,
    pub threads_done: bool,
    pub runs_after_id: String,
    pub runs_done: bool,
}

/// Tracked state for one T3 thread (keyed by raw thread id inside the cursor).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct T3ThreadTrack {
    pub provider: String,
    pub model: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub archived: bool,
    pub deleted: bool,
    pub active_provider_thread_id: Option<String>,
}

/// Tracked lifecycle state for one T3 run (keyed by raw run id inside the cursor).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct T3RunTrack {
    pub thread_id: String,
    pub provider: String,
    pub status: String,
    pub requested_at: i64,
    pub completed_at: Option<i64>,
    pub provider_thread_id: Option<String>,
    pub started_emitted: bool,
    pub terminal_emitted: bool,
}

/// Tracked provider-thread projection row (no events emitted directly).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct T3ProviderThreadTrack {
    pub thread_id: String,
    pub provider: String,
    pub status: String,
    pub updated_at: i64,
}

/// Tracked provider-session projection row (model/status only).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct T3ProviderSessionTrack {
    pub thread_id: String,
    pub provider: String,
    pub status: String,
    pub model: String,
    pub updated_at: i64,
}

/// A message observed while still streaming; reconciled until finalized.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenMessage {
    pub thread_id: String,
    pub run_id: Option<String>,
    pub role: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// A non-terminal tool turn item tracked until it reaches a terminal status.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenTurnItem {
    pub thread_id: String,
    pub run_id: Option<String>,
    pub item_type: String,
    pub status: String,
    pub updated_at: i64,
}

/// Serializable, deterministic T3 polling cursor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct T3Cursor {
    #[serde(default = "default_t3_cursor_schema")]
    pub schema_version: u32,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub initialized: bool,
    #[serde(default)]
    pub bootstrap_ms: Option<i64>,
    #[serde(default)]
    pub bootstrap: Option<T3BootstrapProgress>,
    #[serde(default)]
    pub threads_scan: KeyCursor,
    #[serde(default)]
    pub provider_threads_scan: KeyCursor,
    #[serde(default)]
    pub provider_sessions_scan: KeyCursor,
    #[serde(default)]
    pub runs_scan: KeyCursor,
    #[serde(default)]
    pub messages_scan: KeyCursor,
    #[serde(default)]
    pub turn_items_scan: KeyCursor,
    #[serde(default)]
    pub reconcile_threads: Option<KeyCursor>,
    #[serde(default)]
    pub reconcile_runs: Option<KeyCursor>,
    #[serde(default)]
    pub reconcile_messages: Option<KeyCursor>,
    #[serde(default)]
    pub reconcile_turn_items: Option<KeyCursor>,
    #[serde(default)]
    pub threads: BTreeMap<String, T3ThreadTrack>,
    #[serde(default)]
    pub runs: BTreeMap<String, T3RunTrack>,
    #[serde(default)]
    pub provider_threads: BTreeMap<String, T3ProviderThreadTrack>,
    #[serde(default)]
    pub provider_sessions: BTreeMap<String, T3ProviderSessionTrack>,
    #[serde(default)]
    pub seen_messages: BTreeMap<String, i64>,
    #[serde(default)]
    pub open_messages: BTreeMap<String, OpenMessage>,
    #[serde(default)]
    pub seen_turn_items: BTreeMap<String, i64>,
    #[serde(default)]
    pub open_turn_items: BTreeMap<String, OpenTurnItem>,
    #[serde(default)]
    pub pending_activity: BTreeMap<String, BTreeMap<i64, ActivityCounts>>,
    #[serde(default)]
    pub activity_seq: u64,
    #[serde(default)]
    pub projection_versions: BTreeMap<String, i64>,
    #[serde(default)]
    pub metadata_sequence: Option<i64>,
}

impl Default for T3Cursor {
    fn default() -> Self {
        Self {
            schema_version: T3_CURSOR_SCHEMA_VERSION,
            generation: 0,
            initialized: false,
            bootstrap_ms: None,
            bootstrap: None,
            threads_scan: KeyCursor::default(),
            provider_threads_scan: KeyCursor::default(),
            provider_sessions_scan: KeyCursor::default(),
            runs_scan: KeyCursor::default(),
            messages_scan: KeyCursor::default(),
            turn_items_scan: KeyCursor::default(),
            reconcile_threads: None,
            reconcile_runs: None,
            reconcile_messages: None,
            reconcile_turn_items: None,
            threads: BTreeMap::new(),
            runs: BTreeMap::new(),
            provider_threads: BTreeMap::new(),
            provider_sessions: BTreeMap::new(),
            seen_messages: BTreeMap::new(),
            open_messages: BTreeMap::new(),
            seen_turn_items: BTreeMap::new(),
            open_turn_items: BTreeMap::new(),
            pending_activity: BTreeMap::new(),
            activity_seq: 0,
            projection_versions: BTreeMap::new(),
            metadata_sequence: None,
        }
    }
}

impl T3Cursor {
    /// Serializes the cursor to deterministic JSON.
    pub fn to_json(&self) -> Result<String, ShadowSourceError> {
        serde_json::to_string(self)
            .map_err(|e| ShadowSourceError::InvalidCursor(format!("cursor serialization: {e}")))
    }

    /// Parses a cursor from JSON, validating its schema version.
    pub fn from_json(raw: &str) -> Result<Self, ShadowSourceError> {
        let cursor: Self = serde_json::from_str(raw)
            .map_err(|e| ShadowSourceError::InvalidCursor(format!("cursor parse: {e}")))?;
        if cursor.schema_version != T3_CURSOR_SCHEMA_VERSION {
            return Err(ShadowSourceError::InvalidCursor(format!(
                "unsupported cursor schema version {}",
                cursor.schema_version
            )));
        }
        Ok(cursor)
    }
}

/// Result of one T3 poll call.
#[derive(Debug, Clone, PartialEq)]
pub struct T3PollPage {
    pub events: Vec<ShadowEvent>,
    pub cursor: T3Cursor,
    pub has_more: bool,
    pub rows_scanned: usize,
}

/// Validated T3 Code projection SQLite shadow source.
pub struct T3Source {
    reader: SqliteReader,
    source_name: String,
    provider: String,
    project: String,
    salt: Vec<u8>,
    active_within_secs: u64,
    overlap_secs: u64,
    max_rows_per_poll: usize,
    activity_window_secs: u64,
    include_opencode: bool,
}

#[derive(Debug, Clone)]
struct ThreadRow {
    thread_id: String,
    default_provider: Option<String>,
    active_provider_thread_id: Option<String>,
    created_at: i64,
    updated_at: i64,
    archived_at: Option<i64>,
    deleted_at: Option<i64>,
}

#[derive(Debug, Clone)]
struct ProviderThreadRow {
    provider_thread_id: String,
    thread_id: String,
    provider: Option<String>,
    status: Option<String>,
    updated_at: i64,
}

#[derive(Debug, Clone)]
struct ProviderSessionRow {
    provider_session_id: String,
    thread_id: String,
    provider: Option<String>,
    status: Option<String>,
    model: Option<String>,
    updated_at: i64,
}

#[derive(Debug, Clone)]
struct RunRow {
    run_id: String,
    thread_id: String,
    provider: Option<String>,
    provider_thread_id: Option<String>,
    status: Option<String>,
    requested_at: i64,
    completed_at: Option<i64>,
}

impl RunRow {
    fn wm_ms(&self) -> i64 {
        self.completed_at.unwrap_or(self.requested_at)
    }
}

#[derive(Debug, Clone)]
struct MessageRow {
    message_id: String,
    thread_id: String,
    run_id: Option<String>,
    role: String,
    streaming: bool,
    created_at: i64,
    updated_at: i64,
    provider: String,
}

#[derive(Debug, Clone)]
struct TurnItemRow {
    turn_item_id: String,
    thread_id: String,
    run_id: Option<String>,
    item_type: String,
    status: String,
    updated_at: i64,
    provider: String,
}

struct T3EventEnv {
    salt: Vec<u8>,
    source: String,
    project: String,
}

struct PollParams {
    active_within_secs: u64,
    overlap_secs: u64,
    activity_window_secs: u64,
    include_opencode: bool,
}

#[derive(Debug, Clone)]
struct ProjectionMetadata {
    versions: BTreeMap<String, i64>,
    max_sequence: Option<i64>,
}

impl T3Source {
    /// Validates the configured path, opens a read-only connection, and
    /// validates the T3 projection schema.
    pub fn new(
        source: &SqliteSourceConfig,
        config: &SqliteShadowConfig,
    ) -> Result<Self, ShadowSourceError> {
        let path = validate_sqlite_path(&source.path)?;
        let mut reader = SqliteReader::open_unvalidated(&path, config.busy_timeout_ms)?;
        reader.with_read_tx(|tx| validate_t3_schema(tx))?;

        let env_name = {
            let trimmed = config.privacy.pseudonym_salt_env.trim();
            if trimmed.is_empty() {
                DEFAULT_PSEUDONYM_SALT_ENV
            } else {
                trimmed
            }
        };
        let salt_text = std::env::var(env_name)
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| FALLBACK_PSEUDONYM_SALT.to_string());

        let source_name = if source.name.trim().is_empty() {
            "t3".to_string()
        } else {
            source.name.trim().to_string()
        };
        let project = source_name.clone();

        Ok(Self {
            reader,
            source_name,
            provider: "t3".to_string(),
            project,
            salt: salt_text.into_bytes(),
            active_within_secs: config.active_within_secs,
            overlap_secs: config.overlap_secs,
            max_rows_per_poll: config.max_rows_per_poll.max(1),
            activity_window_secs: config.delivery.activity_window_secs.max(1),
            include_opencode: false,
        })
    }

    /// Overrides the HMAC salt used for pseudonymization (mainly for tests).
    pub fn with_pseudonym_salt(mut self, salt: impl AsRef<[u8]>) -> Self {
        self.salt = salt.as_ref().to_vec();
        self
    }

    /// Overrides the logical project/namespace attached to emitted events.
    pub fn with_project(mut self, project: impl Into<String>) -> Self {
        let p = project.into();
        if !p.trim().is_empty() {
            self.project = p;
        }
        self
    }

    /// Enables or disables T3 activity events for `provider = 'opencode'`.
    ///
    /// Defaults to `false` so T3 does not duplicate the native activity already
    /// emitted by [`super::opencode::OpenCodeSource`]. Correlation metadata
    /// (pseudonymized OpenCode session alias) is still only attached when
    /// events for that provider are actually emitted.
    pub fn with_include_opencode(mut self, include: bool) -> Self {
        self.include_opencode = include;
        self
    }

    /// Whether OpenCode provider activity events are currently enabled.
    pub fn include_opencode(&self) -> bool {
        self.include_opencode
    }

    /// Default poll limits derived from configuration.
    pub fn poll_limits(&self) -> PollLimits {
        PollLimits::new(self.max_rows_per_poll)
    }

    /// Underlying database path.
    pub fn path(&self) -> &Path {
        self.reader.path()
    }

    /// Source provider label (`"t3"`).
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// Executes one poll against the T3 projection database.
    pub fn poll(
        &mut self,
        cursor: &T3Cursor,
        limits: &PollLimits,
        now_ms: i64,
    ) -> Result<T3PollPage, ShadowSourceError> {
        if cursor.schema_version != T3_CURSOR_SCHEMA_VERSION {
            return Err(ShadowSourceError::InvalidCursor(format!(
                "unsupported cursor schema version {}",
                cursor.schema_version
            )));
        }

        let env = T3EventEnv {
            salt: self.salt.clone(),
            source: self.source_name.clone(),
            project: self.project.clone(),
        };
        let params = PollParams {
            active_within_secs: self.active_within_secs,
            overlap_secs: self.overlap_secs,
            activity_window_secs: self.activity_window_secs,
            include_opencode: self.include_opencode,
        };

        self.reader
            .with_read_tx(|tx| poll_in_tx(tx, cursor, limits, now_ms, &env, &params))
    }
}

#[allow(clippy::too_many_arguments)]
fn poll_in_tx(
    tx: &Transaction<'_>,
    cursor: &T3Cursor,
    limits: &PollLimits,
    now_ms: i64,
    env: &T3EventEnv,
    params: &PollParams,
) -> Result<T3PollPage, ShadowSourceError> {
    let mut cur = cursor.clone();
    let mut events = Vec::new();
    let mut rows_scanned = 0usize;
    let budget = limits.max_rows.max(1);

    let meta = read_projection_metadata(tx)?;
    validate_projection_snapshot(&cur, &meta)?;
    if cur.projection_versions.is_empty() && !meta.versions.is_empty() {
        cur.projection_versions = meta.versions.clone();
    }
    if let Some(seq) = meta.max_sequence {
        cur.metadata_sequence = Some(cur.metadata_sequence.map_or(seq, |prev| prev.max(seq)));
    }

    if !cur.initialized {
        if cur.bootstrap.is_none() {
            start_bootstrap(tx, &mut cur, now_ms, params.overlap_secs)?;
        }
        let progress = match cur.bootstrap.clone() {
            Some(p) => p,
            None => {
                return Err(ShadowSourceError::InvalidCursor(
                    "bootstrap state lost".into(),
                ))
            },
        };
        let bootstrap_ms = progress.bootstrap_ms;
        let cutoff_ms = bootstrap_ms.saturating_sub(
            i64::try_from(params.active_within_secs.saturating_mul(1000)).unwrap_or(i64::MAX),
        );

        if !progress.threads_done {
            let rem = budget.saturating_sub(rows_scanned);
            let rows = query_active_threads(tx, &progress.threads_after_id, cutoff_ms, rem + 1)?;
            let more = rows.len() > rem;
            let take = rows.len().min(rem);
            let mut last_id = progress.threads_after_id.clone();
            for row in rows.iter().take(take) {
                rows_scanned += 1;
                last_id = row.thread_id.clone();
                apply_bootstrap_thread(tx, env, &mut cur, &mut events, row, params)?;
            }
            if more {
                if let Some(p) = cur.bootstrap.as_mut() {
                    p.threads_after_id = last_id;
                }
                return Ok(T3PollPage {
                    events,
                    cursor: cur,
                    has_more: true,
                    rows_scanned,
                });
            }
            if let Some(p) = cur.bootstrap.as_mut() {
                p.threads_done = true;
                if take > 0 {
                    p.threads_after_id = last_id;
                }
            }
        }

        let threads_done = cur
            .bootstrap
            .as_ref()
            .map(|p| p.threads_done)
            .unwrap_or(false);
        if threads_done {
            let runs_after = cur
                .bootstrap
                .as_ref()
                .map(|p| p.runs_after_id.clone())
                .unwrap_or_default();
            let rem = budget.saturating_sub(rows_scanned);
            let rows = query_active_runs(tx, &runs_after, cutoff_ms, rem + 1)?;
            let more = rows.len() > rem;
            let take = rows.len().min(rem);
            let mut last_id = runs_after;
            for row in rows.iter().take(take) {
                rows_scanned += 1;
                last_id = row.run_id.clone();
                apply_bootstrap_run(tx, env, &mut cur, &mut events, row, params)?;
            }
            if more {
                if let Some(p) = cur.bootstrap.as_mut() {
                    p.runs_after_id = last_id;
                }
                return Ok(T3PollPage {
                    events,
                    cursor: cur,
                    has_more: true,
                    rows_scanned,
                });
            }
            if let Some(p) = cur.bootstrap.as_mut() {
                p.runs_done = true;
                if take > 0 {
                    p.runs_after_id = last_id;
                }
            }
        }

        let all_done = cur
            .bootstrap
            .as_ref()
            .map(|p| p.threads_done && p.runs_done)
            .unwrap_or(false);
        if all_done {
            cur.initialized = true;
            cur.bootstrap = None;
        }
        return Ok(T3PollPage {
            events,
            cursor: cur,
            has_more: false,
            rows_scanned,
        });
    }

    let mut any_more = false;

    // 1) Threads forward scan.
    let rem = budget.saturating_sub(rows_scanned);
    if rem > 0 {
        let rows = query_threads_forward(tx, &cur.threads_scan, rem + 1)?;
        if rows.len() > rem {
            any_more = true;
        }
        let take = rows.len().min(rem);
        for row in rows.iter().take(take) {
            rows_scanned += 1;
            cur.threads_scan = KeyCursor {
                wm_ms: row.updated_at,
                last_id: row.thread_id.clone(),
            };
            process_thread_row(tx, env, &mut cur, &mut events, row, params.include_opencode)?;
        }
    } else if !any_more && exists_thread_after(tx, &cur.threads_scan)? {
        any_more = true;
    }

    // 2) Provider threads forward scan (tracked only, no direct events).
    let rem = budget.saturating_sub(rows_scanned);
    if rem > 0 {
        let rows = query_provider_threads_forward(tx, &cur.provider_threads_scan, rem + 1)?;
        if rows.len() > rem {
            any_more = true;
        }
        let take = rows.len().min(rem);
        for row in rows.iter().take(take) {
            rows_scanned += 1;
            cur.provider_threads_scan = KeyCursor {
                wm_ms: row.updated_at,
                last_id: row.provider_thread_id.clone(),
            };
            apply_provider_thread_row(&mut cur, row);
        }
    } else if !any_more && exists_provider_thread_after(tx, &cur.provider_threads_scan)? {
        any_more = true;
    }

    // 3) Provider sessions forward scan (model/status tracking).
    let rem = budget.saturating_sub(rows_scanned);
    if rem > 0 {
        let rows = query_provider_sessions_forward(tx, &cur.provider_sessions_scan, rem + 1)?;
        if rows.len() > rem {
            any_more = true;
        }
        let take = rows.len().min(rem);
        for row in rows.iter().take(take) {
            rows_scanned += 1;
            cur.provider_sessions_scan = KeyCursor {
                wm_ms: row.updated_at,
                last_id: row.provider_session_id.clone(),
            };
            apply_provider_session_row(&mut cur, row);
        }
    } else if !any_more && exists_provider_session_after(tx, &cur.provider_sessions_scan)? {
        any_more = true;
    }

    // 4) Runs forward scan.
    let rem = budget.saturating_sub(rows_scanned);
    if rem > 0 {
        let rows = query_runs_forward(tx, &cur.runs_scan, rem + 1)?;
        if rows.len() > rem {
            any_more = true;
        }
        let take = rows.len().min(rem);
        for row in rows.iter().take(take) {
            rows_scanned += 1;
            cur.runs_scan = KeyCursor {
                wm_ms: row.wm_ms(),
                last_id: row.run_id.clone(),
            };
            process_run_row(tx, env, &mut cur, &mut events, row, params.include_opencode)?;
        }
    } else if !any_more && exists_run_after(tx, &cur.runs_scan)? {
        any_more = true;
    }

    // 5) Messages forward scan (aggregated counters only).
    let rem = budget.saturating_sub(rows_scanned);
    if rem > 0 {
        let rows = query_messages_forward(tx, &cur.messages_scan, rem + 1)?;
        if rows.len() > rem {
            any_more = true;
        }
        let take = rows.len().min(rem);
        for row in rows.iter().take(take) {
            rows_scanned += 1;
            cur.messages_scan = KeyCursor {
                wm_ms: row.updated_at,
                last_id: row.message_id.clone(),
            };
            process_message_row(
                tx,
                &mut cur,
                row,
                params.activity_window_secs,
                params.include_opencode,
            )?;
        }
    } else if !any_more && exists_message_after(tx, &cur.messages_scan)? {
        any_more = true;
    }

    // 6) Turn items forward scan (tool counters only).
    let rem = budget.saturating_sub(rows_scanned);
    if rem > 0 {
        let rows = query_turn_items_forward(tx, &cur.turn_items_scan, rem + 1)?;
        if rows.len() > rem {
            any_more = true;
        }
        let take = rows.len().min(rem);
        for row in rows.iter().take(take) {
            rows_scanned += 1;
            cur.turn_items_scan = KeyCursor {
                wm_ms: row.updated_at,
                last_id: row.turn_item_id.clone(),
            };
            process_turn_item_row(
                tx,
                &mut cur,
                row,
                params.activity_window_secs,
                params.include_opencode,
            )?;
        }
    } else if !any_more && exists_turn_item_after(tx, &cur.turn_items_scan)? {
        any_more = true;
    }

    // 7) Open run reconciliation by primary key.
    let rem = budget.saturating_sub(rows_scanned);
    if rem > 0 && !cur.runs.is_empty() {
        let keys: Vec<String> = cur
            .runs
            .iter()
            .filter(|(_, track)| track.status == "active")
            .map(|(id, _)| id.clone())
            .take(rem)
            .collect();
        for run_id in keys {
            rows_scanned += 1;
            match query_run_by_id(tx, &run_id)? {
                Some(row) => process_run_row(
                    tx,
                    env,
                    &mut cur,
                    &mut events,
                    &row,
                    params.include_opencode,
                )?,
                None => {
                    cur.runs.remove(&run_id);
                },
            }
        }
    }

    // 8) Open streaming message reconciliation by primary key.
    let rem = budget.saturating_sub(rows_scanned);
    if rem > 0 && !cur.open_messages.is_empty() {
        let keys: Vec<String> = cur.open_messages.keys().take(rem).cloned().collect();
        for message_id in keys {
            rows_scanned += 1;
            match query_message_by_id(tx, &message_id)? {
                Some(row) => process_message_row(
                    tx,
                    &mut cur,
                    &row,
                    params.activity_window_secs,
                    params.include_opencode,
                )?,
                None => {
                    cur.open_messages.remove(&message_id);
                },
            }
        }
    }

    // 9) Open tool turn-item reconciliation by primary key.
    let rem = budget.saturating_sub(rows_scanned);
    if rem > 0 && !cur.open_turn_items.is_empty() {
        let keys: Vec<String> = cur.open_turn_items.keys().take(rem).cloned().collect();
        for turn_item_id in keys {
            rows_scanned += 1;
            match query_turn_item_by_id(tx, &turn_item_id)? {
                Some(row) => process_turn_item_row(
                    tx,
                    &mut cur,
                    &row,
                    params.activity_window_secs,
                    params.include_opencode,
                )?,
                None => {
                    cur.open_turn_items.remove(&turn_item_id);
                },
            }
        }
    }

    // 10) Bounded overlap reconciliation sweeps.
    let overlap_ms = i64::try_from(params.overlap_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
    if budget.saturating_sub(rows_scanned) > 0 {
        reconcile_threads(
            tx,
            env,
            &mut cur,
            &mut events,
            &mut rows_scanned,
            budget,
            overlap_ms,
            params.include_opencode,
        )?;
    }
    if budget.saturating_sub(rows_scanned) > 0 {
        reconcile_runs(
            tx,
            env,
            &mut cur,
            &mut events,
            &mut rows_scanned,
            budget,
            overlap_ms,
            params.include_opencode,
        )?;
    }
    if budget.saturating_sub(rows_scanned) > 0 {
        reconcile_messages(
            tx,
            &mut cur,
            &mut rows_scanned,
            budget,
            overlap_ms,
            params.activity_window_secs,
            params.include_opencode,
        )?;
    }
    if budget.saturating_sub(rows_scanned) > 0 {
        reconcile_turn_items(
            tx,
            &mut cur,
            &mut rows_scanned,
            budget,
            overlap_ms,
            params.activity_window_secs,
            params.include_opencode,
        )?;
    }

    let min_wm = cur
        .messages_scan
        .wm_ms
        .min(cur.turn_items_scan.wm_ms)
        .min(cur.runs_scan.wm_ms)
        .min(cur.threads_scan.wm_ms);
    let prune_before = min_wm.saturating_sub(overlap_ms.saturating_add(60_000));
    prune_seen(&mut cur.seen_messages, prune_before, MAX_SEEN_ENTRIES);
    prune_seen(&mut cur.seen_turn_items, prune_before, MAX_SEEN_ENTRIES);

    if !any_more {
        flush_activity(
            env,
            &mut cur,
            &mut events,
            params.activity_window_secs,
            params.include_opencode,
        )?;
    }

    Ok(T3PollPage {
        events,
        cursor: cur,
        has_more: any_more,
        rows_scanned,
    })
}

fn validate_projection_snapshot(
    cur: &T3Cursor,
    meta: &ProjectionMetadata,
) -> Result<(), ShadowSourceError> {
    if cur.projection_versions.is_empty() && cur.metadata_sequence.is_none() {
        return Ok(());
    }
    for (name, version) in &meta.versions {
        if let Some(prev) = cur.projection_versions.get(name) {
            if prev != version {
                return Err(ShadowSourceError::IncompatibleSchema(format!(
                    "projection {name} schema version changed from {prev} to {version}"
                )));
            }
        }
    }
    for name in cur.projection_versions.keys() {
        if !meta.versions.contains_key(name) {
            return Err(ShadowSourceError::IncompatibleSchema(format!(
                "projection {name} metadata row disappeared"
            )));
        }
    }
    if let (Some(prev), Some(current)) = (cur.metadata_sequence, meta.max_sequence) {
        if current < prev {
            return Err(ShadowSourceError::IncompatibleSchema(
                "projection metadata sequence regressed (rebuild detected)".to_string(),
            ));
        }
    }
    Ok(())
}

fn read_projection_metadata(tx: &Transaction<'_>) -> Result<ProjectionMetadata, ShadowSourceError> {
    let sql =
        format!("SELECT projection_name, schema_version, last_sequence FROM {METADATA_TABLE}");
    let mut stmt = tx.prepare(&sql).map_err(map_sqlite_error)?;
    let rows = stmt
        .query_map([], |row| {
            let name: String = row.get(0)?;
            let version: Option<i64> = row.get(1)?;
            let sequence: Option<i64> = row.get(2)?;
            Ok((name, version.unwrap_or(0), sequence))
        })
        .map_err(map_sqlite_error)?;
    let mut versions = BTreeMap::new();
    let mut max_sequence: Option<i64> = None;
    for row in rows {
        let (name, version, sequence) = row.map_err(map_sqlite_error)?;
        versions.insert(name, version);
        if let Some(seq) = sequence {
            max_sequence = Some(max_sequence.map_or(seq, |prev| prev.max(seq)));
        }
    }
    Ok(ProjectionMetadata {
        versions,
        max_sequence,
    })
}

fn start_bootstrap(
    tx: &Transaction<'_>,
    cur: &mut T3Cursor,
    now_ms: i64,
    overlap_secs: u64,
) -> Result<(), ShadowSourceError> {
    cur.generation = cur.generation.saturating_add(1).max(1);
    cur.bootstrap_ms = Some(now_ms);
    cur.bootstrap = Some(T3BootstrapProgress {
        bootstrap_ms: now_ms,
        threads_after_id: String::new(),
        threads_done: false,
        runs_after_id: String::new(),
        runs_done: false,
    });

    cur.threads_scan = latest_thread_cursor(tx)?;
    cur.provider_threads_scan = latest_provider_thread_cursor(tx)?;
    cur.provider_sessions_scan = latest_provider_session_cursor(tx)?;
    cur.runs_scan = latest_run_cursor(tx)?;
    cur.messages_scan = latest_message_cursor(tx)?;
    cur.turn_items_scan = latest_turn_item_cursor(tx)?;

    let overlap_ms = i64::try_from(overlap_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
    seed_overlap_rows(tx, cur, overlap_ms)?;
    Ok(())
}

fn seed_overlap_rows(
    tx: &Transaction<'_>,
    cur: &mut T3Cursor,
    overlap_ms: i64,
) -> Result<(), ShadowSourceError> {
    // Seed thread tracks in the overlap window so pre-existing threads do not
    // look new during reconciliation.
    let lower = cur.threads_scan.wm_ms.saturating_sub(overlap_ms);
    let upper = cur.threads_scan.wm_ms;
    let mut after: Option<KeyCursor> = None;
    loop {
        let rows = query_threads_in_range(tx, lower, upper, after.as_ref(), SEED_CHUNK)?;
        let fetched = rows.len();
        for row in &rows {
            let provider = sanitize_provider(row.default_provider.as_deref());
            cur.threads
                .entry(row.thread_id.clone())
                .or_insert_with(|| T3ThreadTrack {
                    provider,
                    model: "unknown".to_string(),
                    created_at: row.created_at,
                    updated_at: row.updated_at,
                    archived: timestamp_set(row.archived_at),
                    deleted: timestamp_set(row.deleted_at),
                    active_provider_thread_id: row.active_provider_thread_id.clone(),
                });
        }
        if fetched < SEED_CHUNK {
            break;
        }
        match rows.last() {
            Some(last) => {
                after = Some(KeyCursor {
                    wm_ms: last.updated_at,
                    last_id: last.thread_id.clone(),
                });
            },
            None => break,
        }
    }

    // Provider threads.
    let lower = cur.provider_threads_scan.wm_ms.saturating_sub(overlap_ms);
    let upper = cur.provider_threads_scan.wm_ms;
    let mut after: Option<KeyCursor> = None;
    loop {
        let rows = query_provider_threads_in_range(tx, lower, upper, after.as_ref(), SEED_CHUNK)?;
        let fetched = rows.len();
        for row in &rows {
            apply_provider_thread_row(cur, row);
        }
        if fetched < SEED_CHUNK {
            break;
        }
        match rows.last() {
            Some(last) => {
                after = Some(KeyCursor {
                    wm_ms: last.updated_at,
                    last_id: last.provider_thread_id.clone(),
                });
            },
            None => break,
        }
    }

    // Provider sessions (also fills thread models).
    let lower = cur.provider_sessions_scan.wm_ms.saturating_sub(overlap_ms);
    let upper = cur.provider_sessions_scan.wm_ms;
    let mut after: Option<KeyCursor> = None;
    loop {
        let rows = query_provider_sessions_in_range(tx, lower, upper, after.as_ref(), SEED_CHUNK)?;
        let fetched = rows.len();
        for row in &rows {
            apply_provider_session_row(cur, row);
        }
        if fetched < SEED_CHUNK {
            break;
        }
        match rows.last() {
            Some(last) => {
                after = Some(KeyCursor {
                    wm_ms: last.updated_at,
                    last_id: last.provider_session_id.clone(),
                });
            },
            None => break,
        }
    }

    // Runs.
    let lower = cur.runs_scan.wm_ms.saturating_sub(overlap_ms);
    let upper = cur.runs_scan.wm_ms;
    let mut after: Option<KeyCursor> = None;
    loop {
        let rows = query_runs_in_range(tx, lower, upper, after.as_ref(), SEED_CHUNK)?;
        let fetched = rows.len();
        for row in &rows {
            seed_run_track(cur, row, true);
        }
        if fetched < SEED_CHUNK {
            break;
        }
        match rows.last() {
            Some(last) => {
                after = Some(KeyCursor {
                    wm_ms: last.wm_ms(),
                    last_id: last.run_id.clone(),
                });
            },
            None => break,
        }
    }

    // Messages: pre-existing final messages are deduplicated; streaming ones
    // stay open to reconcile when they finish after bootstrap.
    let lower = cur.messages_scan.wm_ms.saturating_sub(overlap_ms);
    let upper = cur.messages_scan.wm_ms;
    let mut after: Option<KeyCursor> = None;
    loop {
        let rows = query_messages_in_range(tx, lower, upper, after.as_ref(), SEED_CHUNK)?;
        let fetched = rows.len();
        for row in &rows {
            if row.streaming {
                cur.open_messages
                    .entry(row.message_id.clone())
                    .or_insert_with(|| OpenMessage {
                        thread_id: row.thread_id.clone(),
                        run_id: row.run_id.clone(),
                        role: row.role.clone(),
                        created_at: row.created_at,
                        updated_at: row.updated_at,
                    });
            } else {
                cur.seen_messages
                    .insert(row.message_id.clone(), row.updated_at);
            }
        }
        if fetched < SEED_CHUNK {
            break;
        }
        match rows.last() {
            Some(last) => {
                after = Some(KeyCursor {
                    wm_ms: last.updated_at,
                    last_id: last.message_id.clone(),
                });
            },
            None => break,
        }
    }

    // Turn items: terminal tool items in the overlap are deduplicated;
    // non-terminal ones remain open for reconciliation.
    let lower = cur.turn_items_scan.wm_ms.saturating_sub(overlap_ms);
    let upper = cur.turn_items_scan.wm_ms;
    let mut after: Option<KeyCursor> = None;
    loop {
        let rows = query_turn_items_in_range(tx, lower, upper, after.as_ref(), SEED_CHUNK)?;
        let fetched = rows.len();
        for row in &rows {
            if !is_tool_type(&row.item_type) {
                continue;
            }
            match classify_tool_status(&row.status) {
                ToolStatus::Open => {
                    cur.open_turn_items
                        .insert(row.turn_item_id.clone(), open_turn_item_from_row(row));
                },
                ToolStatus::Terminal { .. } => {
                    cur.seen_turn_items
                        .insert(row.turn_item_id.clone(), row.updated_at);
                },
                ToolStatus::Unknown => {},
            }
        }
        if fetched < SEED_CHUNK {
            break;
        }
        match rows.last() {
            Some(last) => {
                after = Some(KeyCursor {
                    wm_ms: last.updated_at,
                    last_id: last.turn_item_id.clone(),
                });
            },
            None => break,
        }
    }

    // Also pick up long-lived streaming messages and open tool items outside
    // the overlap window (bounded).
    for row in query_open_streaming_messages(tx, SEED_ROW_LIMIT)? {
        cur.open_messages
            .entry(row.message_id.clone())
            .or_insert_with(|| OpenMessage {
                thread_id: row.thread_id.clone(),
                run_id: row.run_id.clone(),
                role: row.role.clone(),
                created_at: row.created_at,
                updated_at: row.updated_at,
            });
    }
    for row in query_open_tool_items(tx, SEED_ROW_LIMIT)? {
        if is_tool_type(&row.item_type) {
            cur.open_turn_items
                .entry(row.turn_item_id.clone())
                .or_insert_with(|| open_turn_item_from_row(&row));
        }
    }

    Ok(())
}

fn timestamp_set(value: Option<i64>) -> bool {
    matches!(value, Some(v) if v != 0)
}

fn seed_run_track(cur: &mut T3Cursor, row: &RunRow, seeded_without_start: bool) {
    let provider = seed_run_provider(cur, row);
    let status = canonical_run_status(row.status.as_deref());
    let terminal = is_terminal_run_status(status);
    cur.runs
        .entry(row.run_id.clone())
        .or_insert_with(|| T3RunTrack {
            thread_id: row.thread_id.clone(),
            provider,
            status: status.to_string(),
            requested_at: row.requested_at,
            completed_at: row.completed_at,
            provider_thread_id: row.provider_thread_id.clone(),
            started_emitted: seeded_without_start && status == "active",
            terminal_emitted: terminal,
        });
}

fn seed_run_provider(cur: &T3Cursor, row: &RunRow) -> String {
    if let Some(raw) = row.provider.as_deref().filter(|s| !s.trim().is_empty()) {
        sanitize_provider(Some(raw))
    } else if let Some(track) = cur.threads.get(&row.thread_id) {
        sanitize_provider(Some(&track.provider))
    } else {
        "t3".to_string()
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_bootstrap_thread(
    tx: &Connection,
    env: &T3EventEnv,
    cur: &mut T3Cursor,
    events: &mut Vec<ShadowEvent>,
    row: &ThreadRow,
    params: &PollParams,
) -> Result<(), ShadowSourceError> {
    let provider = sanitize_provider(row.default_provider.as_deref());
    let model = model_for_thread(tx, cur, &row.thread_id)?;
    let archived = timestamp_set(row.archived_at);
    let deleted = timestamp_set(row.deleted_at);
    cur.threads.insert(
        row.thread_id.clone(),
        T3ThreadTrack {
            provider: provider.clone(),
            model: model.clone(),
            created_at: row.created_at,
            updated_at: row.updated_at,
            archived,
            deleted,
            active_provider_thread_id: row.active_provider_thread_id.clone(),
        },
    );
    if provider_excluded(&provider, params.include_opencode) {
        return Ok(());
    }
    let alias = thread_alias(&env.salt, &row.thread_id);
    let logical_key = format!("bootstrap:thread:{}:{}", row.thread_id, row.updated_at);
    let ts_ms = non_negative_ts(row.updated_at).max(non_negative_ts(row.created_at));
    let summary = format!("session {alias} resumed (bootstrap) agent={provider} model={model}");
    let extra = correlation_extra(tx, env, &provider, row.active_provider_thread_id.as_deref())?;
    let ev = build_t3_event(
        env,
        cur,
        &row.thread_id,
        &provider,
        &model,
        "session_resumed",
        "Running",
        &logical_key,
        ts_ms,
        &summary,
        true,
        &extra,
    )?;
    events.push(ev);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_bootstrap_run(
    tx: &Connection,
    env: &T3EventEnv,
    cur: &mut T3Cursor,
    events: &mut Vec<ShadowEvent>,
    row: &RunRow,
    params: &PollParams,
) -> Result<(), ShadowSourceError> {
    let provider = seed_run_provider(cur, row);
    let status = canonical_run_status(row.status.as_deref());
    let active = status == "active";
    let terminal = is_terminal_run_status(status);
    cur.runs.insert(
        row.run_id.clone(),
        T3RunTrack {
            thread_id: row.thread_id.clone(),
            provider: provider.clone(),
            status: status.to_string(),
            requested_at: row.requested_at,
            completed_at: row.completed_at,
            provider_thread_id: row.provider_thread_id.clone(),
            started_emitted: active,
            terminal_emitted: terminal,
        },
    );
    if !active || provider_excluded(&provider, params.include_opencode) {
        return Ok(());
    }
    let logical_key = format!("bootstrap:run:{}:{}", row.run_id, row.requested_at);
    let ts_ms = non_negative_ts(row.requested_at);
    emit_run_event(
        tx,
        env,
        cur,
        events,
        &row.thread_id,
        &row.run_id,
        &provider,
        row.provider_thread_id.as_deref(),
        "run_started",
        "Running",
        &logical_key,
        ts_ms,
        true,
        None,
    )
}

fn non_negative_ts(value: i64) -> i64 {
    if value > 0 {
        value
    } else {
        0
    }
}

fn process_thread_row(
    tx: &Connection,
    env: &T3EventEnv,
    cur: &mut T3Cursor,
    events: &mut Vec<ShadowEvent>,
    row: &ThreadRow,
    include_opencode: bool,
) -> Result<(), ShadowSourceError> {
    let provider = sanitize_provider(row.default_provider.as_deref());
    let archived = timestamp_set(row.archived_at);
    let deleted = timestamp_set(row.deleted_at);
    let existing = cur.threads.get(&row.thread_id).cloned();
    let model = match existing.as_ref() {
        Some(track) if track.model != "unknown" => track.model.clone(),
        _ => model_for_thread(tx, cur, &row.thread_id)?,
    };

    match existing {
        None => {
            cur.threads.insert(
                row.thread_id.clone(),
                T3ThreadTrack {
                    provider: provider.clone(),
                    model: model.clone(),
                    created_at: row.created_at,
                    updated_at: row.updated_at,
                    archived,
                    deleted,
                    active_provider_thread_id: row.active_provider_thread_id.clone(),
                },
            );
            if archived || deleted {
                if !provider_excluded(&provider, include_opencode) {
                    let ts = row
                        .archived_at
                        .filter(|v| *v > 0)
                        .or(row.deleted_at.filter(|v| *v > 0))
                        .unwrap_or(row.updated_at);
                    let logical_key = format!(
                        "thread_archived:{}:{}:{}",
                        row.thread_id,
                        ts,
                        u8::from(deleted)
                    );
                    emit_thread_event(
                        tx,
                        env,
                        cur,
                        events,
                        &row.thread_id,
                        &provider,
                        &model,
                        row.active_provider_thread_id.as_deref(),
                        "session_archived",
                        "Pending",
                        &logical_key,
                        ts,
                        false,
                        deleted,
                    )?;
                }
            } else if !provider_excluded(&provider, include_opencode) {
                let logical_key = format!("thread_resumed:{}:{}", row.thread_id, row.updated_at);
                let ts = non_negative_ts(row.updated_at).max(non_negative_ts(row.created_at));
                emit_thread_event(
                    tx,
                    env,
                    cur,
                    events,
                    &row.thread_id,
                    &provider,
                    &model,
                    row.active_provider_thread_id.as_deref(),
                    "session_resumed",
                    "Running",
                    &logical_key,
                    ts,
                    false,
                    false,
                )?;
            }
        },
        Some(prev) => {
            let just_archived = (!prev.archived && archived) || (!prev.deleted && deleted);
            let just_unarchived = (prev.archived && !archived) || (prev.deleted && !deleted);
            if just_archived && !provider_excluded(&provider, include_opencode) {
                let ts = row
                    .archived_at
                    .filter(|v| *v > 0)
                    .or(row.deleted_at.filter(|v| *v > 0))
                    .unwrap_or(row.updated_at);
                let logical_key = format!(
                    "thread_archived:{}:{}:{}",
                    row.thread_id,
                    ts,
                    u8::from(deleted)
                );
                emit_thread_event(
                    tx,
                    env,
                    cur,
                    events,
                    &row.thread_id,
                    &provider,
                    &model,
                    row.active_provider_thread_id.as_deref(),
                    "session_archived",
                    "Pending",
                    &logical_key,
                    ts,
                    false,
                    deleted,
                )?;
            } else if just_unarchived && !provider_excluded(&provider, include_opencode) {
                let logical_key = format!("thread_resumed:{}:{}", row.thread_id, row.updated_at);
                let ts = non_negative_ts(row.updated_at).max(non_negative_ts(row.created_at));
                emit_thread_event(
                    tx,
                    env,
                    cur,
                    events,
                    &row.thread_id,
                    &provider,
                    &model,
                    row.active_provider_thread_id.as_deref(),
                    "session_resumed",
                    "Running",
                    &logical_key,
                    ts,
                    false,
                    false,
                )?;
            }
            cur.threads.insert(
                row.thread_id.clone(),
                T3ThreadTrack {
                    provider,
                    model,
                    created_at: row.created_at,
                    updated_at: row.updated_at,
                    archived,
                    deleted,
                    active_provider_thread_id: row.active_provider_thread_id.clone(),
                },
            );
        },
    }
    Ok(())
}

fn process_run_row(
    tx: &Connection,
    env: &T3EventEnv,
    cur: &mut T3Cursor,
    events: &mut Vec<ShadowEvent>,
    row: &RunRow,
    include_opencode: bool,
) -> Result<(), ShadowSourceError> {
    let status = canonical_run_status(row.status.as_deref());
    let provider = match cur.runs.get(&row.run_id) {
        Some(prev)
            if row
                .provider
                .as_deref()
                .map(|s| s.trim().is_empty())
                .unwrap_or(true) =>
        {
            prev.provider.clone()
        },
        _ => seed_run_provider(cur, row),
    };
    let excluded = provider_excluded(&provider, include_opencode);
    let ts_terminal = non_negative_ts(row.completed_at.unwrap_or(row.requested_at))
        .max(non_negative_ts(row.requested_at));
    let ts_start =
        non_negative_ts(row.requested_at).max(non_negative_ts(row.completed_at.unwrap_or(0)));

    match cur.runs.get(&row.run_id).cloned() {
        None => {
            let mut track = T3RunTrack {
                thread_id: row.thread_id.clone(),
                provider: provider.clone(),
                status: status.to_string(),
                requested_at: row.requested_at,
                completed_at: row.completed_at,
                provider_thread_id: row.provider_thread_id.clone(),
                started_emitted: false,
                terminal_emitted: false,
            };
            if status == "active" {
                if !excluded {
                    let logical_key = format!("run_started:{}:{}", row.run_id, row.requested_at);
                    emit_run_event(
                        tx,
                        env,
                        cur,
                        events,
                        &row.thread_id,
                        &row.run_id,
                        &provider,
                        row.provider_thread_id.as_deref(),
                        "run_started",
                        "Running",
                        &logical_key,
                        ts_start,
                        false,
                        None,
                    )?;
                }
                track.started_emitted = true;
            } else if is_terminal_run_status(status) {
                if !excluded {
                    let (event_type, state, outcome, summary_outcome) = terminal_run_event(status);
                    let logical_key =
                        format!("run_terminal:{}:{}:{}", row.run_id, status, ts_terminal);
                    emit_run_event_with_summary(
                        tx,
                        env,
                        cur,
                        events,
                        &row.thread_id,
                        &row.run_id,
                        &provider,
                        row.provider_thread_id.as_deref(),
                        event_type,
                        state,
                        &logical_key,
                        ts_terminal,
                        false,
                        Some(outcome),
                        summary_outcome,
                    )?;
                }
                track.terminal_emitted = true;
            }
            cur.runs.insert(row.run_id.clone(), track);
        },
        Some(mut track) => {
            if status == "active" {
                if track.status == "unknown"
                    && !track.started_emitted
                    && !track.terminal_emitted
                    && !excluded
                {
                    let logical_key = format!("run_started:{}:{}", row.run_id, row.requested_at);
                    emit_run_event(
                        tx,
                        env,
                        cur,
                        events,
                        &row.thread_id,
                        &row.run_id,
                        &provider,
                        row.provider_thread_id.as_deref(),
                        "run_started",
                        "Running",
                        &logical_key,
                        ts_start,
                        false,
                        None,
                    )?;
                    track.started_emitted = true;
                }
                track.status = "active".to_string();
            } else if is_terminal_run_status(status) {
                if !track.terminal_emitted {
                    if !excluded {
                        let (event_type, state, outcome, summary_outcome) =
                            terminal_run_event(status);
                        let logical_key =
                            format!("run_terminal:{}:{}:{}", row.run_id, status, ts_terminal);
                        emit_run_event_with_summary(
                            tx,
                            env,
                            cur,
                            events,
                            &row.thread_id,
                            &row.run_id,
                            &provider,
                            row.provider_thread_id.as_deref(),
                            event_type,
                            state,
                            &logical_key,
                            ts_terminal,
                            false,
                            Some(outcome),
                            summary_outcome,
                        )?;
                    }
                    track.terminal_emitted = true;
                }
                track.status = status.to_string();
            } else {
                track.status = status.to_string();
            }
            track.provider = provider;
            track.thread_id = row.thread_id.clone();
            track.requested_at = row.requested_at;
            track.completed_at = row.completed_at;
            if row.provider_thread_id.is_some() {
                track.provider_thread_id = row.provider_thread_id.clone();
            }
            cur.runs.insert(row.run_id.clone(), track);
        },
    }
    Ok(())
}

fn terminal_run_event(status: &str) -> (&'static str, &'static str, &'static str, &'static str) {
    match status {
        "failed" => ("run_failed", "Pending", "failed", "failed (recoverable)"),
        "interrupted" => (
            "run_finished",
            "Pending",
            "interrupted",
            "finished outcome=interrupted",
        ),
        _ => (
            "run_finished",
            "Pending",
            "succeeded",
            "finished outcome=succeeded",
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_run_event(
    tx: &Connection,
    env: &T3EventEnv,
    cur: &mut T3Cursor,
    events: &mut Vec<ShadowEvent>,
    thread_id: &str,
    run_id: &str,
    provider: &str,
    provider_thread_id: Option<&str>,
    event_type: &str,
    state: &str,
    logical_key: &str,
    ts_ms: i64,
    bootstrap: bool,
    outcome: Option<&str>,
) -> Result<(), ShadowSourceError> {
    let phrase = match event_type {
        "run_failed" => "failed (recoverable)",
        "run_finished" => {
            if outcome == Some("interrupted") {
                "finished outcome=interrupted"
            } else {
                "finished outcome=succeeded"
            }
        },
        _ => "started",
    };
    emit_run_event_with_summary(
        tx,
        env,
        cur,
        events,
        thread_id,
        run_id,
        provider,
        provider_thread_id,
        event_type,
        state,
        logical_key,
        ts_ms,
        bootstrap,
        outcome,
        phrase,
    )
}

#[allow(clippy::too_many_arguments)]
fn emit_run_event_with_summary(
    tx: &Connection,
    env: &T3EventEnv,
    cur: &mut T3Cursor,
    events: &mut Vec<ShadowEvent>,
    thread_id: &str,
    run_id: &str,
    provider: &str,
    provider_thread_id: Option<&str>,
    event_type: &str,
    state: &str,
    logical_key: &str,
    ts_ms: i64,
    bootstrap: bool,
    outcome: Option<&str>,
    phrase: &str,
) -> Result<(), ShadowSourceError> {
    let model = model_for_thread(tx, cur, thread_id)?;
    let safe_provider = sanitize_provider(Some(provider));
    let run_alias = run_alias(&env.salt, run_id);
    let thread_alias = thread_alias(&env.salt, thread_id);
    let bootstrap_suffix = if bootstrap { " (bootstrap)" } else { "" };
    let summary = format!(
        "run {run_alias} {phrase}{bootstrap_suffix} thread={thread_alias} agent={safe_provider} model={model}"
    );
    let mut extra = vec![("run_alias", Value::from(run_alias))];
    if let Some(outcome) = outcome {
        extra.push(("outcome", Value::from(outcome)));
    }
    let correlation = correlation_extra(tx, env, &safe_provider, provider_thread_id)?;
    extra.extend(correlation);
    let ev = build_t3_event(
        env,
        cur,
        thread_id,
        &safe_provider,
        &model,
        event_type,
        state,
        logical_key,
        ts_ms,
        &summary,
        bootstrap,
        &extra,
    )?;
    events.push(ev);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_thread_event(
    tx: &Connection,
    env: &T3EventEnv,
    cur: &mut T3Cursor,
    events: &mut Vec<ShadowEvent>,
    thread_id: &str,
    provider: &str,
    model: &str,
    provider_thread_id: Option<&str>,
    event_type: &str,
    state: &str,
    logical_key: &str,
    ts_ms: i64,
    bootstrap: bool,
    deleted: bool,
) -> Result<(), ShadowSourceError> {
    let safe_provider = sanitize_provider(Some(provider));
    let alias = thread_alias(&env.salt, thread_id);
    let bootstrap_suffix = if bootstrap { " (bootstrap)" } else { "" };
    let phrase = if event_type == "session_archived" {
        if deleted {
            "archived (deleted)"
        } else {
            "archived"
        }
    } else {
        "resumed"
    };
    let summary =
        format!("session {alias} {phrase}{bootstrap_suffix} agent={safe_provider} model={model}");
    let mut extra = Vec::new();
    if deleted {
        extra.push(("deleted", Value::from(true)));
    }
    let correlation = correlation_extra(tx, env, &safe_provider, provider_thread_id)?;
    extra.extend(correlation);
    let ev = build_t3_event(
        env,
        cur,
        thread_id,
        &safe_provider,
        model,
        event_type,
        state,
        logical_key,
        ts_ms,
        &summary,
        bootstrap,
        &extra,
    )?;
    events.push(ev);
    Ok(())
}

fn correlation_extra(
    tx: &Connection,
    env: &T3EventEnv,
    safe_provider: &str,
    provider_thread_id: Option<&str>,
) -> Result<Vec<(&'static str, Value)>, ShadowSourceError> {
    if safe_provider != "opencode" {
        return Ok(Vec::new());
    }
    let Some(provider_thread_id) = provider_thread_id else {
        return Ok(Vec::new());
    };
    let native = try_resolve_opencode_native_session_id(tx, provider_thread_id)?;
    Ok(match native {
        Some(native_id) => {
            let alias = pseudonymize_session_id(&env.salt, &native_id);
            vec![("opencode_session_alias", Value::from(alias))]
        },
        None => Vec::new(),
    })
}

#[allow(clippy::too_many_arguments)]
fn build_t3_event(
    env: &T3EventEnv,
    cur: &T3Cursor,
    thread_id: &str,
    provider: &str,
    model: &str,
    event_type: &str,
    state: &str,
    logical_key: &str,
    ts_ms: i64,
    summary: &str,
    bootstrap: bool,
    extra: &[(&str, Value)],
) -> Result<ShadowEvent, ShadowSourceError> {
    let safe_provider = sanitize_provider(Some(provider));
    let agent = format!("shadow-{safe_provider}");
    let ctx = EventContext {
        salt: &env.salt,
        source: &env.source,
        provider: &safe_provider,
        agent: &agent,
        project: &env.project,
        generation: cur.generation,
    };
    let raw_thread_key = thread_domain_key(thread_id);
    let alias = thread_alias(&env.salt, thread_id);
    let mut all_extra: Vec<(&str, Value)> = Vec::with_capacity(extra.len() + 4);
    all_extra.push(("host", Value::from("t3")));
    all_extra.push(("provider", Value::from(safe_provider.clone())));
    all_extra.push(("thread_alias", Value::from(alias)));
    all_extra.push(("bootstrap", Value::from(bootstrap)));
    all_extra.extend(extra.iter().map(|(k, v)| (*k, v.clone())));
    build_event(
        &ctx,
        &raw_thread_key,
        model,
        event_type,
        state,
        logical_key,
        ts_ms,
        summary,
        &all_extra,
    )
}

fn thread_domain_key(thread_id: &str) -> String {
    format!("t3:thread:{thread_id}")
}

fn thread_alias(salt: &[u8], thread_id: &str) -> String {
    pseudonymize_session_id(salt, &thread_domain_key(thread_id))
}

fn run_alias(salt: &[u8], run_id: &str) -> String {
    pseudonymize_session_id(salt, &format!("t3:run:{run_id}"))
}

fn sanitize_provider(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return "t3".to_string();
    };
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty()
        || trimmed.len() > 32
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return "t3".to_string();
    }
    trimmed
}

fn provider_excluded(provider: &str, include_opencode: bool) -> bool {
    provider == "opencode" && !include_opencode
}

fn normalize_status(raw: Option<&str>) -> String {
    raw.unwrap_or("").trim().to_ascii_lowercase()
}

fn canonical_run_status(raw: Option<&str>) -> &'static str {
    let s = normalize_status(raw);
    if matches!(
        s.as_str(),
        "failed" | "error" | "failure" | "crash" | "crashed"
    ) {
        "failed"
    } else if matches!(
        s.as_str(),
        "running"
            | "queued"
            | "in_progress"
            | "pending"
            | "starting"
            | "streaming"
            | "waiting"
            | "requested"
    ) {
        "active"
    } else if matches!(
        s.as_str(),
        "completed" | "succeeded" | "success" | "done" | "finished"
    ) {
        "completed"
    } else if matches!(
        s.as_str(),
        "cancelled" | "canceled" | "interrupted" | "aborted"
    ) {
        "interrupted"
    } else {
        "unknown"
    }
}

fn is_terminal_run_status(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "interrupted")
}

enum ToolStatus {
    Open,
    Terminal { failed: bool },
    Unknown,
}

fn classify_tool_status(raw: &str) -> ToolStatus {
    let s = raw.trim().to_ascii_lowercase();
    if matches!(
        s.as_str(),
        "failed" | "error" | "failure" | "crash" | "crashed" | "denied" | "rejected"
    ) {
        ToolStatus::Terminal { failed: true }
    } else if matches!(
        s.as_str(),
        "completed"
            | "succeeded"
            | "success"
            | "done"
            | "finished"
            | "cancelled"
            | "canceled"
            | "interrupted"
            | "aborted"
    ) {
        ToolStatus::Terminal { failed: false }
    } else if matches!(
        s.as_str(),
        "pending"
            | "running"
            | "in_progress"
            | "streaming"
            | "queued"
            | "starting"
            | "waiting"
            | "requested"
    ) {
        ToolStatus::Open
    } else {
        ToolStatus::Unknown
    }
}

fn is_tool_type(item_type: &str) -> bool {
    let s = item_type.trim().to_ascii_lowercase();
    s.contains("tool") || matches!(s.as_str(), "command" | "command_execution")
}

fn open_turn_item_from_row(row: &TurnItemRow) -> OpenTurnItem {
    OpenTurnItem {
        thread_id: row.thread_id.clone(),
        run_id: row.run_id.clone(),
        item_type: row.item_type.clone(),
        status: row.status.clone(),
        updated_at: row.updated_at,
    }
}

fn resolve_row_provider(cur: &T3Cursor, thread_id: &str, raw: &str) -> String {
    if raw.trim().is_empty() {
        cur.threads
            .get(thread_id)
            .map(|t| sanitize_provider(Some(&t.provider)))
            .unwrap_or_else(|| "t3".to_string())
    } else {
        sanitize_provider(Some(raw))
    }
}

fn apply_provider_thread_row(cur: &mut T3Cursor, row: &ProviderThreadRow) {
    let provider = sanitize_provider(row.provider.as_deref());
    let status = truncate_chars(&normalize_status(row.status.as_deref()), 64);
    cur.provider_threads.insert(
        row.provider_thread_id.clone(),
        T3ProviderThreadTrack {
            thread_id: row.thread_id.clone(),
            provider,
            status,
            updated_at: row.updated_at,
        },
    );
}

fn apply_provider_session_row(cur: &mut T3Cursor, row: &ProviderSessionRow) {
    let provider = sanitize_provider(row.provider.as_deref());
    let status = truncate_chars(&normalize_status(row.status.as_deref()), 64);
    let model = sanitize_model(row.model.as_deref());
    cur.provider_sessions.insert(
        row.provider_session_id.clone(),
        T3ProviderSessionTrack {
            thread_id: row.thread_id.clone(),
            provider,
            status,
            model: model.clone(),
            updated_at: row.updated_at,
        },
    );
    if let Some(track) = cur.threads.get_mut(&row.thread_id) {
        track.model = model;
    }
}

fn ensure_thread_track(
    tx: &Connection,
    cur: &mut T3Cursor,
    thread_id: &str,
) -> Result<(), ShadowSourceError> {
    if cur.threads.contains_key(thread_id) {
        return Ok(());
    }
    if let Some(row) = query_thread_by_id(tx, thread_id)? {
        let provider = sanitize_provider(row.default_provider.as_deref());
        cur.threads.insert(
            thread_id.to_string(),
            T3ThreadTrack {
                provider,
                model: "unknown".to_string(),
                created_at: row.created_at,
                updated_at: row.updated_at,
                archived: timestamp_set(row.archived_at),
                deleted: timestamp_set(row.deleted_at),
                active_provider_thread_id: row.active_provider_thread_id,
            },
        );
        let _ = model_for_thread(tx, cur, thread_id)?;
    } else {
        cur.threads.insert(
            thread_id.to_string(),
            T3ThreadTrack {
                provider: "t3".to_string(),
                model: "unknown".to_string(),
                created_at: 0,
                updated_at: 0,
                archived: false,
                deleted: false,
                active_provider_thread_id: None,
            },
        );
    }
    Ok(())
}

fn model_for_thread(
    tx: &Connection,
    cur: &mut T3Cursor,
    thread_id: &str,
) -> Result<String, ShadowSourceError> {
    if let Some(track) = cur.threads.get(thread_id) {
        if track.model != "unknown" {
            return Ok(track.model.clone());
        }
    }
    let ts = ts_ms_sql("updated_at");
    let sql = format!(
        "SELECT model FROM {PROVIDER_SESSIONS_TABLE} \
         WHERE thread_id = ?1 \
         ORDER BY {ts} DESC, provider_session_id DESC LIMIT 1"
    );
    let row: Option<Option<String>> = tx
        .query_row(&sql, [thread_id], |r| r.get(0))
        .optional()
        .map_err(map_sqlite_error)?;
    let model = match row {
        Some(Some(raw)) => sanitize_model(Some(&raw)),
        _ => "unknown".to_string(),
    };
    if let Some(track) = cur.threads.get_mut(thread_id) {
        if track.model == "unknown" || model != "unknown" {
            track.model = model.clone();
        }
    }
    Ok(model)
}

fn process_message_row(
    tx: &Connection,
    cur: &mut T3Cursor,
    row: &MessageRow,
    activity_window_secs: u64,
    include_opencode: bool,
) -> Result<(), ShadowSourceError> {
    let provider = resolve_row_provider(cur, &row.thread_id, &row.provider);
    if provider_excluded(&provider, include_opencode) {
        cur.open_messages.remove(&row.message_id);
        return Ok(());
    }
    if row.streaming {
        cur.open_messages.insert(
            row.message_id.clone(),
            OpenMessage {
                thread_id: row.thread_id.clone(),
                run_id: row.run_id.clone(),
                role: row.role.clone(),
                created_at: row.created_at,
                updated_at: row.updated_at,
            },
        );
        return Ok(());
    }
    cur.open_messages.remove(&row.message_id);
    if cur.seen_messages.contains_key(&row.message_id) {
        return Ok(());
    }
    cur.seen_messages
        .insert(row.message_id.clone(), row.updated_at);
    let role = row.role.trim().to_ascii_lowercase();
    if role != "user" && role != "assistant" {
        return Ok(());
    }
    ensure_thread_track(tx, cur, &row.thread_id)?;
    if let Some(track) = cur.threads.get_mut(&row.thread_id) {
        track.provider = provider.clone();
    }
    let ts_ms = if row.created_at > 0 {
        row.created_at
    } else {
        row.updated_at
    };
    let bucket = window_start_ms(ts_ms, activity_window_secs);
    if role == "user" {
        record_pending(
            &mut cur.pending_activity,
            &row.thread_id,
            bucket,
            |counts| counts.record_user(ts_ms),
        );
    } else {
        record_pending(
            &mut cur.pending_activity,
            &row.thread_id,
            bucket,
            |counts| counts.record_assistant(ts_ms),
        );
    }
    Ok(())
}

fn process_turn_item_row(
    tx: &Connection,
    cur: &mut T3Cursor,
    row: &TurnItemRow,
    activity_window_secs: u64,
    include_opencode: bool,
) -> Result<(), ShadowSourceError> {
    if !is_tool_type(&row.item_type) {
        return Ok(());
    }
    let provider = resolve_row_provider(cur, &row.thread_id, &row.provider);
    if provider_excluded(&provider, include_opencode) {
        cur.open_turn_items.remove(&row.turn_item_id);
        return Ok(());
    }
    match classify_tool_status(&row.status) {
        ToolStatus::Open => {
            cur.open_turn_items
                .insert(row.turn_item_id.clone(), open_turn_item_from_row(row));
        },
        ToolStatus::Terminal { failed } => {
            cur.open_turn_items.remove(&row.turn_item_id);
            if cur.seen_turn_items.contains_key(&row.turn_item_id) {
                return Ok(());
            }
            cur.seen_turn_items
                .insert(row.turn_item_id.clone(), row.updated_at);
            ensure_thread_track(tx, cur, &row.thread_id)?;
            if let Some(track) = cur.threads.get_mut(&row.thread_id) {
                track.provider = provider.clone();
            }
            let ts_ms = non_negative_ts(row.updated_at);
            let bucket = window_start_ms(ts_ms, activity_window_secs);
            record_pending(
                &mut cur.pending_activity,
                &row.thread_id,
                bucket,
                |counts| counts.record_tool_terminal(failed, ts_ms),
            );
        },
        ToolStatus::Unknown => {},
    }
    Ok(())
}

fn flush_activity(
    env: &T3EventEnv,
    cur: &mut T3Cursor,
    events: &mut Vec<ShadowEvent>,
    activity_window_secs: u64,
    include_opencode: bool,
) -> Result<(), ShadowSourceError> {
    if cur.pending_activity.is_empty() {
        return Ok(());
    }
    let pending = std::mem::take(&mut cur.pending_activity);
    let mut built = Vec::new();
    let mut seq = cur.activity_seq;
    for (thread_id, buckets) in pending {
        let (provider, model) = match cur.threads.get(&thread_id) {
            Some(track) => (
                sanitize_provider(Some(&track.provider)),
                track.model.clone(),
            ),
            None => ("t3".to_string(), "unknown".to_string()),
        };
        if provider_excluded(&provider, include_opencode) {
            continue;
        }
        let latest_run_id = cur
            .runs
            .iter()
            .filter(|(_, run)| run.thread_id == thread_id)
            .max_by(|(aid, arun), (bid, brun)| {
                (arun.requested_at, aid.as_str()).cmp(&(brun.requested_at, bid.as_str()))
            })
            .map(|(id, _)| id.clone());
        let alias = thread_alias(&env.salt, &thread_id);
        for (bucket_start, counts) in buckets {
            if counts.is_empty() {
                continue;
            }
            seq = seq.saturating_add(1);
            let logical_key = format!("activity:{seq}:{bucket_start}");
            let ts_ms = if counts.last_ts_ms > 0 {
                counts.last_ts_ms
            } else {
                bucket_start
            };
            let messages = counts
                .user_messages
                .saturating_add(counts.assistant_messages);
            let summary = format!(
                "session {alias} activity messages={messages} user={} assistant={} tools={} failures={} window={}s agent={provider} model={model}",
                counts.user_messages,
                counts.assistant_messages,
                counts.tool_calls,
                counts.tool_failures,
                activity_window_secs
            );
            let mut extra = vec![
                ("user_messages", Value::from(counts.user_messages)),
                ("assistant_messages", Value::from(counts.assistant_messages)),
                ("messages", Value::from(messages)),
                ("tool_calls", Value::from(counts.tool_calls)),
                ("tool_failures", Value::from(counts.tool_failures)),
                ("window_secs", Value::from(activity_window_secs)),
            ];
            if let Some(run_id) = &latest_run_id {
                extra.push(("run_alias", Value::from(run_alias(&env.salt, run_id))));
            }
            let ev = build_t3_event(
                env,
                cur,
                &thread_id,
                &provider,
                &model,
                "session_activity",
                "Running",
                &logical_key,
                ts_ms,
                &summary,
                false,
                &extra,
            )?;
            built.push(ev);
        }
    }
    cur.activity_seq = seq;
    events.extend(built);
    Ok(())
}

fn prune_seen(map: &mut BTreeMap<String, i64>, prune_before: i64, cap: usize) {
    map.retain(|_, ts| *ts >= prune_before);
    if map.len() > cap {
        let mut entries: Vec<(String, i64)> =
            map.iter().map(|(key, ts)| (key.clone(), *ts)).collect();
        entries.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
        let remove = map.len() - cap;
        for (key, _) in entries.into_iter().take(remove) {
            map.remove(&key);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn reconcile_threads(
    tx: &Connection,
    env: &T3EventEnv,
    cur: &mut T3Cursor,
    events: &mut Vec<ShadowEvent>,
    rows_scanned: &mut usize,
    budget: usize,
    overlap_ms: i64,
    include_opencode: bool,
) -> Result<(), ShadowSourceError> {
    let rem = budget.saturating_sub(*rows_scanned);
    if rem == 0 {
        return Ok(());
    }
    let lower = cur.threads_scan.wm_ms.saturating_sub(overlap_ms);
    let upper = cur.threads_scan.wm_ms;
    let start = lower.saturating_sub(1);
    let mut rc = cur.reconcile_threads.clone().unwrap_or(KeyCursor {
        wm_ms: start,
        last_id: String::new(),
    });
    if rc.wm_ms < start || rc.wm_ms > upper {
        rc = KeyCursor {
            wm_ms: start,
            last_id: String::new(),
        };
    }
    let rows = query_threads_in_range(tx, lower, upper, Some(&rc), rem)?;
    for row in &rows {
        *rows_scanned += 1;
        rc = KeyCursor {
            wm_ms: row.updated_at,
            last_id: row.thread_id.clone(),
        };
        process_thread_row(tx, env, cur, events, row, include_opencode)?;
    }
    cur.reconcile_threads = if rows.len() < rem { None } else { Some(rc) };
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn reconcile_runs(
    tx: &Connection,
    env: &T3EventEnv,
    cur: &mut T3Cursor,
    events: &mut Vec<ShadowEvent>,
    rows_scanned: &mut usize,
    budget: usize,
    overlap_ms: i64,
    include_opencode: bool,
) -> Result<(), ShadowSourceError> {
    let rem = budget.saturating_sub(*rows_scanned);
    if rem == 0 {
        return Ok(());
    }
    let lower = cur.runs_scan.wm_ms.saturating_sub(overlap_ms);
    let upper = cur.runs_scan.wm_ms;
    let start = lower.saturating_sub(1);
    let mut rc = cur.reconcile_runs.clone().unwrap_or(KeyCursor {
        wm_ms: start,
        last_id: String::new(),
    });
    if rc.wm_ms < start || rc.wm_ms > upper {
        rc = KeyCursor {
            wm_ms: start,
            last_id: String::new(),
        };
    }
    let rows = query_runs_in_range(tx, lower, upper, Some(&rc), rem)?;
    for row in &rows {
        *rows_scanned += 1;
        rc = KeyCursor {
            wm_ms: row.wm_ms(),
            last_id: row.run_id.clone(),
        };
        process_run_row(tx, env, cur, events, row, include_opencode)?;
    }
    cur.reconcile_runs = if rows.len() < rem { None } else { Some(rc) };
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn reconcile_messages(
    tx: &Connection,
    cur: &mut T3Cursor,
    rows_scanned: &mut usize,
    budget: usize,
    overlap_ms: i64,
    activity_window_secs: u64,
    include_opencode: bool,
) -> Result<(), ShadowSourceError> {
    let rem = budget.saturating_sub(*rows_scanned);
    if rem == 0 {
        return Ok(());
    }
    let lower = cur.messages_scan.wm_ms.saturating_sub(overlap_ms);
    let upper = cur.messages_scan.wm_ms;
    let start = lower.saturating_sub(1);
    let mut rc = cur.reconcile_messages.clone().unwrap_or(KeyCursor {
        wm_ms: start,
        last_id: String::new(),
    });
    if rc.wm_ms < start || rc.wm_ms > upper {
        rc = KeyCursor {
            wm_ms: start,
            last_id: String::new(),
        };
    }
    let rows = query_messages_in_range(tx, lower, upper, Some(&rc), rem)?;
    for row in &rows {
        *rows_scanned += 1;
        rc = KeyCursor {
            wm_ms: row.updated_at,
            last_id: row.message_id.clone(),
        };
        process_message_row(tx, cur, row, activity_window_secs, include_opencode)?;
    }
    cur.reconcile_messages = if rows.len() < rem { None } else { Some(rc) };
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn reconcile_turn_items(
    tx: &Connection,
    cur: &mut T3Cursor,
    rows_scanned: &mut usize,
    budget: usize,
    overlap_ms: i64,
    activity_window_secs: u64,
    include_opencode: bool,
) -> Result<(), ShadowSourceError> {
    let rem = budget.saturating_sub(*rows_scanned);
    if rem == 0 {
        return Ok(());
    }
    let lower = cur.turn_items_scan.wm_ms.saturating_sub(overlap_ms);
    let upper = cur.turn_items_scan.wm_ms;
    let start = lower.saturating_sub(1);
    let mut rc = cur.reconcile_turn_items.clone().unwrap_or(KeyCursor {
        wm_ms: start,
        last_id: String::new(),
    });
    if rc.wm_ms < start || rc.wm_ms > upper {
        rc = KeyCursor {
            wm_ms: start,
            last_id: String::new(),
        };
    }
    let rows = query_turn_items_in_range(tx, lower, upper, Some(&rc), rem)?;
    for row in &rows {
        *rows_scanned += 1;
        rc = KeyCursor {
            wm_ms: row.updated_at,
            last_id: row.turn_item_id.clone(),
        };
        process_turn_item_row(tx, cur, row, activity_window_secs, include_opencode)?;
    }
    cur.reconcile_turn_items = if rows.len() < rem { None } else { Some(rc) };
    Ok(())
}

// ---------------------------------------------------------------------------
// Schema validation
// ---------------------------------------------------------------------------

fn validate_t3_schema(conn: &Connection) -> Result<(), ShadowSourceError> {
    require_table_columns(
        conn,
        THREADS_TABLE,
        &[
            "thread_id",
            "project_id",
            "title",
            "default_provider",
            "active_provider_thread_id",
            "created_at",
            "updated_at",
            "archived_at",
            "deleted_at",
            "payload_json",
        ],
    )?;
    require_table_columns(
        conn,
        PROVIDER_THREADS_TABLE,
        &[
            "provider_thread_id",
            "thread_id",
            "owner_node_id",
            "provider",
            "provider_session_id",
            "status",
            "first_run_ordinal",
            "last_run_ordinal",
            "updated_at",
            "payload_json",
            "driver",
            "provider_instance_id",
        ],
    )?;
    require_table_columns(
        conn,
        PROVIDER_SESSIONS_TABLE,
        &[
            "provider_session_id",
            "thread_id",
            "provider",
            "status",
            "model",
            "updated_at",
            "payload_json",
            "driver",
            "provider_instance_id",
        ],
    )?;
    require_table_columns(
        conn,
        RUNS_TABLE,
        &[
            "run_id",
            "thread_id",
            "ordinal",
            "provider",
            "provider_thread_id",
            "status",
            "requested_at",
            "completed_at",
            "payload_json",
            "provider_instance_id",
        ],
    )?;
    require_table_columns(
        conn,
        RUN_ATTEMPTS_TABLE,
        &[
            "attempt_id",
            "thread_id",
            "run_id",
            "attempt_ordinal",
            "root_node_id",
            "provider",
            "provider_thread_id",
            "provider_turn_id",
            "status",
            "payload_json",
            "provider_instance_id",
        ],
    )?;
    require_table_columns(
        conn,
        MESSAGES_TABLE,
        &[
            "message_id",
            "thread_id",
            "run_id",
            "node_id",
            "role",
            "streaming",
            "created_at",
            "updated_at",
            "payload_json",
            "search_text",
        ],
    )?;
    require_table_columns(
        conn,
        TURN_ITEMS_TABLE,
        &[
            "turn_item_id",
            "thread_id",
            "run_id",
            "node_id",
            "provider_thread_id",
            "provider_turn_id",
            "parent_item_id",
            "ordinal",
            "type",
            "status",
            "updated_at",
            "payload_json",
        ],
    )?;
    require_table_columns(
        conn,
        METADATA_TABLE,
        &[
            "projection_name",
            "schema_version",
            "last_sequence",
            "updated_at",
        ],
    )?;
    Ok(())
}

fn require_table_columns(
    conn: &Connection,
    table: &str,
    required: &[&str],
) -> Result<(), ShadowSourceError> {
    let exists: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_sqlite_error)?;
    if exists.is_none() {
        return Err(ShadowSourceError::IncompatibleSchema(format!(
            "missing required table {table}"
        )));
    }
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

// ---------------------------------------------------------------------------
// Queries (explicit columns only; no title/search_text/payload_json)
// ---------------------------------------------------------------------------

fn collect_rows<T>(
    conn: &Connection,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
    mapper: fn(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, ShadowSourceError> {
    let mut stmt = conn.prepare(sql).map_err(map_sqlite_error)?;
    let rows = stmt.query_map(params, mapper).map_err(map_sqlite_error)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(map_sqlite_error)?);
    }
    Ok(out)
}

fn row_to_thread(row: &rusqlite::Row<'_>) -> rusqlite::Result<ThreadRow> {
    Ok(ThreadRow {
        thread_id: row.get(0)?,
        default_provider: row.get(1)?,
        active_provider_thread_id: row.get(2)?,
        created_at: row.get(3)?,
        updated_at: row.get(4)?,
        archived_at: row.get(5)?,
        deleted_at: row.get(6)?,
    })
}

fn row_to_provider_thread(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProviderThreadRow> {
    Ok(ProviderThreadRow {
        provider_thread_id: row.get(0)?,
        thread_id: row.get(1)?,
        provider: row.get(2)?,
        status: row.get(3)?,
        updated_at: row.get(4)?,
    })
}

fn row_to_provider_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProviderSessionRow> {
    Ok(ProviderSessionRow {
        provider_session_id: row.get(0)?,
        thread_id: row.get(1)?,
        provider: row.get(2)?,
        status: row.get(3)?,
        model: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

fn row_to_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunRow> {
    Ok(RunRow {
        run_id: row.get(0)?,
        thread_id: row.get(1)?,
        provider: row.get(2)?,
        provider_thread_id: row.get(3)?,
        status: row.get(4)?,
        requested_at: row.get(5)?,
        completed_at: row.get(6)?,
    })
}

fn row_to_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<MessageRow> {
    let streaming: i64 = row.get(4)?;
    Ok(MessageRow {
        message_id: row.get(0)?,
        thread_id: row.get(1)?,
        run_id: row.get(2)?,
        role: row.get(3)?,
        streaming: streaming != 0,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
        provider: row.get(7)?,
    })
}

fn row_to_turn_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<TurnItemRow> {
    Ok(TurnItemRow {
        turn_item_id: row.get(0)?,
        thread_id: row.get(1)?,
        run_id: row.get(2)?,
        item_type: row.get(3)?,
        status: row.get(4)?,
        updated_at: row.get(5)?,
        provider: row.get(6)?,
    })
}

fn latest_thread_cursor(conn: &Connection) -> Result<KeyCursor, ShadowSourceError> {
    let ts = ts_ms_sql("updated_at");
    let sql = format!(
        "SELECT {ts}, thread_id FROM {THREADS_TABLE} \
         ORDER BY {ts} DESC, thread_id DESC LIMIT 1"
    );
    let row: Option<(i64, String)> = conn
        .query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(map_sqlite_error)?;
    Ok(row
        .map(|(wm_ms, last_id)| KeyCursor { wm_ms, last_id })
        .unwrap_or_default())
}

fn latest_provider_thread_cursor(conn: &Connection) -> Result<KeyCursor, ShadowSourceError> {
    let ts = ts_ms_sql("updated_at");
    let sql = format!(
        "SELECT {ts}, provider_thread_id FROM {PROVIDER_THREADS_TABLE} \
         ORDER BY {ts} DESC, provider_thread_id DESC LIMIT 1"
    );
    let row: Option<(i64, String)> = conn
        .query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(map_sqlite_error)?;
    Ok(row
        .map(|(wm_ms, last_id)| KeyCursor { wm_ms, last_id })
        .unwrap_or_default())
}

fn latest_provider_session_cursor(conn: &Connection) -> Result<KeyCursor, ShadowSourceError> {
    let ts = ts_ms_sql("updated_at");
    let sql = format!(
        "SELECT {ts}, provider_session_id FROM {PROVIDER_SESSIONS_TABLE} \
         ORDER BY {ts} DESC, provider_session_id DESC LIMIT 1"
    );
    let row: Option<(i64, String)> = conn
        .query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(map_sqlite_error)?;
    Ok(row
        .map(|(wm_ms, last_id)| KeyCursor { wm_ms, last_id })
        .unwrap_or_default())
}

fn latest_run_cursor(conn: &Connection) -> Result<KeyCursor, ShadowSourceError> {
    let wm = run_wm_sql();
    let sql = format!(
        "SELECT {wm}, run_id FROM {RUNS_TABLE} \
         ORDER BY {wm} DESC, run_id DESC LIMIT 1"
    );
    let row: Option<(i64, String)> = conn
        .query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(map_sqlite_error)?;
    Ok(row
        .map(|(wm_ms, last_id)| KeyCursor { wm_ms, last_id })
        .unwrap_or_default())
}

fn latest_message_cursor(conn: &Connection) -> Result<KeyCursor, ShadowSourceError> {
    let ts = ts_ms_sql("updated_at");
    let sql = format!(
        "SELECT {ts}, message_id FROM {MESSAGES_TABLE} \
         ORDER BY {ts} DESC, message_id DESC LIMIT 1"
    );
    let row: Option<(i64, String)> = conn
        .query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(map_sqlite_error)?;
    Ok(row
        .map(|(wm_ms, last_id)| KeyCursor { wm_ms, last_id })
        .unwrap_or_default())
}

fn latest_turn_item_cursor(conn: &Connection) -> Result<KeyCursor, ShadowSourceError> {
    let ts = ts_ms_sql("updated_at");
    let sql = format!(
        "SELECT {ts}, turn_item_id FROM {TURN_ITEMS_TABLE} \
         ORDER BY {ts} DESC, turn_item_id DESC LIMIT 1"
    );
    let row: Option<(i64, String)> = conn
        .query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(map_sqlite_error)?;
    Ok(row
        .map(|(wm_ms, last_id)| KeyCursor { wm_ms, last_id })
        .unwrap_or_default())
}

fn query_active_threads(
    conn: &Connection,
    after_id: &str,
    cutoff_ms: i64,
    limit: usize,
) -> Result<Vec<ThreadRow>, ShadowSourceError> {
    let columns = thread_columns();
    let updated = ts_ms_sql("t.updated_at");
    let archived = ts_ms_sql("t.archived_at");
    let deleted = ts_ms_sql("t.deleted_at");
    let sql = format!(
        "SELECT {columns} FROM {THREADS_TABLE} t \
         WHERE t.thread_id > ?1 \
           AND {archived} = 0 AND {deleted} = 0 \
           AND ( \
             {updated} >= ?2 \
             OR EXISTS ( \
               SELECT 1 FROM {RUNS_TABLE} r \
               WHERE r.thread_id = t.thread_id \
                 AND lower(COALESCE(r.status, '')) IN {ACTIVE_RUN_STATUS_SQL} \
             ) \
           ) \
         ORDER BY t.thread_id ASC LIMIT ?3"
    );
    collect_rows(
        conn,
        &sql,
        rusqlite::params![
            after_id,
            cutoff_ms,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
        row_to_thread,
    )
}

fn query_threads_forward(
    conn: &Connection,
    cursor: &KeyCursor,
    limit: usize,
) -> Result<Vec<ThreadRow>, ShadowSourceError> {
    let columns = thread_columns();
    let ts = ts_ms_sql("updated_at");
    let sql = format!(
        "SELECT {columns} FROM {THREADS_TABLE} \
         WHERE ({ts} > ?1 \
                OR ({ts} = ?1 AND thread_id > ?2)) \
         ORDER BY {ts} ASC, thread_id ASC LIMIT ?3"
    );
    collect_rows(
        conn,
        &sql,
        rusqlite::params![
            cursor.wm_ms,
            cursor.last_id,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
        row_to_thread,
    )
}

fn query_threads_in_range(
    conn: &Connection,
    lower_ms: i64,
    upper_ms: i64,
    after: Option<&KeyCursor>,
    limit: usize,
) -> Result<Vec<ThreadRow>, ShadowSourceError> {
    let columns = thread_columns();
    let ts = ts_ms_sql("updated_at");
    let sql = format!(
        "SELECT {columns} FROM {THREADS_TABLE} \
         WHERE {ts} >= ?1 AND {ts} <= ?2 \
           AND ({ts} > ?3 \
                OR ({ts} = ?3 AND thread_id > ?4)) \
         ORDER BY {ts} ASC, thread_id ASC LIMIT ?5"
    );
    let (after_ms, after_id) = after
        .map(|c| (c.wm_ms, c.last_id.as_str()))
        .unwrap_or((i64::MIN, ""));
    collect_rows(
        conn,
        &sql,
        rusqlite::params![
            lower_ms,
            upper_ms,
            after_ms,
            after_id,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
        row_to_thread,
    )
}

fn query_thread_by_id(
    conn: &Connection,
    thread_id: &str,
) -> Result<Option<ThreadRow>, ShadowSourceError> {
    let columns = thread_columns();
    let sql = format!("SELECT {columns} FROM {THREADS_TABLE} WHERE thread_id = ?1 LIMIT 1");
    conn.query_row(&sql, [thread_id], row_to_thread)
        .optional()
        .map_err(map_sqlite_error)
}

fn exists_thread_after(conn: &Connection, cursor: &KeyCursor) -> Result<bool, ShadowSourceError> {
    let ts = ts_ms_sql("updated_at");
    let sql = format!(
        "SELECT 1 FROM {THREADS_TABLE} \
         WHERE ({ts} > ?1 \
                OR ({ts} = ?1 AND thread_id > ?2)) LIMIT 1"
    );
    let found: Option<i64> = conn
        .query_row(&sql, rusqlite::params![cursor.wm_ms, cursor.last_id], |r| {
            r.get(0)
        })
        .optional()
        .map_err(map_sqlite_error)?;
    Ok(found.is_some())
}

fn query_provider_threads_forward(
    conn: &Connection,
    cursor: &KeyCursor,
    limit: usize,
) -> Result<Vec<ProviderThreadRow>, ShadowSourceError> {
    let columns = provider_thread_columns();
    let ts = ts_ms_sql("updated_at");
    let sql = format!(
        "SELECT {columns} FROM {PROVIDER_THREADS_TABLE} \
         WHERE ({ts} > ?1 \
                OR ({ts} = ?1 AND provider_thread_id > ?2)) \
         ORDER BY {ts} ASC, provider_thread_id ASC LIMIT ?3"
    );
    collect_rows(
        conn,
        &sql,
        rusqlite::params![
            cursor.wm_ms,
            cursor.last_id,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
        row_to_provider_thread,
    )
}

fn query_provider_threads_in_range(
    conn: &Connection,
    lower_ms: i64,
    upper_ms: i64,
    after: Option<&KeyCursor>,
    limit: usize,
) -> Result<Vec<ProviderThreadRow>, ShadowSourceError> {
    let columns = provider_thread_columns();
    let ts = ts_ms_sql("updated_at");
    let sql = format!(
        "SELECT {columns} FROM {PROVIDER_THREADS_TABLE} \
         WHERE {ts} >= ?1 AND {ts} <= ?2 \
           AND ({ts} > ?3 \
                OR ({ts} = ?3 AND provider_thread_id > ?4)) \
         ORDER BY {ts} ASC, provider_thread_id ASC LIMIT ?5"
    );
    let (after_ms, after_id) = after
        .map(|c| (c.wm_ms, c.last_id.as_str()))
        .unwrap_or((i64::MIN, ""));
    collect_rows(
        conn,
        &sql,
        rusqlite::params![
            lower_ms,
            upper_ms,
            after_ms,
            after_id,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
        row_to_provider_thread,
    )
}

fn exists_provider_thread_after(
    conn: &Connection,
    cursor: &KeyCursor,
) -> Result<bool, ShadowSourceError> {
    let ts = ts_ms_sql("updated_at");
    let sql = format!(
        "SELECT 1 FROM {PROVIDER_THREADS_TABLE} \
         WHERE ({ts} > ?1 \
                OR ({ts} = ?1 AND provider_thread_id > ?2)) LIMIT 1"
    );
    let found: Option<i64> = conn
        .query_row(&sql, rusqlite::params![cursor.wm_ms, cursor.last_id], |r| {
            r.get(0)
        })
        .optional()
        .map_err(map_sqlite_error)?;
    Ok(found.is_some())
}

fn query_provider_sessions_forward(
    conn: &Connection,
    cursor: &KeyCursor,
    limit: usize,
) -> Result<Vec<ProviderSessionRow>, ShadowSourceError> {
    let columns = provider_session_columns();
    let ts = ts_ms_sql("updated_at");
    let sql = format!(
        "SELECT {columns} FROM {PROVIDER_SESSIONS_TABLE} \
         WHERE ({ts} > ?1 \
                OR ({ts} = ?1 AND provider_session_id > ?2)) \
         ORDER BY {ts} ASC, provider_session_id ASC LIMIT ?3"
    );
    collect_rows(
        conn,
        &sql,
        rusqlite::params![
            cursor.wm_ms,
            cursor.last_id,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
        row_to_provider_session,
    )
}

fn query_provider_sessions_in_range(
    conn: &Connection,
    lower_ms: i64,
    upper_ms: i64,
    after: Option<&KeyCursor>,
    limit: usize,
) -> Result<Vec<ProviderSessionRow>, ShadowSourceError> {
    let columns = provider_session_columns();
    let ts = ts_ms_sql("updated_at");
    let sql = format!(
        "SELECT {columns} FROM {PROVIDER_SESSIONS_TABLE} \
         WHERE {ts} >= ?1 AND {ts} <= ?2 \
           AND ({ts} > ?3 \
                OR ({ts} = ?3 AND provider_session_id > ?4)) \
         ORDER BY {ts} ASC, provider_session_id ASC LIMIT ?5"
    );
    let (after_ms, after_id) = after
        .map(|c| (c.wm_ms, c.last_id.as_str()))
        .unwrap_or((i64::MIN, ""));
    collect_rows(
        conn,
        &sql,
        rusqlite::params![
            lower_ms,
            upper_ms,
            after_ms,
            after_id,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
        row_to_provider_session,
    )
}

fn exists_provider_session_after(
    conn: &Connection,
    cursor: &KeyCursor,
) -> Result<bool, ShadowSourceError> {
    let ts = ts_ms_sql("updated_at");
    let sql = format!(
        "SELECT 1 FROM {PROVIDER_SESSIONS_TABLE} \
         WHERE ({ts} > ?1 \
                OR ({ts} = ?1 AND provider_session_id > ?2)) LIMIT 1"
    );
    let found: Option<i64> = conn
        .query_row(&sql, rusqlite::params![cursor.wm_ms, cursor.last_id], |r| {
            r.get(0)
        })
        .optional()
        .map_err(map_sqlite_error)?;
    Ok(found.is_some())
}

fn query_active_runs(
    conn: &Connection,
    after_id: &str,
    cutoff_ms: i64,
    limit: usize,
) -> Result<Vec<RunRow>, ShadowSourceError> {
    let columns = run_columns();
    let completed = ts_ms_opt_sql("completed_at");
    let requested = ts_ms_sql("requested_at");
    let sql = format!(
        "SELECT {columns} FROM {RUNS_TABLE} \
         WHERE run_id > ?1 \
           AND ( \
             lower(COALESCE(status, '')) IN {ACTIVE_RUN_STATUS_SQL} \
             OR ({completed} IS NULL AND {requested} >= ?2) \
           ) \
         ORDER BY run_id ASC LIMIT ?3"
    );
    collect_rows(
        conn,
        &sql,
        rusqlite::params![
            after_id,
            cutoff_ms,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
        row_to_run,
    )
}

fn query_runs_forward(
    conn: &Connection,
    cursor: &KeyCursor,
    limit: usize,
) -> Result<Vec<RunRow>, ShadowSourceError> {
    let columns = run_columns();
    let wm = run_wm_sql();
    let sql = format!(
        "SELECT {columns} FROM {RUNS_TABLE} \
         WHERE ({wm} > ?1 \
                OR ({wm} = ?1 AND run_id > ?2)) \
         ORDER BY {wm} ASC, run_id ASC LIMIT ?3"
    );
    collect_rows(
        conn,
        &sql,
        rusqlite::params![
            cursor.wm_ms,
            cursor.last_id,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
        row_to_run,
    )
}

fn query_runs_in_range(
    conn: &Connection,
    lower_ms: i64,
    upper_ms: i64,
    after: Option<&KeyCursor>,
    limit: usize,
) -> Result<Vec<RunRow>, ShadowSourceError> {
    let columns = run_columns();
    let wm = run_wm_sql();
    let sql = format!(
        "SELECT {columns} FROM {RUNS_TABLE} \
         WHERE {wm} >= ?1 AND {wm} <= ?2 \
           AND ({wm} > ?3 \
                OR ({wm} = ?3 AND run_id > ?4)) \
         ORDER BY {wm} ASC, run_id ASC LIMIT ?5"
    );
    let (after_ms, after_id) = after
        .map(|c| (c.wm_ms, c.last_id.as_str()))
        .unwrap_or((i64::MIN, ""));
    collect_rows(
        conn,
        &sql,
        rusqlite::params![
            lower_ms,
            upper_ms,
            after_ms,
            after_id,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
        row_to_run,
    )
}

fn query_run_by_id(conn: &Connection, run_id: &str) -> Result<Option<RunRow>, ShadowSourceError> {
    let columns = run_columns();
    let sql = format!("SELECT {columns} FROM {RUNS_TABLE} WHERE run_id = ?1 LIMIT 1");
    conn.query_row(&sql, [run_id], row_to_run)
        .optional()
        .map_err(map_sqlite_error)
}

fn exists_run_after(conn: &Connection, cursor: &KeyCursor) -> Result<bool, ShadowSourceError> {
    let wm = run_wm_sql();
    let sql = format!(
        "SELECT 1 FROM {RUNS_TABLE} \
         WHERE ({wm} > ?1 \
                OR ({wm} = ?1 AND run_id > ?2)) LIMIT 1"
    );
    let found: Option<i64> = conn
        .query_row(&sql, rusqlite::params![cursor.wm_ms, cursor.last_id], |r| {
            r.get(0)
        })
        .optional()
        .map_err(map_sqlite_error)?;
    Ok(found.is_some())
}

fn query_messages_forward(
    conn: &Connection,
    cursor: &KeyCursor,
    limit: usize,
) -> Result<Vec<MessageRow>, ShadowSourceError> {
    let select = message_select();
    let ts = ts_ms_sql("m.updated_at");
    let sql = format!(
        "{select} \
         WHERE ({ts} > ?1 \
                OR ({ts} = ?1 AND m.message_id > ?2)) \
         ORDER BY {ts} ASC, m.message_id ASC LIMIT ?3"
    );
    collect_rows(
        conn,
        &sql,
        rusqlite::params![
            cursor.wm_ms,
            cursor.last_id,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
        row_to_message,
    )
}

fn query_messages_in_range(
    conn: &Connection,
    lower_ms: i64,
    upper_ms: i64,
    after: Option<&KeyCursor>,
    limit: usize,
) -> Result<Vec<MessageRow>, ShadowSourceError> {
    let select = message_select();
    let ts = ts_ms_sql("m.updated_at");
    let sql = format!(
        "{select} \
         WHERE {ts} >= ?1 AND {ts} <= ?2 \
           AND ({ts} > ?3 \
                OR ({ts} = ?3 AND m.message_id > ?4)) \
         ORDER BY {ts} ASC, m.message_id ASC LIMIT ?5"
    );
    let (after_ms, after_id) = after
        .map(|c| (c.wm_ms, c.last_id.as_str()))
        .unwrap_or((i64::MIN, ""));
    collect_rows(
        conn,
        &sql,
        rusqlite::params![
            lower_ms,
            upper_ms,
            after_ms,
            after_id,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
        row_to_message,
    )
}

fn query_message_by_id(
    conn: &Connection,
    message_id: &str,
) -> Result<Option<MessageRow>, ShadowSourceError> {
    let select = message_select();
    let sql = format!("{select} WHERE m.message_id = ?1 LIMIT 1");
    conn.query_row(&sql, [message_id], row_to_message)
        .optional()
        .map_err(map_sqlite_error)
}

fn exists_message_after(conn: &Connection, cursor: &KeyCursor) -> Result<bool, ShadowSourceError> {
    let ts = ts_ms_sql("m.updated_at");
    let sql = format!(
        "SELECT 1 FROM {MESSAGES_TABLE} m \
         WHERE ({ts} > ?1 \
                OR ({ts} = ?1 AND m.message_id > ?2)) LIMIT 1"
    );
    let found: Option<i64> = conn
        .query_row(&sql, rusqlite::params![cursor.wm_ms, cursor.last_id], |r| {
            r.get(0)
        })
        .optional()
        .map_err(map_sqlite_error)?;
    Ok(found.is_some())
}

fn query_open_streaming_messages(
    conn: &Connection,
    limit: usize,
) -> Result<Vec<MessageRow>, ShadowSourceError> {
    let select = message_select();
    let sql = format!(
        "{select} \
         WHERE lower(CAST(COALESCE(m.streaming, 0) AS TEXT)) IN ('1', 'true', 't', 'yes') \
         ORDER BY m.message_id ASC LIMIT ?1"
    );
    collect_rows(
        conn,
        &sql,
        rusqlite::params![i64::try_from(limit).unwrap_or(i64::MAX)],
        row_to_message,
    )
}

fn query_turn_items_forward(
    conn: &Connection,
    cursor: &KeyCursor,
    limit: usize,
) -> Result<Vec<TurnItemRow>, ShadowSourceError> {
    let select = turn_item_select();
    let ts = ts_ms_sql("ti.updated_at");
    let sql = format!(
        "{select} \
         WHERE ({ts} > ?1 \
                OR ({ts} = ?1 AND ti.turn_item_id > ?2)) \
         ORDER BY {ts} ASC, ti.turn_item_id ASC LIMIT ?3"
    );
    collect_rows(
        conn,
        &sql,
        rusqlite::params![
            cursor.wm_ms,
            cursor.last_id,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
        row_to_turn_item,
    )
}

fn query_turn_items_in_range(
    conn: &Connection,
    lower_ms: i64,
    upper_ms: i64,
    after: Option<&KeyCursor>,
    limit: usize,
) -> Result<Vec<TurnItemRow>, ShadowSourceError> {
    let select = turn_item_select();
    let ts = ts_ms_sql("ti.updated_at");
    let sql = format!(
        "{select} \
         WHERE {ts} >= ?1 AND {ts} <= ?2 \
           AND ({ts} > ?3 \
                OR ({ts} = ?3 AND ti.turn_item_id > ?4)) \
         ORDER BY {ts} ASC, ti.turn_item_id ASC LIMIT ?5"
    );
    let (after_ms, after_id) = after
        .map(|c| (c.wm_ms, c.last_id.as_str()))
        .unwrap_or((i64::MIN, ""));
    collect_rows(
        conn,
        &sql,
        rusqlite::params![
            lower_ms,
            upper_ms,
            after_ms,
            after_id,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
        row_to_turn_item,
    )
}

fn query_turn_item_by_id(
    conn: &Connection,
    turn_item_id: &str,
) -> Result<Option<TurnItemRow>, ShadowSourceError> {
    let select = turn_item_select();
    let sql = format!("{select} WHERE ti.turn_item_id = ?1 LIMIT 1");
    conn.query_row(&sql, [turn_item_id], row_to_turn_item)
        .optional()
        .map_err(map_sqlite_error)
}

fn exists_turn_item_after(
    conn: &Connection,
    cursor: &KeyCursor,
) -> Result<bool, ShadowSourceError> {
    let ts = ts_ms_sql("ti.updated_at");
    let sql = format!(
        "SELECT 1 FROM {TURN_ITEMS_TABLE} ti \
         WHERE ({ts} > ?1 \
                OR ({ts} = ?1 AND ti.turn_item_id > ?2)) LIMIT 1"
    );
    let found: Option<i64> = conn
        .query_row(&sql, rusqlite::params![cursor.wm_ms, cursor.last_id], |r| {
            r.get(0)
        })
        .optional()
        .map_err(map_sqlite_error)?;
    Ok(found.is_some())
}

fn query_open_tool_items(
    conn: &Connection,
    limit: usize,
) -> Result<Vec<TurnItemRow>, ShadowSourceError> {
    let select = turn_item_select();
    let sql = format!(
        "{select} \
         WHERE lower(COALESCE(ti.status, '')) IN \
           ('pending', 'running', 'in_progress', 'streaming', 'queued', 'starting', 'waiting', 'requested') \
         ORDER BY ti.turn_item_id ASC LIMIT ?1"
    );
    collect_rows(
        conn,
        &sql,
        rusqlite::params![i64::try_from(limit).unwrap_or(i64::MAX)],
        row_to_turn_item,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DB: AtomicU64 = AtomicU64::new(1);
    const T: i64 = 1_700_000_000_000;
    const TEST_SALT: &[u8] = b"unit-test-salt";

    const SCHEMA: &str = "
        CREATE TABLE orchestration_v2_projection_threads (
            thread_id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL DEFAULT 'project-1',
            title TEXT,
            default_provider TEXT,
            active_provider_thread_id TEXT,
            created_at TEXT,
            updated_at TEXT,
            archived_at TEXT,
            deleted_at TEXT,
            payload_json TEXT NOT NULL DEFAULT '{}'
        );
        CREATE TABLE orchestration_v2_projection_provider_threads (
            provider_thread_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            owner_node_id TEXT,
            provider TEXT,
            provider_session_id TEXT,
            status TEXT,
            first_run_ordinal INTEGER,
            last_run_ordinal INTEGER,
            updated_at TEXT,
            payload_json TEXT NOT NULL DEFAULT '{}',
            driver TEXT,
            provider_instance_id TEXT
        );
        CREATE TABLE orchestration_v2_projection_provider_sessions (
            provider_session_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            provider TEXT,
            status TEXT,
            model TEXT,
            updated_at TEXT,
            payload_json TEXT NOT NULL DEFAULT '{}',
            driver TEXT,
            provider_instance_id TEXT
        );
        CREATE TABLE orchestration_v2_projection_runs (
            run_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL DEFAULT 0,
            provider TEXT,
            provider_thread_id TEXT,
            status TEXT,
            requested_at TEXT,
            completed_at TEXT,
            payload_json TEXT NOT NULL DEFAULT '{}',
            provider_instance_id TEXT
        );
        CREATE TABLE orchestration_v2_projection_run_attempts (
            attempt_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            run_id TEXT NOT NULL,
            attempt_ordinal INTEGER NOT NULL DEFAULT 0,
            root_node_id TEXT,
            provider TEXT,
            provider_thread_id TEXT,
            provider_turn_id TEXT,
            status TEXT,
            payload_json TEXT NOT NULL DEFAULT '{}',
            provider_instance_id TEXT
        );
        CREATE TABLE orchestration_v2_projection_messages (
            message_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            run_id TEXT,
            node_id TEXT,
            role TEXT,
            streaming INTEGER NOT NULL DEFAULT 0,
            created_at TEXT,
            updated_at TEXT,
            payload_json TEXT NOT NULL DEFAULT '{}',
            search_text TEXT
        );
        CREATE TABLE orchestration_v2_projection_turn_items (
            turn_item_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            run_id TEXT,
            node_id TEXT,
            provider_thread_id TEXT,
            provider_turn_id TEXT,
            parent_item_id TEXT,
            ordinal INTEGER NOT NULL DEFAULT 0,
            type TEXT,
            status TEXT,
            updated_at TEXT,
            payload_json TEXT NOT NULL DEFAULT '{}'
        );
        CREATE TABLE orchestration_v2_projection_metadata (
            projection_name TEXT PRIMARY KEY,
            schema_version INTEGER NOT NULL,
            last_sequence INTEGER,
            updated_at TEXT
        );
    ";

    fn iso_ms(ms: i64) -> String {
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
            .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            .expect("valid epoch ms")
    }

    struct TestDb {
        path: PathBuf,
        conn: Option<Connection>,
        iso_timestamps: bool,
    }

    impl TestDb {
        fn new() -> Self {
            Self::with_schema(SCHEMA.to_string(), true)
        }

        #[allow(dead_code)]
        fn new_legacy_integer() -> Self {
            Self::with_schema(SCHEMA.replace("_at TEXT", "_at INTEGER"), false)
        }

        fn with_schema(schema: String, iso_timestamps: bool) -> Self {
            let id = NEXT_DB.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "gestalt_shadow_t3_test_{}_{}.db",
                std::process::id(),
                id
            ));
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(path.with_extension("db-wal"));
            let _ = std::fs::remove_file(path.with_extension("db-shm"));
            let conn = Connection::open(&path).expect("open temp db");
            conn.execute_batch(&schema).expect("create schema");
            let meta_ts = if iso_timestamps {
                rusqlite::types::Value::Text(iso_ms(0))
            } else {
                rusqlite::types::Value::Integer(0)
            };
            conn.execute(
                "INSERT INTO orchestration_v2_projection_metadata \
                 (projection_name, schema_version, last_sequence, updated_at) \
                 VALUES ('orchestration_v2_projection_threads', 1, 1, ?1)",
                rusqlite::params![meta_ts],
            )
            .expect("insert metadata");
            Self {
                path,
                conn: Some(conn),
                iso_timestamps,
            }
        }

        fn new_wal() -> Self {
            let db = Self::new();
            db.conn()
                .execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
                .expect("enable wal");
            db
        }

        fn ts(&self, ms: i64) -> rusqlite::types::Value {
            if self.iso_timestamps {
                rusqlite::types::Value::Text(iso_ms(ms))
            } else {
                rusqlite::types::Value::Integer(ms)
            }
        }

        fn opt_ts(&self, ms: Option<i64>) -> rusqlite::types::Value {
            match ms {
                Some(ms) => self.ts(ms),
                None => rusqlite::types::Value::Null,
            }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn path_string(&self) -> String {
            self.path.to_string_lossy().to_string()
        }

        fn conn(&self) -> &Connection {
            match &self.conn {
                Some(c) => c,
                None => panic!("test connection closed"),
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn insert_thread(
            &self,
            id: &str,
            provider: Option<&str>,
            created: i64,
            updated: i64,
            archived: Option<i64>,
            deleted: Option<i64>,
        ) {
            self.conn()
                .execute(
                    "INSERT INTO orchestration_v2_projection_threads \
                     (thread_id, title, default_provider, created_at, updated_at, archived_at, deleted_at) \
                     VALUES (?1, 'title-secret', ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![
                        id,
                        provider,
                        self.ts(created),
                        self.ts(updated),
                        self.opt_ts(archived),
                        self.opt_ts(deleted)
                    ],
                )
                .expect("insert thread");
        }

        fn update_thread_archive(
            &self,
            id: &str,
            archived: Option<i64>,
            deleted: Option<i64>,
            updated: i64,
        ) {
            self.conn()
                .execute(
                    "UPDATE orchestration_v2_projection_threads \
                     SET archived_at = ?2, deleted_at = ?3, updated_at = ?4 WHERE thread_id = ?1",
                    rusqlite::params![
                        id,
                        self.opt_ts(archived),
                        self.opt_ts(deleted),
                        self.ts(updated)
                    ],
                )
                .expect("update thread");
        }

        #[allow(clippy::too_many_arguments)]
        fn insert_provider_thread(
            &self,
            id: &str,
            thread_id: &str,
            provider: &str,
            status: &str,
            updated: i64,
            payload: &str,
        ) {
            self.conn()
                .execute(
                    "INSERT INTO orchestration_v2_projection_provider_threads \
                     (provider_thread_id, thread_id, provider, provider_session_id, status, updated_at, payload_json) \
                     VALUES (?1, ?2, ?3, ?1, ?4, ?5, ?6)",
                    rusqlite::params![
                        id,
                        thread_id,
                        provider,
                        status,
                        self.ts(updated),
                        payload
                    ],
                )
                .expect("insert provider thread");
        }

        fn insert_provider_session(
            &self,
            id: &str,
            thread_id: &str,
            provider: &str,
            model: Option<&str>,
            updated: i64,
        ) {
            self.conn()
                .execute(
                    "INSERT INTO orchestration_v2_projection_provider_sessions \
                     (provider_session_id, thread_id, provider, status, model, updated_at) \
                     VALUES (?1, ?2, ?3, 'running', ?4, ?5)",
                    rusqlite::params![id, thread_id, provider, model, self.ts(updated)],
                )
                .expect("insert provider session");
        }

        #[allow(clippy::too_many_arguments)]
        fn insert_run(
            &self,
            id: &str,
            thread_id: &str,
            provider: &str,
            provider_thread_id: Option<&str>,
            status: &str,
            requested: i64,
            completed: Option<i64>,
        ) {
            self.conn()
                .execute(
                    "INSERT INTO orchestration_v2_projection_runs \
                     (run_id, thread_id, provider, provider_thread_id, status, requested_at, completed_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    rusqlite::params![
                        id,
                        thread_id,
                        provider,
                        provider_thread_id,
                        status,
                        self.ts(requested),
                        self.opt_ts(completed)
                    ],
                )
                .expect("insert run");
        }

        fn update_run(&self, id: &str, status: &str, completed: Option<i64>) {
            self.conn()
                .execute(
                    "UPDATE orchestration_v2_projection_runs \
                     SET status = ?2, completed_at = ?3 WHERE run_id = ?1",
                    rusqlite::params![id, status, self.opt_ts(completed)],
                )
                .expect("update run");
        }

        #[allow(clippy::too_many_arguments)]
        fn insert_attempt(
            &self,
            attempt_id: &str,
            thread_id: &str,
            run_id: &str,
            attempt_ordinal: i64,
            provider: &str,
            provider_thread_id: &str,
            payload: &str,
        ) {
            self.conn()
                .execute(
                    "INSERT INTO orchestration_v2_projection_run_attempts \
                     (attempt_id, thread_id, run_id, attempt_ordinal, provider, provider_thread_id, payload_json) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    rusqlite::params![
                        attempt_id,
                        thread_id,
                        run_id,
                        attempt_ordinal,
                        provider,
                        provider_thread_id,
                        payload
                    ],
                )
                .expect("insert attempt");
        }

        #[allow(clippy::too_many_arguments)]
        fn insert_message(
            &self,
            id: &str,
            thread_id: &str,
            run_id: Option<&str>,
            role: &str,
            streaming: bool,
            created: i64,
            updated: i64,
        ) {
            self.conn()
                .execute(
                    "INSERT INTO orchestration_v2_projection_messages \
                     (message_id, thread_id, run_id, role, streaming, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    rusqlite::params![
                        id,
                        thread_id,
                        run_id,
                        role,
                        i64::from(streaming),
                        self.ts(created),
                        self.ts(updated)
                    ],
                )
                .expect("insert message");
        }

        fn set_message_streaming(&self, id: &str, streaming: bool) {
            self.conn()
                .execute(
                    "UPDATE orchestration_v2_projection_messages \
                     SET streaming = ?2 WHERE message_id = ?1",
                    rusqlite::params![id, i64::from(streaming)],
                )
                .expect("update message streaming");
        }

        #[allow(clippy::too_many_arguments)]
        fn insert_turn_item(
            &self,
            id: &str,
            thread_id: &str,
            run_id: Option<&str>,
            provider_thread_id: Option<&str>,
            item_type: &str,
            status: &str,
            updated: i64,
        ) {
            self.conn()
                .execute(
                    "INSERT INTO orchestration_v2_projection_turn_items \
                     (turn_item_id, thread_id, run_id, provider_thread_id, type, status, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    rusqlite::params![
                        id,
                        thread_id,
                        run_id,
                        provider_thread_id,
                        item_type,
                        status,
                        self.ts(updated)
                    ],
                )
                .expect("insert turn item");
        }

        fn update_turn_item(&self, id: &str, status: &str, updated: i64) {
            self.conn()
                .execute(
                    "UPDATE orchestration_v2_projection_turn_items \
                     SET status = ?2, updated_at = ?3 WHERE turn_item_id = ?1",
                    rusqlite::params![id, status, self.ts(updated)],
                )
                .expect("update turn item");
        }
    }

    impl Drop for TestDb {
        fn drop(&mut self) {
            self.conn.take();
            let _ = std::fs::remove_file(&self.path);
            let _ = std::fs::remove_file(PathBuf::from(format!("{}-wal", self.path.display())));
            let _ = std::fs::remove_file(PathBuf::from(format!("{}-shm", self.path.display())));
        }
    }

    fn test_config() -> SqliteShadowConfig {
        let mut config = SqliteShadowConfig {
            busy_timeout_ms: 150,
            active_within_secs: 900,
            overlap_secs: 120,
            max_rows_per_poll: 500,
            ..Default::default()
        };
        config.delivery.activity_window_secs = 60;
        config
    }

    fn source_for(db: &TestDb, config: &SqliteShadowConfig) -> T3Source {
        let source = SqliteSourceConfig {
            name: "t3-test".to_string(),
            adapter: "t3".to_string(),
            path: db.path_string(),
            enabled: true,
        };
        T3Source::new(&source, config)
            .expect("open t3 source")
            .with_pseudonym_salt(TEST_SALT)
            .with_project("test-project")
    }

    fn bootstrap_empty(source: &mut T3Source, now_ms: i64) -> T3Cursor {
        let page = source
            .poll(&T3Cursor::default(), &PollLimits::new(100), now_ms)
            .expect("bootstrap poll");
        assert!(!page.has_more);
        assert!(page.cursor.initialized);
        page.cursor
    }

    fn count_type(events: &[ShadowEvent], event_type: &str) -> usize {
        events
            .iter()
            .filter(|event| event.event_type == event_type)
            .count()
    }

    fn serialized_events(events: &[ShadowEvent]) -> String {
        let mut out = String::new();
        for event in events {
            out.push_str(&serde_json::to_string(event).expect("serialize event"));
            out.push_str(
                &serde_json::to_string(&event.to_bus_event()).expect("serialize bus event"),
            );
        }
        out
    }

    fn meta_i64(event: &ShadowEvent, key: &str) -> Option<i64> {
        event.metadata.get(key).and_then(Value::as_i64)
    }

    fn meta_str<'a>(event: &'a ShadowEvent, key: &str) -> Option<&'a str> {
        event.metadata.get(key).and_then(Value::as_str)
    }

    #[test]
    fn incompatible_schema_is_typed_error() {
        let id = NEXT_DB.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "gestalt_shadow_t3_incompat_{}_{}.db",
            std::process::id(),
            id
        ));
        let _ = std::fs::remove_file(&path);
        let conn = Connection::open(&path).expect("open temp db");
        conn.execute_batch("CREATE TABLE unrelated (id TEXT PRIMARY KEY);")
            .expect("create schema");
        drop(conn);

        let config = test_config();
        let source_config = SqliteSourceConfig {
            name: "t3-test".to_string(),
            adapter: "t3".to_string(),
            path: path.to_string_lossy().to_string(),
            enabled: true,
        };
        let err = match T3Source::new(&source_config, &config) {
            Ok(_) => panic!("expected incompatible schema error"),
            Err(err) => err,
        };
        assert!(matches!(err, ShadowSourceError::IncompatibleSchema(_)));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn projection_version_or_sequence_change_is_typed_error() {
        let db = TestDb::new();
        let config = test_config();
        let mut source = source_for(&db, &config);
        let cursor = bootstrap_empty(&mut source, T + 2_000_000);

        db.conn()
            .execute(
                "UPDATE orchestration_v2_projection_metadata SET schema_version = 2",
                [],
            )
            .expect("bump projection version");
        let err = match source.poll(&cursor, &PollLimits::new(10), T + 2_000_100) {
            Ok(_) => panic!("expected version change error"),
            Err(err) => err,
        };
        assert!(matches!(err, ShadowSourceError::IncompatibleSchema(_)));

        db.conn()
            .execute(
                "UPDATE orchestration_v2_projection_metadata SET schema_version = 1, last_sequence = 0",
                [],
            )
            .expect("regress sequence");
        let err = match source.poll(&cursor, &PollLimits::new(10), T + 2_000_200) {
            Ok(_) => panic!("expected sequence regression error"),
            Err(err) => err,
        };
        assert!(matches!(err, ShadowSourceError::IncompatibleSchema(_)));

        let mut bad = cursor.clone();
        bad.schema_version = 99;
        let json = serde_json::to_string(&bad).expect("serialize bad cursor");
        let err = T3Cursor::from_json(&json).expect_err("reject cursor schema");
        assert!(matches!(err, ShadowSourceError::InvalidCursor(_)));
    }

    #[test]
    fn wal_database_with_concurrent_writer_polls_without_failure() {
        let db = TestDb::new_wal();
        let now = T + 1_000_000;
        db.insert_thread("thread-wal", Some("antigravity"), T, T, None, None);
        let config = test_config();
        let mut source = source_for(&db, &config);
        let mut cursor = bootstrap_empty(&mut source, now);

        let writer_path = db.path().to_path_buf();
        let writer = std::thread::spawn(move || {
            let conn = Connection::open(writer_path).expect("open writer");
            conn.busy_timeout(std::time::Duration::from_millis(1000))
                .expect("writer busy timeout");
            for i in 0..5 {
                let ts = now + 1_000 + i * 10;
                conn.execute(
                    "INSERT INTO orchestration_v2_projection_messages \
                     (message_id, thread_id, run_id, role, streaming, created_at, updated_at) \
                     VALUES (?1, 'thread-wal', NULL, 'user', 0, ?2, ?2)",
                    rusqlite::params![format!("msg-wal-{i}"), iso_ms(ts)],
                )
                .expect("writer insert");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });

        let mut all_events = Vec::new();
        for _ in 0..8 {
            let page = source
                .poll(&cursor, &PollLimits::new(3), now + 1_000)
                .expect("poll during concurrent writer");
            all_events.extend(page.events);
            cursor = page.cursor;
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
        writer.join().expect("writer join");
        for _ in 0..8 {
            let page = source
                .poll(&cursor, &PollLimits::new(3), now + 2_000)
                .expect("drain poll");
            let has_more = page.has_more;
            all_events.extend(page.events);
            cursor = page.cursor;
            if !has_more {
                break;
            }
        }
        let total_users: i64 = all_events
            .iter()
            .filter(|event| event.event_type == "session_activity")
            .filter_map(|event| meta_i64(event, "user_messages"))
            .sum();
        assert_eq!(total_users, 5);
    }

    #[test]
    fn bootstrap_active_only_emits_consolidated_signals_no_backfill() {
        let db = TestDb::new();
        db.insert_thread(
            "thread-old",
            Some("antigravity"),
            T - 10_000_000,
            T - 10_000_000,
            None,
            None,
        );
        db.insert_run(
            "run-old",
            "thread-old",
            "antigravity",
            None,
            "completed",
            T - 10_000_000,
            Some(T - 9_999_000),
        );
        db.insert_message(
            "msg-old",
            "thread-old",
            Some("run-old"),
            "assistant",
            false,
            T - 10_000_000,
            T - 10_000_000,
        );
        db.insert_thread("thread-active", Some("antigravity"), T, T, None, None);
        db.insert_run(
            "run-active",
            "thread-active",
            "antigravity",
            None,
            "running",
            T,
            None,
        );

        let config = test_config();
        let mut source = source_for(&db, &config);
        let page = source
            .poll(&T3Cursor::default(), &PollLimits::new(100), T)
            .expect("bootstrap poll");
        assert!(page.cursor.initialized);
        assert!(!page.has_more);
        assert_eq!(page.events.len(), 2);
        assert_eq!(count_type(&page.events, "session_resumed"), 1);
        assert_eq!(count_type(&page.events, "run_started"), 1);
        for event in &page.events {
            assert_eq!(
                event.metadata.get("bootstrap").and_then(Value::as_bool),
                Some(true)
            );
            assert_eq!(meta_str(event, "host"), Some("t3"));
            assert_eq!(meta_str(event, "provider"), Some("antigravity"));
            assert_ne!(event.state, "Success");
            assert_ne!(event.state, "Crashed");
        }
        let serialized = serialized_events(&page.events);
        for needle in [
            "thread-old",
            "run-old",
            "msg-old",
            "thread-active",
            "run-active",
        ] {
            assert!(!serialized.contains(needle), "leaked raw id {needle}");
        }

        let next = source
            .poll(&page.cursor, &PollLimits::new(100), T + 100)
            .expect("idle poll");
        assert!(next.events.is_empty());
    }

    #[test]
    fn run_transitions_emit_once_and_failed_is_prioritized() {
        let db = TestDb::new();
        let config = test_config();
        let mut source = source_for(&db, &config);
        let mut cursor = bootstrap_empty(&mut source, T);

        db.insert_thread("thread-run", Some("antigravity"), T + 1, T + 1, None, None);
        db.insert_provider_session(
            "ps-run",
            "thread-run",
            "antigravity",
            Some("claude-sonnet-4-5"),
            T + 1,
        );
        db.insert_run(
            "run-1",
            "thread-run",
            "antigravity",
            None,
            "running",
            T + 10,
            None,
        );
        let page = source
            .poll(&cursor, &PollLimits::new(100), T + 1_000)
            .expect("poll start");
        cursor = page.cursor;
        assert_eq!(count_type(&page.events, "run_started"), 1);
        let started = page
            .events
            .iter()
            .find(|event| event.event_type == "run_started")
            .expect("run started event");
        assert_eq!(started.state, "Running");
        assert_eq!(meta_str(started, "host"), Some("t3"));
        assert_eq!(meta_str(started, "transport"), Some("sqlite"));
        assert_eq!(meta_i64(started, "schema_version"), Some(2));
        assert_eq!(meta_str(started, "provider"), Some("antigravity"));
        assert!(meta_str(started, "thread_alias").is_some());
        assert!(meta_str(started, "run_alias").is_some());
        assert_eq!(
            started.metadata.get("bootstrap").and_then(Value::as_bool),
            Some(false)
        );
        assert!(started.summary.contains("claude-sonnet-4-5"));

        db.update_run("run-1", "completed", Some(T + 20));
        let page = source
            .poll(&cursor, &PollLimits::new(100), T + 2_000)
            .expect("poll completion");
        cursor = page.cursor;
        assert_eq!(count_type(&page.events, "run_started"), 0);
        assert_eq!(count_type(&page.events, "run_finished"), 1);
        assert_eq!(count_type(&page.events, "run_failed"), 0);
        let finished = page
            .events
            .iter()
            .find(|event| event.event_type == "run_finished")
            .expect("run finished event");
        assert_eq!(finished.state, "Pending");
        assert_eq!(meta_str(finished, "outcome"), Some("succeeded"));
        let retry = source
            .poll(&cursor, &PollLimits::new(100), T + 2_100)
            .expect("poll idle");
        cursor = retry.cursor;
        assert_eq!(count_type(&retry.events, "run_finished"), 0);

        db.insert_run(
            "run-2",
            "thread-run",
            "antigravity",
            None,
            "running",
            T + 30,
            None,
        );
        let page = source
            .poll(&cursor, &PollLimits::new(100), T + 3_000)
            .expect("poll run-2 start");
        cursor = page.cursor;
        assert_eq!(count_type(&page.events, "run_started"), 1);

        db.update_run("run-2", "failed", Some(T + 40));
        let page = source
            .poll(&cursor, &PollLimits::new(100), T + 4_000)
            .expect("poll run-2 failed");
        cursor = page.cursor;
        assert_eq!(count_type(&page.events, "run_failed"), 1);
        assert_eq!(count_type(&page.events, "run_finished"), 0);
        let failed = page
            .events
            .iter()
            .find(|event| event.event_type == "run_failed")
            .expect("run failed event");
        assert_eq!(failed.state, "Pending");
        assert_eq!(meta_str(failed, "outcome"), Some("failed"));
        assert!(failed.summary.contains("failed"));
        let retry = source
            .poll(&cursor, &PollLimits::new(100), T + 4_100)
            .expect("poll idle after failed");
        cursor = retry.cursor;
        assert_eq!(count_type(&retry.events, "run_failed"), 0);

        db.insert_run(
            "run-3",
            "thread-run",
            "antigravity",
            None,
            "failed",
            T + 50,
            Some(T + 50),
        );
        let page = source
            .poll(&cursor, &PollLimits::new(100), T + 5_000)
            .expect("poll unseen failed run");
        assert_eq!(count_type(&page.events, "run_failed"), 1);
        assert_eq!(count_type(&page.events, "run_started"), 0);
    }

    #[test]
    fn streaming_messages_and_tool_items_are_aggregated_once() {
        let db = TestDb::new();
        let config = test_config();
        let mut source = source_for(&db, &config);
        let mut cursor = bootstrap_empty(&mut source, T);

        db.insert_thread("thread-msg", Some("antigravity"), T + 1, T + 1, None, None);
        db.insert_provider_session("ps-msg", "thread-msg", "antigravity", Some("gpt-5"), T + 1);
        db.insert_run(
            "run-m",
            "thread-msg",
            "antigravity",
            None,
            "running",
            T + 1,
            None,
        );
        db.insert_message(
            "msg-stream",
            "thread-msg",
            Some("run-m"),
            "assistant",
            true,
            T + 10,
            T + 10,
        );
        let page = source
            .poll(&cursor, &PollLimits::new(100), T + 100)
            .expect("poll streaming");
        cursor = page.cursor;
        assert_eq!(count_type(&page.events, "session_activity"), 0);
        assert!(cursor.open_messages.contains_key("msg-stream"));
        assert!(!cursor.seen_messages.contains_key("msg-stream"));

        db.set_message_streaming("msg-stream", false);
        db.insert_message(
            "msg-user",
            "thread-msg",
            Some("run-m"),
            "user",
            false,
            T + 12,
            T + 12,
        );
        db.insert_turn_item(
            "tool-1",
            "thread-msg",
            Some("run-m"),
            None,
            "tool_call",
            "completed",
            T + 13,
        );
        db.insert_turn_item(
            "tool-2",
            "thread-msg",
            Some("run-m"),
            None,
            "tool",
            "failed",
            T + 14,
        );
        db.insert_turn_item(
            "tool-3",
            "thread-msg",
            Some("run-m"),
            None,
            "tool_call",
            "running",
            T + 15,
        );
        let page = source
            .poll(&cursor, &PollLimits::new(200), T + 200)
            .expect("poll finalized");
        cursor = page.cursor;
        let activities: Vec<&ShadowEvent> = page
            .events
            .iter()
            .filter(|event| event.event_type == "session_activity")
            .collect();
        assert_eq!(activities.len(), 1);
        let activity = activities[0];
        assert_eq!(meta_i64(activity, "user_messages"), Some(1));
        assert_eq!(meta_i64(activity, "assistant_messages"), Some(1));
        assert_eq!(meta_i64(activity, "messages"), Some(2));
        assert_eq!(meta_i64(activity, "tool_calls"), Some(2));
        assert_eq!(meta_i64(activity, "tool_failures"), Some(1));
        assert_eq!(meta_i64(activity, "window_secs"), Some(60));
        assert_eq!(meta_str(activity, "provider"), Some("antigravity"));
        assert!(meta_str(activity, "run_alias").is_some());
        assert!(cursor.open_turn_items.contains_key("tool-3"));
        assert!(cursor.open_messages.is_empty());

        let retry = source
            .poll(&cursor, &PollLimits::new(200), T + 210)
            .expect("poll retry");
        cursor = retry.cursor;
        assert_eq!(count_type(&retry.events, "session_activity"), 0);

        db.update_turn_item("tool-3", "completed", T + 20);
        let page = source
            .poll(&cursor, &PollLimits::new(200), T + 300)
            .expect("poll tool-3 terminal");
        cursor = page.cursor;
        let activities: Vec<&ShadowEvent> = page
            .events
            .iter()
            .filter(|event| event.event_type == "session_activity")
            .collect();
        assert_eq!(activities.len(), 1);
        assert_eq!(meta_i64(activities[0], "user_messages"), Some(0));
        assert_eq!(meta_i64(activities[0], "assistant_messages"), Some(0));
        assert_eq!(meta_i64(activities[0], "tool_calls"), Some(1));
        assert_eq!(meta_i64(activities[0], "tool_failures"), Some(0));

        let again = source
            .poll(&cursor, &PollLimits::new(200), T + 310)
            .expect("poll no duplicate");
        assert_eq!(count_type(&again.events, "session_activity"), 0);
    }

    #[test]
    fn opencode_provider_is_excluded_by_default_and_correlates_when_enabled() {
        let db = TestDb::new();
        let config = test_config();
        let mut default_source = source_for(&db, &config);
        let bootstrap_cursor = bootstrap_empty(&mut default_source, T);

        db.insert_thread("thread-oc", Some("opencode"), T + 1, T + 1, None, None);
        db.conn()
            .execute(
                "UPDATE orchestration_v2_projection_threads \
                 SET active_provider_thread_id = 'pt-oc' WHERE thread_id = 'thread-oc'",
                [],
            )
            .expect("set active provider thread");
        db.insert_provider_thread(
            "pt-oc",
            "thread-oc",
            "opencode",
            "running",
            T + 1,
            r#"{"nativeThreadRef":{"nativeId":"ses_native_123"},"prompt":"SECRET_PROMPT"}"#,
        );
        db.insert_run(
            "run-oc",
            "thread-oc",
            "opencode",
            Some("pt-oc"),
            "running",
            T + 2,
            None,
        );
        db.insert_message(
            "msg-oc",
            "thread-oc",
            Some("run-oc"),
            "assistant",
            false,
            T + 3,
            T + 3,
        );

        let excluded = default_source
            .poll(&bootstrap_cursor, &PollLimits::new(100), T + 1_000)
            .expect("poll default excluded");
        assert!(excluded.events.is_empty());
        assert!(excluded.cursor.messages_scan.wm_ms >= T + 3);

        let mut inclusive_source = source_for(&db, &config).with_include_opencode(true);
        assert!(inclusive_source.include_opencode());
        let included = inclusive_source
            .poll(&bootstrap_cursor, &PollLimits::new(100), T + 1_000)
            .expect("poll include opencode");
        assert_eq!(count_type(&included.events, "session_resumed"), 1);
        assert_eq!(count_type(&included.events, "run_started"), 1);
        assert_eq!(count_type(&included.events, "session_activity"), 1);
        let expected_alias = pseudonymize_session_id(TEST_SALT, "ses_native_123");
        let started = included
            .events
            .iter()
            .find(|event| event.event_type == "run_started")
            .expect("run_started included");
        assert_eq!(meta_str(started, "provider"), Some("opencode"));
        assert_eq!(
            meta_str(started, "opencode_session_alias"),
            Some(expected_alias.as_str())
        );
        let serialized = serialized_events(&included.events);
        for needle in [
            "ses_native_123",
            "pt-oc",
            "thread-oc",
            "run-oc",
            "msg-oc",
            "SECRET_PROMPT",
        ] {
            assert!(!serialized.contains(needle), "leaked {needle}");
        }
    }

    #[test]
    fn distinct_event_ids_cursor_roundtrip_and_retry_are_idempotent() {
        let db = TestDb::new();
        let config = test_config();
        let mut source = source_for(&db, &config);
        let cursor = bootstrap_empty(&mut source, T + 2_000_000);

        db.insert_thread("thread-a", Some("antigravity"), T + 1, T + 1, None, None);
        db.insert_thread("thread-b", Some("antigravity"), T + 1, T + 1, None, None);
        let first = source
            .poll(&cursor, &PollLimits::new(50), T + 2_000_100)
            .expect("poll two threads");
        assert_eq!(count_type(&first.events, "session_resumed"), 2);
        let ids: std::collections::BTreeSet<&str> = first
            .events
            .iter()
            .map(|event| event.event_id.as_str())
            .collect();
        assert_eq!(ids.len(), 2);

        let retry_same_cursor = source
            .poll(&cursor, &PollLimits::new(50), T + 2_000_100)
            .expect("retry same cursor");
        assert_eq!(retry_same_cursor.events, first.events);
        assert_eq!(retry_same_cursor.cursor, first.cursor);

        let json = first.cursor.to_json().expect("cursor to json");
        let parsed = T3Cursor::from_json(&json).expect("cursor from json");
        assert_eq!(parsed, first.cursor);
        assert_eq!(parsed.to_json().expect("cursor reserialize"), json);

        let next = source
            .poll(&parsed, &PollLimits::new(50), T + 2_000_200)
            .expect("poll advanced cursor");
        assert!(next.events.is_empty());
    }

    #[test]
    fn thread_archived_and_resumed_transitions_emit_once() {
        let db = TestDb::new();
        let config = test_config();
        let mut source = source_for(&db, &config);
        let mut cursor = bootstrap_empty(&mut source, T);

        db.insert_thread("thread-arch", Some("antigravity"), T + 1, T + 1, None, None);
        let page = source
            .poll(&cursor, &PollLimits::new(50), T + 100)
            .expect("poll new thread");
        cursor = page.cursor;
        assert_eq!(count_type(&page.events, "session_resumed"), 1);

        db.update_thread_archive("thread-arch", Some(T + 5), None, T + 5);
        let page = source
            .poll(&cursor, &PollLimits::new(50), T + 200)
            .expect("poll archived");
        cursor = page.cursor;
        assert_eq!(count_type(&page.events, "session_archived"), 1);
        let archived = page
            .events
            .iter()
            .find(|event| event.event_type == "session_archived")
            .expect("archived event");
        assert_eq!(archived.state, "Pending");

        let retry = source
            .poll(&cursor, &PollLimits::new(50), T + 210)
            .expect("poll idle");
        cursor = retry.cursor;
        assert_eq!(count_type(&retry.events, "session_archived"), 0);

        db.update_thread_archive("thread-arch", None, None, T + 9);
        let page = source
            .poll(&cursor, &PollLimits::new(50), T + 300)
            .expect("poll unarchived");
        assert_eq!(count_type(&page.events, "session_resumed"), 1);
    }

    #[test]
    fn privacy_filters_content_and_bounds_sizes_and_sanitizes_model() {
        let db = TestDb::new();
        let config = test_config();
        let mut source = source_for(&db, &config);
        let cursor = bootstrap_empty(&mut source, T);

        db.insert_thread(
            "thread-privacy",
            Some("antigravity"),
            T + 1,
            T + 1,
            None,
            None,
        );
        db.conn()
            .execute(
                "UPDATE orchestration_v2_projection_threads \
                 SET title = 'TITLE_SECRET_TOKEN_123', \
                     payload_json = '{\"prompt\":\"PAYLOAD_SECRET_PROMPT\",\"path\":\"C:\\\\SECRET\\\\PATH\"}' \
                 WHERE thread_id = 'thread-privacy'",
                [],
            )
            .expect("poison thread content");
        db.insert_provider_session(
            "ps-privacy",
            "thread-privacy",
            "antigravity",
            Some("bad model /SECRET_PATH sk-TOKEN"),
            T + 1,
        );
        db.insert_run(
            "run-privacy",
            "thread-privacy",
            "antigravity",
            None,
            "running",
            T + 2,
            None,
        );
        db.insert_message(
            "msg-privacy",
            "thread-privacy",
            Some("run-privacy"),
            "assistant",
            false,
            T + 3,
            T + 3,
        );
        db.conn()
            .execute(
                "UPDATE orchestration_v2_projection_messages \
                 SET payload_json = '{\"content\":\"PAYLOAD_SECRET_2\",\"path\":\"C:\\\\SECRET\\\\PATH\"}', \
                     search_text = 'search_secret_sk-TOKEN' \
                 WHERE message_id = 'msg-privacy'",
                [],
            )
            .expect("poison message content");
        db.insert_turn_item(
            "ti-privacy",
            "thread-privacy",
            Some("run-privacy"),
            None,
            "tool_call",
            "failed",
            T + 4,
        );
        db.conn()
            .execute(
                "UPDATE orchestration_v2_projection_turn_items \
                 SET payload_json = '{\"args\":\"TOOL_ARGS_SECRET\",\"result\":\"TOOL_RESULT_SECRET\"}' \
                 WHERE turn_item_id = 'ti-privacy'",
                [],
            )
            .expect("poison tool content");

        let page = source
            .poll(&cursor, &PollLimits::new(100), T + 1_000)
            .expect("privacy poll");
        assert!(!page.events.is_empty());
        let serialized = serialized_events(&page.events);
        for needle in [
            "TITLE_SECRET_TOKEN_123",
            "PAYLOAD_SECRET_PROMPT",
            "PAYLOAD_SECRET_2",
            "SECRET_PATH",
            "sk-TOKEN",
            "search_secret",
            "TOOL_ARGS_SECRET",
            "TOOL_RESULT_SECRET",
            "C:\\\\SECRET",
            "thread-privacy",
            "run-privacy",
            "msg-privacy",
            "ti-privacy",
        ] {
            assert!(!serialized.contains(needle), "privacy leak: {needle}");
        }
        for event in &page.events {
            assert!(event.summary.chars().count() <= 240);
            let metadata_len = serde_json::to_string(&event.metadata)
                .expect("serialize metadata")
                .len();
            assert!(metadata_len <= 2048);
            let event_len = serde_json::to_string(event).expect("serialize event").len();
            assert!(event_len <= 4096);
            chrono::DateTime::parse_from_rfc3339(&event.ts).expect("rfc3339 ts");
            assert_eq!(meta_i64(event, "schema_version"), Some(2));
            assert_eq!(meta_str(event, "transport"), Some("sqlite"));
            assert_eq!(meta_str(event, "host"), Some("t3"));
            assert_eq!(meta_str(event, "provider"), Some("antigravity"));
            assert_eq!(meta_str(event, "model"), Some("unknown"));
            assert!(event
                .agent
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-'));
            assert_ne!(event.state, "Success");
            assert_ne!(event.state, "Crashed");
            assert!(event.to_bus_event().run_id.is_none());
        }
    }

    #[test]
    fn bootstrap_and_incremental_pagination_respect_limits_without_duplicates() {
        let db = TestDb::new();
        for index in 0..3 {
            let id = format!("thread-active-{index}");
            db.insert_thread(&id, Some("antigravity"), T, T, None, None);
        }
        let config = test_config();
        let mut source = source_for(&db, &config);
        let limits = PollLimits::new(1);
        let mut cursor = T3Cursor::default();
        let mut bootstrap_events = Vec::new();
        let mut pages = 0;
        loop {
            let page = source
                .poll(&cursor, &limits, T)
                .expect("bootstrap page poll");
            pages += 1;
            assert!(page.rows_scanned <= 1);
            bootstrap_events.extend(page.events);
            let raw = page.cursor.to_json().expect("bootstrap cursor json");
            cursor = T3Cursor::from_json(&raw).expect("bootstrap cursor parse");
            if !page.has_more {
                break;
            }
            assert!(pages < 10);
        }
        assert_eq!(pages, 3);
        assert!(cursor.initialized);
        assert_eq!(bootstrap_events.len(), 3);
        let bootstrap_aliases: std::collections::BTreeSet<&str> = bootstrap_events
            .iter()
            .filter_map(|event| meta_str(event, "thread_alias"))
            .collect();
        assert_eq!(bootstrap_aliases.len(), 3);
        for event in &bootstrap_events {
            assert_eq!(
                event.metadata.get("bootstrap").and_then(Value::as_bool),
                Some(true)
            );
        }
        assert!(source
            .poll(&cursor, &limits, T + 10)
            .expect("idle after bootstrap")
            .events
            .is_empty());

        db.insert_thread("thread-pag", Some("antigravity"), T + 1, T + 1, None, None);
        db.insert_provider_session("ps-pag", "thread-pag", "antigravity", Some("gpt-5"), T + 1);
        for index in 0..5 {
            let run_id = format!("run-{index}");
            db.insert_run(
                &run_id,
                "thread-pag",
                "antigravity",
                None,
                "running",
                T + 10 + index,
                None,
            );
        }
        let limits = PollLimits::new(2);
        let mut incremental_events = Vec::new();
        let mut pages = 0;
        loop {
            let page = source
                .poll(&cursor, &limits, T + 1_000)
                .expect("incremental page poll");
            pages += 1;
            assert!(page.rows_scanned <= 2);
            incremental_events.extend(page.events);
            let raw = page.cursor.to_json().expect("incremental cursor json");
            cursor = T3Cursor::from_json(&raw).expect("incremental cursor parse");
            if !page.has_more {
                break;
            }
            assert!(pages < 20);
        }
        assert!(pages > 1);
        assert_eq!(count_type(&incremental_events, "run_started"), 5);
        assert_eq!(count_type(&incremental_events, "session_resumed"), 1);
        let run_aliases: std::collections::BTreeSet<&str> = incremental_events
            .iter()
            .filter(|event| event.event_type == "run_started")
            .filter_map(|event| meta_str(event, "run_alias"))
            .collect();
        assert_eq!(run_aliases.len(), 5);
    }

    #[test]
    fn iso_text_timestamps_bootstrap_poll_cursors_and_event_ts() {
        let db = TestDb::new();
        let config = test_config();
        db.insert_thread(
            "thread-iso",
            Some("antigravity"),
            T + 1_000,
            T + 1_250,
            None,
            None,
        );
        db.insert_provider_thread(
            "pt-iso",
            "thread-iso",
            "antigravity",
            "running",
            T + 1_250,
            "{}",
        );
        db.insert_provider_session(
            "ps-iso",
            "thread-iso",
            "antigravity",
            Some("claude-sonnet-4-5"),
            T + 1_250,
        );
        db.insert_run(
            "run-iso",
            "thread-iso",
            "antigravity",
            None,
            "running",
            T + 1_200,
            None,
        );
        db.insert_message(
            "msg-iso",
            "thread-iso",
            Some("run-iso"),
            "user",
            false,
            T + 1_150,
            T + 1_200,
        );
        db.insert_turn_item(
            "ti-iso",
            "thread-iso",
            Some("run-iso"),
            None,
            "tool_call",
            "completed",
            T + 1_175,
        );

        let stored: String = db
            .conn()
            .query_row(
                "SELECT updated_at FROM orchestration_v2_projection_threads \
                 WHERE thread_id = 'thread-iso'",
                [],
                |row| row.get(0),
            )
            .expect("read stored thread timestamp");
        assert_eq!(stored, iso_ms(T + 1_250));
        assert!(stored.ends_with('Z'));
        assert!(stored.contains('.'));

        let mut source = source_for(&db, &config);
        let page = source
            .poll(&T3Cursor::default(), &PollLimits::new(100), T + 10_000)
            .expect("bootstrap poll must accept ISO-8601 TEXT timestamps");
        assert!(page.cursor.initialized);
        assert!(!page.has_more);
        assert_eq!(page.cursor.threads_scan.wm_ms, T + 1_250);
        assert_eq!(page.cursor.provider_threads_scan.wm_ms, T + 1_250);
        assert_eq!(page.cursor.provider_sessions_scan.wm_ms, T + 1_250);
        assert_eq!(page.cursor.runs_scan.wm_ms, T + 1_200);
        assert_eq!(page.cursor.messages_scan.wm_ms, T + 1_200);
        assert_eq!(page.cursor.turn_items_scan.wm_ms, T + 1_175);

        let resumed = page
            .events
            .iter()
            .find(|event| event.event_type == "session_resumed")
            .expect("bootstrap session_resumed event");
        assert_eq!(resumed.ts, iso_ms(T + 1_250));
        chrono::DateTime::parse_from_rfc3339(&resumed.ts).expect("rfc3339 session_resumed ts");
        let started = page
            .events
            .iter()
            .find(|event| event.event_type == "run_started")
            .expect("bootstrap run_started event");
        assert_eq!(started.ts, iso_ms(T + 1_200));
        chrono::DateTime::parse_from_rfc3339(&started.ts).expect("rfc3339 run_started ts");

        db.insert_message(
            "msg-iso-2",
            "thread-iso",
            Some("run-iso"),
            "assistant",
            false,
            T + 2_123,
            T + 2_456,
        );
        let page = source
            .poll(&page.cursor, &PollLimits::new(100), T + 10_100)
            .expect("incremental poll with ISO-8601 TEXT timestamps");
        assert_eq!(page.cursor.messages_scan.wm_ms, T + 2_456);
        let activity = page
            .events
            .iter()
            .find(|event| event.event_type == "session_activity")
            .expect("incremental session_activity event");
        assert_eq!(activity.ts, iso_ms(T + 2_123));
        chrono::DateTime::parse_from_rfc3339(&activity.ts).expect("rfc3339 activity ts");
    }

    #[test]
    fn null_and_malformed_iso_timestamps_do_not_error() {
        let db = TestDb::new();
        let config = test_config();
        {
            let conn = db.conn();
            conn.execute(
                "INSERT INTO orchestration_v2_projection_threads \
                 (thread_id, default_provider, created_at, updated_at, archived_at, deleted_at) \
                 VALUES ('thread-malformed', 'antigravity', '', 'not-a-timestamp', 'garbage', NULL)",
                [],
            )
            .expect("insert malformed thread");
            conn.execute(
                "INSERT INTO orchestration_v2_projection_threads \
                 (thread_id, default_provider, created_at, updated_at, archived_at, deleted_at) \
                 VALUES ('thread-null', 'antigravity', NULL, NULL, NULL, NULL)",
                [],
            )
            .expect("insert null thread");
            conn.execute(
                "INSERT INTO orchestration_v2_projection_provider_threads \
                 (provider_thread_id, thread_id, provider, status, updated_at) \
                 VALUES ('pt-bad', 'thread-malformed', 'antigravity', 'completed', 'bogus')",
                [],
            )
            .expect("insert malformed provider thread");
            conn.execute(
                "INSERT INTO orchestration_v2_projection_provider_sessions \
                 (provider_session_id, thread_id, provider, status, model, updated_at) \
                 VALUES ('ps-bad', 'thread-malformed', 'antigravity', 'running', 'gpt-5', '')",
                [],
            )
            .expect("insert malformed provider session");
            conn.execute(
                "INSERT INTO orchestration_v2_projection_runs \
                 (run_id, thread_id, provider, status, requested_at, completed_at) \
                 VALUES ('run-bad', 'thread-malformed', 'antigravity', 'running', '', NULL)",
                [],
            )
            .expect("insert malformed run");
            conn.execute(
                "INSERT INTO orchestration_v2_projection_messages \
                 (message_id, thread_id, role, streaming, created_at, updated_at) \
                 VALUES ('msg-bad', 'thread-malformed', 'user', 0, 'malformed', '')",
                [],
            )
            .expect("insert malformed message");
            conn.execute(
                "INSERT INTO orchestration_v2_projection_turn_items \
                 (turn_item_id, thread_id, type, status, updated_at) \
                 VALUES ('ti-bad', 'thread-malformed', 'tool_call', 'completed', 'nope')",
                [],
            )
            .expect("insert malformed turn item");

            let threads = query_threads_forward(conn, &KeyCursor::default(), 100)
                .expect("threads forward with malformed timestamps");
            assert_eq!(threads.len(), 2);
            for row in &threads {
                assert_eq!(row.created_at, 0);
                assert_eq!(row.updated_at, 0);
                assert_eq!(row.archived_at, None);
                assert_eq!(row.deleted_at, None);
            }

            let provider_threads = query_provider_threads_forward(conn, &KeyCursor::default(), 100)
                .expect("provider threads forward with malformed timestamps");
            assert_eq!(provider_threads.len(), 1);
            assert_eq!(provider_threads[0].updated_at, 0);

            let provider_sessions =
                query_provider_sessions_forward(conn, &KeyCursor::default(), 100)
                    .expect("provider sessions forward with malformed timestamps");
            assert_eq!(provider_sessions.len(), 1);
            assert_eq!(provider_sessions[0].updated_at, 0);

            let runs = query_runs_forward(conn, &KeyCursor::default(), 100)
                .expect("runs forward with malformed timestamps");
            assert_eq!(runs.len(), 1);
            assert_eq!(runs[0].requested_at, 0);
            assert_eq!(runs[0].completed_at, None);
            assert_eq!(runs[0].wm_ms(), 0);

            let messages = query_messages_forward(conn, &KeyCursor::default(), 100)
                .expect("messages forward with malformed timestamps");
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].created_at, 0);
            assert_eq!(messages[0].updated_at, 0);

            let turn_items = query_turn_items_forward(conn, &KeyCursor::default(), 100)
                .expect("turn items forward with malformed timestamps");
            assert_eq!(turn_items.len(), 1);
            assert_eq!(turn_items[0].updated_at, 0);

            assert_eq!(latest_thread_cursor(conn).expect("latest threads").wm_ms, 0);
            assert_eq!(
                latest_provider_thread_cursor(conn).expect("latest provider threads"),
                KeyCursor {
                    wm_ms: 0,
                    last_id: "pt-bad".to_string()
                }
            );
            assert_eq!(latest_run_cursor(conn).expect("latest runs").wm_ms, 0);
            assert_eq!(
                latest_message_cursor(conn).expect("latest messages").wm_ms,
                0
            );
            assert_eq!(
                latest_turn_item_cursor(conn)
                    .expect("latest turn items")
                    .wm_ms,
                0
            );
        }

        let mut source = source_for(&db, &config);
        let page = source
            .poll(&T3Cursor::default(), &PollLimits::new(100), T)
            .expect("poll with NULL/malformed timestamps");
        assert!(page.cursor.initialized);
        assert_eq!(count_type(&page.events, "session_archived"), 0);
        assert_eq!(count_type(&page.events, "session_resumed"), 1);
        assert_eq!(count_type(&page.events, "run_started"), 1);
        for event in &page.events {
            assert_eq!(event.ts, "1970-01-01T00:00:00.000Z");
            chrono::DateTime::parse_from_rfc3339(&event.ts).expect("rfc3339 zero ts");
        }
    }

    #[test]
    fn legacy_integer_epoch_ms_timestamps_are_supported() {
        let db = TestDb::new_legacy_integer();
        let config = test_config();
        db.insert_thread(
            "thread-int",
            Some("antigravity"),
            T + 100,
            T + 250,
            None,
            None,
        );
        db.insert_run(
            "run-int",
            "thread-int",
            "antigravity",
            None,
            "running",
            T + 200,
            None,
        );
        db.insert_message(
            "msg-int",
            "thread-int",
            Some("run-int"),
            "user",
            false,
            T + 150,
            T + 200,
        );

        let stored_type: String = db
            .conn()
            .query_row(
                "SELECT typeof(updated_at) FROM orchestration_v2_projection_threads \
                 WHERE thread_id = 'thread-int'",
                [],
                |row| row.get(0),
            )
            .expect("read legacy stored type");
        assert_eq!(stored_type, "integer");

        let mut source = source_for(&db, &config);
        let page = source
            .poll(&T3Cursor::default(), &PollLimits::new(100), T + 10_000)
            .expect("bootstrap poll must accept legacy integer epoch-ms timestamps");
        assert!(page.cursor.initialized);
        assert_eq!(page.cursor.threads_scan.wm_ms, T + 250);
        assert_eq!(page.cursor.runs_scan.wm_ms, T + 200);
        assert_eq!(page.cursor.messages_scan.wm_ms, T + 200);
        let resumed = page
            .events
            .iter()
            .find(|event| event.event_type == "session_resumed")
            .expect("legacy bootstrap session_resumed");
        assert_eq!(resumed.ts, iso_ms(T + 250));

        db.insert_message(
            "msg-int-2",
            "thread-int",
            Some("run-int"),
            "assistant",
            false,
            T + 333,
            T + 456,
        );
        let page = source
            .poll(&page.cursor, &PollLimits::new(100), T + 10_100)
            .expect("incremental poll with legacy integer epoch-ms timestamps");
        assert_eq!(page.cursor.messages_scan.wm_ms, T + 456);
        let activity = page
            .events
            .iter()
            .find(|event| event.event_type == "session_activity")
            .expect("legacy incremental session_activity");
        assert_eq!(activity.ts, iso_ms(T + 333));
    }

    #[test]
    fn iso_text_streaming_updates_and_run_lifecycle() {
        let db = TestDb::new();
        let config = test_config();
        let mut source = source_for(&db, &config);
        let mut cursor = bootstrap_empty(&mut source, T);

        db.insert_thread("thread-life", Some("antigravity"), T + 1, T + 1, None, None);
        db.insert_provider_session(
            "ps-life",
            "thread-life",
            "antigravity",
            Some("claude-sonnet-4-5"),
            T + 2,
        );
        db.insert_run(
            "run-life",
            "thread-life",
            "antigravity",
            None,
            "running",
            T + 10,
            None,
        );
        let page = source
            .poll(&cursor, &PollLimits::new(100), T + 1_000)
            .expect("poll run start with ISO text timestamps");
        cursor = page.cursor;
        assert_eq!(count_type(&page.events, "run_started"), 1);
        let started = page
            .events
            .iter()
            .find(|event| event.event_type == "run_started")
            .expect("run_started event");
        assert_eq!(started.ts, iso_ms(T + 10));

        db.insert_message(
            "msg-life",
            "thread-life",
            Some("run-life"),
            "assistant",
            true,
            T + 20,
            T + 20,
        );
        let page = source
            .poll(&cursor, &PollLimits::new(100), T + 2_000)
            .expect("poll streaming message with ISO text timestamps");
        cursor = page.cursor;
        assert_eq!(count_type(&page.events, "session_activity"), 0);
        assert!(cursor.open_messages.contains_key("msg-life"));
        assert_eq!(cursor.messages_scan.wm_ms, T + 20);

        db.set_message_streaming("msg-life", false);
        db.update_run("run-life", "completed", Some(T + 40));
        let page = source
            .poll(&cursor, &PollLimits::new(100), T + 3_000)
            .expect("poll finalized streaming message and completed run");
        cursor = page.cursor;
        assert_eq!(count_type(&page.events, "run_finished"), 1);
        let finished = page
            .events
            .iter()
            .find(|event| event.event_type == "run_finished")
            .expect("run_finished event");
        assert_eq!(finished.ts, iso_ms(T + 40));
        assert_eq!(cursor.runs_scan.wm_ms, T + 40);
        assert!(cursor.open_messages.is_empty());
        let activity = page
            .events
            .iter()
            .find(|event| event.event_type == "session_activity")
            .expect("finalized activity event");
        assert_eq!(activity.ts, iso_ms(T + 20));
    }
}
