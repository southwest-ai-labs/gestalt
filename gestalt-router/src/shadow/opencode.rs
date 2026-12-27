//! OpenCode SQLite shadow source.
//!
//! Read-only, deterministic cursor polling over `session_v2`,
//! `session_message` and `session_part`. No content columns are selected except
//! the controlled `json_extract(data, '$.state.status')` (and `$.name` where
//! explicitly noted) for tool parts.

use super::aggregate::{record_pending, window_start_ms, ActivityCounts};
use super::privacy::{
    build_event, pseudonymize_session_id, sanitize_model, sanitize_outcome, EventContext,
};
use super::sqlite_reader::{
    map_sqlite_error, validate_sqlite_path, ShadowSourceError, SqliteReader,
};
use super::{
    ShadowEvent, SqliteShadowConfig, SqliteSourceConfig, DEFAULT_PSEUDONYM_SALT_ENV,
    FALLBACK_PSEUDONYM_SALT,
};
use rusqlite::{OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

/// Cursor wire schema version.
pub const CURSOR_SCHEMA_VERSION: u32 = 1;

const ACTIVE_SESSION_COLUMNS: &str =
    "id, model, time_created, time_updated, time_busy, time_idle, time_archived, idle_outcome";
const MESSAGE_COLUMNS: &str = "id, session_id, type, time_created, time_updated";

/// Per-poll row budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollLimits {
    pub max_rows: usize,
}

impl PollLimits {
    /// Builds limits with at least one row of budget.
    pub fn new(max_rows: usize) -> Self {
        Self {
            max_rows: max_rows.max(1),
        }
    }
}

impl Default for PollLimits {
    fn default() -> Self {
        Self { max_rows: 500 }
    }
}

/// Keyset cursor for streams ordered by `(time_updated, id)`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeyCursor {
    pub wm_ms: i64,
    pub last_id: String,
}

/// Keyset cursor for `session_part` ordered by `(time_updated, message_id, ordinal)`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PartCursor {
    pub wm_ms: i64,
    pub last_message_id: String,
    pub last_ordinal: i64,
}

/// In-progress bootstrap state persisted in the cursor when active sessions
/// need multiple pages.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BootstrapProgress {
    pub bootstrap_ms: i64,
    pub active_after_id: String,
}

/// Tracked state for one session (keyed by native id inside the internal cursor).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionTrack {
    pub model: String,
    pub time_created: i64,
    pub time_updated: i64,
    pub time_busy: Option<i64>,
    pub time_idle: Option<i64>,
    pub idle_outcome: String,
    pub archived: bool,
    pub last_idle_event_ms: Option<i64>,
}

/// A tool part that has been seen non-terminal and must be reconciled later.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenTool {
    pub session_id: String,
    pub message_id: String,
    pub ordinal: i64,
    pub first_seen_ms: i64,
}

/// Serializable, deterministic polling cursor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenCodeCursor {
    #[serde(default = "default_cursor_schema")]
    pub schema_version: u32,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub initialized: bool,
    #[serde(default)]
    pub bootstrap_ms: Option<i64>,
    #[serde(default)]
    pub bootstrap: Option<BootstrapProgress>,
    #[serde(default)]
    pub sessions_scan: KeyCursor,
    #[serde(default)]
    pub messages_scan: KeyCursor,
    #[serde(default)]
    pub parts_scan: PartCursor,
    #[serde(default)]
    pub reconcile_sessions: Option<KeyCursor>,
    #[serde(default)]
    pub reconcile_messages: Option<KeyCursor>,
    #[serde(default)]
    pub reconcile_parts: Option<PartCursor>,
    #[serde(default)]
    pub sessions: BTreeMap<String, SessionTrack>,
    #[serde(default)]
    pub seen_messages: BTreeMap<String, i64>,
    #[serde(default)]
    pub seen_parts: BTreeMap<String, i64>,
    #[serde(default)]
    pub open_tools: BTreeMap<String, OpenTool>,
    #[serde(default)]
    pub pending_activity: BTreeMap<String, BTreeMap<i64, ActivityCounts>>,
    #[serde(default)]
    pub activity_seq: u64,
}

fn default_cursor_schema() -> u32 {
    CURSOR_SCHEMA_VERSION
}

impl Default for OpenCodeCursor {
    fn default() -> Self {
        Self {
            schema_version: CURSOR_SCHEMA_VERSION,
            generation: 0,
            initialized: false,
            bootstrap_ms: None,
            bootstrap: None,
            sessions_scan: KeyCursor::default(),
            messages_scan: KeyCursor::default(),
            parts_scan: PartCursor::default(),
            reconcile_sessions: None,
            reconcile_messages: None,
            reconcile_parts: None,
            sessions: BTreeMap::new(),
            seen_messages: BTreeMap::new(),
            seen_parts: BTreeMap::new(),
            open_tools: BTreeMap::new(),
            pending_activity: BTreeMap::new(),
            activity_seq: 0,
        }
    }
}

impl OpenCodeCursor {
    /// Serializes the cursor to deterministic JSON.
    pub fn to_json(&self) -> Result<String, ShadowSourceError> {
        serde_json::to_string(self)
            .map_err(|e| ShadowSourceError::InvalidCursor(format!("cursor serialization: {e}")))
    }

    /// Parses a cursor from JSON, validating its schema version.
    pub fn from_json(raw: &str) -> Result<Self, ShadowSourceError> {
        let cursor: Self = serde_json::from_str(raw)
            .map_err(|e| ShadowSourceError::InvalidCursor(format!("cursor parse: {e}")))?;
        if cursor.schema_version != CURSOR_SCHEMA_VERSION {
            return Err(ShadowSourceError::InvalidCursor(format!(
                "unsupported cursor schema version {}",
                cursor.schema_version
            )));
        }
        Ok(cursor)
    }
}

/// Result of one poll call.
#[derive(Debug, Clone, PartialEq)]
pub struct PollPage {
    pub events: Vec<ShadowEvent>,
    pub cursor: OpenCodeCursor,
    pub has_more: bool,
    pub rows_scanned: usize,
}

/// Validated OpenCode SQLite shadow source.
pub struct OpenCodeSource {
    reader: SqliteReader,
    source_name: String,
    provider: String,
    agent: String,
    project: String,
    salt: Vec<u8>,
    active_within_secs: u64,
    overlap_secs: u64,
    max_rows_per_poll: usize,
    activity_window_secs: u64,
}

#[derive(Debug, Clone)]
struct SessionRow {
    id: String,
    model: Option<String>,
    time_created: i64,
    time_updated: i64,
    time_busy: Option<i64>,
    time_idle: Option<i64>,
    time_archived: Option<i64>,
    idle_outcome: Option<String>,
}

#[derive(Debug, Clone)]
struct MessageRow {
    id: String,
    session_id: String,
    msg_type: String,
    time_created: i64,
    time_updated: i64,
}

#[derive(Debug, Clone)]
struct PartRow {
    message_id: String,
    session_id: String,
    ordinal: i64,
    part_type: String,
    status: Option<String>,
    time_created: i64,
    time_updated: i64,
}

impl OpenCodeSource {
    /// Validates the configured path and opens a read-only connection.
    pub fn new(
        source: &SqliteSourceConfig,
        config: &SqliteShadowConfig,
    ) -> Result<Self, ShadowSourceError> {
        let path = validate_sqlite_path(&source.path)?;
        let reader = SqliteReader::open(&path, config.busy_timeout_ms)?;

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

        let provider = provider_for(&source.adapter, &source.name).to_string();
        let agent = format!("shadow-{provider}");
        let source_name = if source.name.trim().is_empty() {
            provider.clone()
        } else {
            source.name.trim().to_string()
        };
        let project = source_name.clone();

        Ok(Self {
            reader,
            source_name,
            provider,
            agent,
            project,
            salt: salt_text.into_bytes(),
            active_within_secs: config.active_within_secs,
            overlap_secs: config.overlap_secs,
            max_rows_per_poll: config.max_rows_per_poll.max(1),
            activity_window_secs: config.delivery.activity_window_secs.max(1),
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

    /// Default poll limits derived from configuration.
    pub fn poll_limits(&self) -> PollLimits {
        PollLimits::new(self.max_rows_per_poll)
    }

    /// Underlying database path.
    pub fn path(&self) -> &Path {
        self.reader.path()
    }

    /// Provider label (`"opencode"` or `"t3"`).
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// Executes one poll against the database.
    pub fn poll(
        &mut self,
        cursor: &OpenCodeCursor,
        limits: &PollLimits,
        now_ms: i64,
    ) -> Result<PollPage, ShadowSourceError> {
        if cursor.schema_version != CURSOR_SCHEMA_VERSION {
            return Err(ShadowSourceError::InvalidCursor(format!(
                "unsupported cursor schema version {}",
                cursor.schema_version
            )));
        }

        let ctx_owned = EventContextOwned {
            salt: self.salt.clone(),
            source: self.source_name.clone(),
            provider: self.provider.clone(),
            agent: self.agent.clone(),
            project: self.project.clone(),
        };
        let active_within_secs = self.active_within_secs;
        let overlap_secs = self.overlap_secs;
        let activity_window_secs = self.activity_window_secs;

        self.reader.with_read_tx(|tx| {
            let ctx = EventContext {
                salt: &ctx_owned.salt,
                source: &ctx_owned.source,
                provider: &ctx_owned.provider,
                agent: &ctx_owned.agent,
                project: &ctx_owned.project,
                generation: 0,
            };
            poll_in_tx(
                tx,
                cursor,
                limits,
                now_ms,
                &ctx,
                active_within_secs,
                overlap_secs,
                activity_window_secs,
            )
        })
    }
}

struct EventContextOwned {
    salt: Vec<u8>,
    source: String,
    provider: String,
    agent: String,
    project: String,
}

fn provider_for(adapter: &str, source_name: &str) -> &'static str {
    let a = adapter.to_ascii_lowercase();
    let n = source_name.to_ascii_lowercase();
    if a.contains("t3") || n.contains("t3") {
        "t3"
    } else {
        "opencode"
    }
}

fn ctx_with_generation<'a>(ctx: &'a EventContext<'a>, generation: u64) -> EventContext<'a> {
    EventContext {
        salt: ctx.salt,
        source: ctx.source,
        provider: ctx.provider,
        agent: ctx.agent,
        project: ctx.project,
        generation,
    }
}

#[allow(clippy::too_many_arguments)]
fn poll_in_tx(
    tx: &Transaction<'_>,
    cursor: &OpenCodeCursor,
    limits: &PollLimits,
    now_ms: i64,
    ctx: &EventContext<'_>,
    active_within_secs: u64,
    overlap_secs: u64,
    activity_window_secs: u64,
) -> Result<PollPage, ShadowSourceError> {
    let mut cur = cursor.clone();
    let mut events = Vec::new();
    let mut rows_scanned = 0usize;
    let budget = limits.max_rows.max(1);

    if !cur.initialized {
        if cur.bootstrap.is_none() {
            start_bootstrap(tx, &mut cur, now_ms, overlap_secs)?;
        }
        let progress = match cur.bootstrap.clone() {
            Some(p) => p,
            None => {
                return Err(ShadowSourceError::InvalidCursor(
                    "bootstrap state lost".into(),
                ))
            },
        };
        let ctx_gen = ctx_with_generation(ctx, cur.generation);
        let remaining = budget;
        let active_rows = query_active_sessions(
            tx,
            &progress.active_after_id,
            progress.bootstrap_ms.saturating_sub(
                i64::try_from(active_within_secs.saturating_mul(1000)).unwrap_or(i64::MAX),
            ),
            remaining + 1,
        )?;
        let more = active_rows.len() > remaining;
        let take = active_rows.len().min(remaining);
        let mut last_id = progress.active_after_id.clone();
        for row in active_rows.iter().take(take) {
            rows_scanned += 1;
            last_id = row.id.clone();
            let model = sanitize_model(row.model.as_deref());
            let alias = pseudonymize_session_id(ctx_gen.salt, &row.id);
            let mut track = track_from_row(row);
            track.last_idle_event_ms = row.time_idle;
            cur.sessions.insert(row.id.clone(), track);
            let logical_key = format!("bootstrap:{}", row.time_updated);
            let summary = format!("session {alias} resumed (bootstrap) model={model}");
            let extra = vec![("bootstrap", Value::from(true))];
            let ts_ms = row.time_busy.or(row.time_idle).unwrap_or(row.time_updated);
            let ev = build_event(
                &ctx_gen,
                &row.id,
                &model,
                "session_resumed",
                "Running",
                &logical_key,
                ts_ms,
                &summary,
                &extra,
            )?;
            events.push(ev);
        }

        if more {
            if let Some(p) = cur.bootstrap.as_mut() {
                p.active_after_id = last_id;
            }
            return Ok(PollPage {
                events,
                cursor: cur,
                has_more: true,
                rows_scanned,
            });
        }

        // Bootstrap complete.
        cur.initialized = true;
        cur.bootstrap = None;
        return Ok(PollPage {
            events,
            cursor: cur,
            has_more: false,
            rows_scanned,
        });
    }

    let ctx_gen = ctx_with_generation(ctx, cur.generation);
    let mut any_more = false;
    let overlap_ms = i64::try_from(overlap_secs.saturating_mul(1000)).unwrap_or(i64::MAX);

    // 1) Sessions forward scan.
    let rem = budget.saturating_sub(rows_scanned);
    if rem > 0 {
        let rows = query_sessions_forward(tx, &cur.sessions_scan, rem + 1)?;
        if rows.len() > rem {
            any_more = true;
        }
        let take = rows.len().min(rem);
        for row in rows.iter().take(take) {
            rows_scanned += 1;
            cur.sessions_scan = KeyCursor {
                wm_ms: row.time_updated,
                last_id: row.id.clone(),
            };
            apply_session_row(&ctx_gen, &mut cur, &mut events, row)?;
        }
    }

    // 2) Messages forward scan.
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
                wm_ms: row.time_updated,
                last_id: row.id.clone(),
            };
            process_message_row(
                tx,
                &ctx_gen,
                &mut cur,
                &mut events,
                row,
                activity_window_secs,
            )?;
        }
    } else if !any_more && exists_message_after(tx, &cur.messages_scan)? {
        any_more = true;
    }

    // 3) Parts forward scan.
    let rem = budget.saturating_sub(rows_scanned);
    if rem > 0 {
        let rows = query_parts_forward(tx, &cur.parts_scan, rem + 1)?;
        if rows.len() > rem {
            any_more = true;
        }
        let take = rows.len().min(rem);
        for row in rows.iter().take(take) {
            rows_scanned += 1;
            cur.parts_scan = PartCursor {
                wm_ms: row.time_updated,
                last_message_id: row.message_id.clone(),
                last_ordinal: row.ordinal,
            };
            process_part_row(tx, &mut cur, row, activity_window_secs)?;
        }
    } else if !any_more && exists_part_after(tx, &cur.parts_scan)? {
        any_more = true;
    }

    // 4) Open tool reconciliation (bounded by the remaining per-poll row budget).
    let rem = budget.saturating_sub(rows_scanned);
    if rem > 0 && !cur.open_tools.is_empty() {
        let keys: Vec<String> = cur.open_tools.keys().take(rem).cloned().collect();
        for key in keys {
            let Some(tool) = cur.open_tools.get(&key).cloned() else {
                continue;
            };
            rows_scanned += 1;
            match query_part_by_pk(tx, &tool.message_id, tool.ordinal)? {
                Some(row) => process_part_row(tx, &mut cur, &row, activity_window_secs)?,
                None => {
                    cur.open_tools.remove(&key);
                },
            }
        }
    }

    // 5) Overlap reconciliation sweeps (bounded).
    if budget.saturating_sub(rows_scanned) > 0 {
        reconcile_sessions(
            tx,
            &ctx_gen,
            &mut cur,
            &mut events,
            &mut rows_scanned,
            budget,
            overlap_ms,
        )?;
    }
    if budget.saturating_sub(rows_scanned) > 0 {
        reconcile_messages(
            tx,
            &ctx_gen,
            &mut cur,
            &mut events,
            &mut rows_scanned,
            budget,
            overlap_ms,
            activity_window_secs,
        )?;
    }
    if budget.saturating_sub(rows_scanned) > 0 {
        reconcile_parts(
            tx,
            &mut cur,
            &mut rows_scanned,
            budget,
            overlap_ms,
            activity_window_secs,
        )?;
    }

    // Prune dedup sets outside the overlap horizon.
    let min_wm = cur.messages_scan.wm_ms.min(cur.parts_scan.wm_ms);
    let prune_before = min_wm.saturating_sub(overlap_ms.saturating_add(60_000));
    cur.seen_messages.retain(|_, ts| *ts >= prune_before);
    cur.seen_parts.retain(|_, ts| *ts >= prune_before);

    let has_more = any_more;
    if !has_more {
        flush_activity(&ctx_gen, &mut cur, &mut events, activity_window_secs)?;
    }

    Ok(PollPage {
        events,
        cursor: cur,
        has_more,
        rows_scanned,
    })
}

fn start_bootstrap(
    tx: &Transaction<'_>,
    cur: &mut OpenCodeCursor,
    now_ms: i64,
    overlap_secs: u64,
) -> Result<(), ShadowSourceError> {
    const SEED_CHUNK: usize = 1000;

    cur.generation = cur.generation.saturating_add(1).max(1);
    cur.bootstrap_ms = Some(now_ms);
    cur.bootstrap = Some(BootstrapProgress {
        bootstrap_ms: now_ms,
        active_after_id: String::new(),
    });

    // Snapshot forward-scan keyset boundaries from current data (not MAX alone).
    cur.sessions_scan = latest_session_cursor(tx)?;
    cur.messages_scan = latest_message_cursor(tx)?;
    cur.parts_scan = latest_part_cursor(tx)?;

    let overlap_ms = i64::try_from(overlap_secs.saturating_mul(1000)).unwrap_or(i64::MAX);

    // Seed every session track in the overlap window so pre-existing sessions
    // do not look brand-new during reconciliation.
    let seed_sessions_lower = cur.sessions_scan.wm_ms.saturating_sub(overlap_ms);
    let mut after: Option<KeyCursor> = None;
    loop {
        let rows = query_sessions_in_range(
            tx,
            seed_sessions_lower,
            i64::MAX,
            after.as_ref(),
            SEED_CHUNK,
        )?;
        let fetched = rows.len();
        for row in &rows {
            cur.sessions.entry(row.id.clone()).or_insert_with(|| {
                let mut t = track_from_row(row);
                t.last_idle_event_ms = row.time_idle;
                t
            });
        }
        if fetched < SEED_CHUNK {
            break;
        }
        match rows.last() {
            Some(last) => {
                after = Some(KeyCursor {
                    wm_ms: last.time_updated,
                    last_id: last.id.clone(),
                });
            },
            None => break,
        }
    }

    // Seed every message dedup key in the overlap window so pre-existing
    // messages are never counted as fresh post-bootstrap activity.
    let seed_messages_lower = cur.messages_scan.wm_ms.saturating_sub(overlap_ms);
    let mut after: Option<KeyCursor> = None;
    loop {
        let rows = query_messages_in_range(
            tx,
            seed_messages_lower,
            i64::MAX,
            after.as_ref(),
            SEED_CHUNK,
        )?;
        let fetched = rows.len();
        for row in &rows {
            cur.seen_messages.insert(row.id.clone(), row.time_updated);
        }
        if fetched < SEED_CHUNK {
            break;
        }
        match rows.last() {
            Some(last) => {
                after = Some(KeyCursor {
                    wm_ms: last.time_updated,
                    last_id: last.id.clone(),
                });
            },
            None => break,
        }
    }

    // Seed every part dedup key and open tool in the overlap window.
    let seed_parts_lower = cur.parts_scan.wm_ms.saturating_sub(overlap_ms);
    let mut after: Option<PartCursor> = None;
    loop {
        let rows =
            query_parts_in_range(tx, seed_parts_lower, i64::MAX, after.as_ref(), SEED_CHUNK)?;
        let fetched = rows.len();
        for row in &rows {
            let status = normalized_status(row.status.as_deref());
            let key = part_dedup_key(&row.message_id, row.ordinal, &status);
            cur.seen_parts.insert(key, row.time_updated);
            if row.part_type == "tool" && !is_terminal_status(&status) && !status.is_empty() {
                let tool_key = format!("{}:{}", row.message_id, row.ordinal);
                cur.open_tools.insert(
                    tool_key,
                    OpenTool {
                        session_id: row.session_id.clone(),
                        message_id: row.message_id.clone(),
                        ordinal: row.ordinal,
                        first_seen_ms: row.time_created,
                    },
                );
            }
        }
        if fetched < SEED_CHUNK {
            break;
        }
        match rows.last() {
            Some(last) => {
                after = Some(PartCursor {
                    wm_ms: last.time_updated,
                    last_message_id: last.message_id.clone(),
                    last_ordinal: last.ordinal,
                });
            },
            None => break,
        }
    }

    for tool in query_open_tool_parts(tx, 10_000)? {
        let tool_key = format!("{}:{}", tool.message_id, tool.ordinal);
        cur.open_tools.entry(tool_key).or_insert(tool);
    }

    Ok(())
}

fn track_from_row(row: &SessionRow) -> SessionTrack {
    SessionTrack {
        model: sanitize_model(row.model.as_deref()),
        time_created: row.time_created,
        time_updated: row.time_updated,
        time_busy: row.time_busy,
        time_idle: row.time_idle,
        idle_outcome: sanitize_outcome(row.idle_outcome.as_deref()).to_string(),
        archived: row.time_archived.is_some(),
        last_idle_event_ms: None,
    }
}

fn normalized_status(raw: Option<&str>) -> String {
    raw.unwrap_or("").trim().to_ascii_lowercase()
}

fn is_terminal_status(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "error")
}

fn is_failed_status(status: &str) -> bool {
    matches!(status, "failed" | "error")
}

fn part_dedup_key(message_id: &str, ordinal: i64, status: &str) -> String {
    let s = if status.is_empty() { "unknown" } else { status };
    format!("{message_id}:{ordinal}:{s}")
}

fn apply_session_row(
    ctx: &EventContext<'_>,
    cur: &mut OpenCodeCursor,
    events: &mut Vec<ShadowEvent>,
    row: &SessionRow,
) -> Result<(), ShadowSourceError> {
    let alias = pseudonymize_session_id(ctx.salt, &row.id);
    let model = sanitize_model(row.model.as_deref());
    let outcome = sanitize_outcome(row.idle_outcome.as_deref());
    let archived = row.time_archived.is_some();

    let Some(track) = cur.sessions.get_mut(&row.id) else {
        let mut t = track_from_row(row);
        t.last_idle_event_ms = None;
        cur.sessions.insert(row.id.clone(), t);
        let summary = format!("session {alias} started model={model}");
        let ev = build_event(
            ctx,
            &row.id,
            &model,
            "session_started",
            "Running",
            &format!("started:{}", row.time_created),
            row.time_created.max(row.time_updated),
            &summary,
            &[],
        )?;
        events.push(ev);
        // A session created and idled/archived between two polls must still
        // surface its conservative terminal lifecycle event.
        if let Some(tidle) = row.time_idle {
            if let Some(t) = cur.sessions.get_mut(&row.id) {
                t.last_idle_event_ms = Some(tidle);
            }
            emit_idle_event(ctx, events, &row.id, &model, outcome, tidle)?;
        }
        if archived {
            let ts = row.time_archived.unwrap_or(row.time_updated);
            let summary = format!("session {alias} archived model={model}");
            let ev = build_event(
                ctx,
                &row.id,
                &model,
                "session_archived",
                "Pending",
                &format!("archived:{ts}"),
                ts,
                &summary,
                &[],
            )?;
            events.push(ev);
        }
        return Ok(());
    };

    let prev_model = track.model.clone();
    let prev_archived = track.archived;
    let prev_busy = track.time_busy;
    let prev_time_idle = track.time_idle;
    let prev_idle_outcome = track.idle_outcome.clone();
    let prev_idle_event_ms = track.last_idle_event_ms;

    if model != prev_model {
        track.model = model.clone();
        let summary = format!("session {alias} model changed to {model}");
        let ev = build_event(
            ctx,
            &row.id,
            &model,
            "session_model_changed",
            "Running",
            &format!("model:{}:{}", row.time_updated, model),
            row.time_updated,
            &summary,
            &[],
        )?;
        events.push(ev);
    }

    if !prev_archived && archived {
        track.archived = true;
        let ts = row.time_archived.unwrap_or(row.time_updated);
        let summary = format!("session {alias} archived model={}", track.model);
        let ev = build_event(
            ctx,
            &row.id,
            &track.model,
            "session_archived",
            "Pending",
            &format!("archived:{ts}"),
            ts,
            &summary,
            &[],
        )?;
        events.push(ev);
    } else if prev_archived && !archived {
        track.archived = false;
        let summary = format!("session {alias} resumed model={}", track.model);
        let ev = build_event(
            ctx,
            &row.id,
            &track.model,
            "session_resumed",
            "Running",
            &format!("unarchived:{}", row.time_updated),
            row.time_updated,
            &summary,
            &[],
        )?;
        events.push(ev);
    }

    if let Some(tidle) = row.time_idle {
        if prev_time_idle != Some(tidle) {
            let close_to_idle_msg = prev_idle_event_ms
                .map(|t| (t - tidle).abs() <= 5000)
                .unwrap_or(false);
            let same_outcome = outcome == prev_idle_outcome.as_str();
            if !(close_to_idle_msg && same_outcome) {
                emit_idle_event(ctx, events, &row.id, &track.model, outcome, tidle)?;
                track.last_idle_event_ms = Some(tidle);
            }
            track.time_idle = Some(tidle);
            track.idle_outcome = outcome.to_string();
        }
    }

    if let Some(tbusy) = row.time_busy {
        let resumed_after_idle = match (prev_busy, prev_time_idle) {
            (Some(pb), Some(ti)) => tbusy > pb && tbusy > ti,
            _ => false,
        };
        if resumed_after_idle {
            let summary = format!("session {alias} resumed model={}", track.model);
            let ev = build_event(
                ctx,
                &row.id,
                &track.model,
                "session_resumed",
                "Running",
                &format!("resumed:{tbusy}"),
                tbusy,
                &summary,
                &[],
            )?;
            events.push(ev);
        }
        track.time_busy = Some(tbusy);
    }

    track.time_created = row.time_created;
    track.time_updated = row.time_updated;
    Ok(())
}

fn emit_idle_event(
    ctx: &EventContext<'_>,
    events: &mut Vec<ShadowEvent>,
    session_id: &str,
    model: &str,
    outcome: &'static str,
    ts_ms: i64,
) -> Result<(), ShadowSourceError> {
    let alias = pseudonymize_session_id(ctx.salt, session_id);
    let (event_type, state, summary) = match outcome {
        "failed" => (
            "session_failed",
            "Pending",
            format!("session {alias} idle outcome=failed (recoverable) model={model}"),
        ),
        "interrupted" => (
            "session_interrupted",
            "Pending",
            format!("session {alias} idle outcome=interrupted model={model}"),
        ),
        "succeeded" => (
            "session_idle",
            "Pending",
            format!("session {alias} idle outcome=succeeded model={model}"),
        ),
        _ => (
            "session_idle",
            "Pending",
            format!("session {alias} idle outcome=unknown model={model}"),
        ),
    };
    let extra = vec![("outcome", Value::from(outcome))];
    let logical_key = format!("idle:{outcome}:{ts_ms}");
    let ev = build_event(
        ctx,
        session_id,
        model,
        event_type,
        state,
        &logical_key,
        ts_ms,
        &summary,
        &extra,
    )?;
    events.push(ev);
    Ok(())
}

fn ensure_track(
    tx: &Transaction<'_>,
    cur: &mut OpenCodeCursor,
    session_id: &str,
) -> Result<(), ShadowSourceError> {
    if cur.sessions.contains_key(session_id) {
        return Ok(());
    }
    if let Some(row) = query_session_by_id(tx, session_id)? {
        let mut t = track_from_row(&row);
        t.last_idle_event_ms = row.time_idle;
        cur.sessions.insert(session_id.to_string(), t);
    } else {
        cur.sessions.insert(
            session_id.to_string(),
            SessionTrack {
                model: "unknown".to_string(),
                time_created: 0,
                time_updated: 0,
                time_busy: None,
                time_idle: None,
                idle_outcome: "unknown".to_string(),
                archived: false,
                last_idle_event_ms: None,
            },
        );
    }
    Ok(())
}

fn process_message_row(
    tx: &Transaction<'_>,
    ctx: &EventContext<'_>,
    cur: &mut OpenCodeCursor,
    events: &mut Vec<ShadowEvent>,
    row: &MessageRow,
    activity_window_secs: u64,
) -> Result<(), ShadowSourceError> {
    if cur.seen_messages.contains_key(&row.id) {
        return Ok(());
    }
    cur.seen_messages.insert(row.id.clone(), row.time_updated);

    match row.msg_type.as_str() {
        "user" | "assistant" => {
            ensure_track(tx, cur, &row.session_id)?;
            let ts_ms = if row.time_created > 0 {
                row.time_created
            } else {
                row.time_updated
            };
            let bucket = window_start_ms(ts_ms, activity_window_secs);
            if row.msg_type == "user" {
                record_pending(&mut cur.pending_activity, &row.session_id, bucket, |c| {
                    c.record_user(ts_ms)
                });
            } else {
                record_pending(&mut cur.pending_activity, &row.session_id, bucket, |c| {
                    c.record_assistant(ts_ms)
                });
            }
        },
        "idle" | "model-switched" => {
            if let Some(srow) = query_session_by_id(tx, &row.session_id)? {
                apply_session_row(ctx, cur, events, &srow)?;
            }
        },
        _ => {},
    }
    Ok(())
}

fn process_part_row(
    tx: &Transaction<'_>,
    cur: &mut OpenCodeCursor,
    row: &PartRow,
    activity_window_secs: u64,
) -> Result<(), ShadowSourceError> {
    if row.part_type != "tool" {
        return Ok(());
    }
    let status = normalized_status(row.status.as_deref());
    let key = part_dedup_key(&row.message_id, row.ordinal, &status);
    if cur.seen_parts.contains_key(&key) {
        return Ok(());
    }
    cur.seen_parts.insert(key, row.time_updated);

    let tool_key = format!("{}:{}", row.message_id, row.ordinal);
    if is_terminal_status(&status) {
        cur.open_tools.remove(&tool_key);
        ensure_track(tx, cur, &row.session_id)?;
        let ts_ms = if row.time_updated > 0 {
            row.time_updated
        } else {
            row.time_created
        };
        let failed = is_failed_status(&status);
        let bucket = window_start_ms(ts_ms, activity_window_secs);
        record_pending(&mut cur.pending_activity, &row.session_id, bucket, |c| {
            c.record_tool_terminal(failed, ts_ms)
        });
    } else {
        cur.open_tools.insert(
            tool_key,
            OpenTool {
                session_id: row.session_id.clone(),
                message_id: row.message_id.clone(),
                ordinal: row.ordinal,
                first_seen_ms: row.time_created,
            },
        );
    }
    Ok(())
}

fn flush_activity(
    ctx: &EventContext<'_>,
    cur: &mut OpenCodeCursor,
    events: &mut Vec<ShadowEvent>,
    activity_window_secs: u64,
) -> Result<(), ShadowSourceError> {
    if cur.pending_activity.is_empty() {
        return Ok(());
    }
    let pending = std::mem::take(&mut cur.pending_activity);
    let mut built = Vec::new();
    let mut seq = cur.activity_seq;
    for (session_id, buckets) in pending {
        let model = cur
            .sessions
            .get(&session_id)
            .map(|t| t.model.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let alias = pseudonymize_session_id(ctx.salt, &session_id);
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
            let summary = format!(
                "session {alias} activity user={} assistant={} tools={} failures={} window={}s",
                counts.user_messages,
                counts.assistant_messages,
                counts.tool_calls,
                counts.tool_failures,
                activity_window_secs
            );
            let extra = vec![
                ("user_messages", Value::from(counts.user_messages)),
                ("assistant_messages", Value::from(counts.assistant_messages)),
                ("tool_calls", Value::from(counts.tool_calls)),
                ("tool_failures", Value::from(counts.tool_failures)),
                ("window_secs", Value::from(activity_window_secs)),
            ];
            let ev = build_event(
                ctx,
                &session_id,
                &model,
                "session_activity",
                "Running",
                &logical_key,
                ts_ms,
                &summary,
                &extra,
            )?;
            built.push(ev);
        }
    }
    cur.activity_seq = seq;
    events.extend(built);
    Ok(())
}

// ---------------------------------------------------------------------------
// Queries (explicit columns only; no SELECT * and no content columns)
// ---------------------------------------------------------------------------

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        id: row.get(0)?,
        model: row.get(1)?,
        time_created: row.get(2)?,
        time_updated: row.get(3)?,
        time_busy: row.get(4)?,
        time_idle: row.get(5)?,
        time_archived: row.get(6)?,
        idle_outcome: row.get(7)?,
    })
}

fn row_to_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<MessageRow> {
    Ok(MessageRow {
        id: row.get(0)?,
        session_id: row.get(1)?,
        msg_type: row.get(2)?,
        time_created: row.get(3)?,
        time_updated: row.get(4)?,
    })
}

fn row_to_part(row: &rusqlite::Row<'_>) -> rusqlite::Result<PartRow> {
    Ok(PartRow {
        message_id: row.get(0)?,
        session_id: row.get(1)?,
        ordinal: row.get(2)?,
        part_type: row.get(3)?,
        status: row.get(4)?,
        time_created: row.get(5)?,
        time_updated: row.get(6)?,
    })
}

const PART_SELECT: &str = "SELECT message_id, session_id, ordinal, type, json_extract(data, '$.state.status'), time_created, time_updated FROM session_part";

fn latest_session_cursor(tx: &Transaction<'_>) -> Result<KeyCursor, ShadowSourceError> {
    let sql = "SELECT time_updated, id FROM session_v2 ORDER BY time_updated DESC, id DESC LIMIT 1";
    let row: Option<(i64, String)> = tx
        .query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(map_sqlite_error)?;
    Ok(row
        .map(|(wm_ms, last_id)| KeyCursor { wm_ms, last_id })
        .unwrap_or_default())
}

fn latest_message_cursor(tx: &Transaction<'_>) -> Result<KeyCursor, ShadowSourceError> {
    let sql =
        "SELECT time_updated, id FROM session_message ORDER BY time_updated DESC, id DESC LIMIT 1";
    let row: Option<(i64, String)> = tx
        .query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(map_sqlite_error)?;
    Ok(row
        .map(|(wm_ms, last_id)| KeyCursor { wm_ms, last_id })
        .unwrap_or_default())
}

fn latest_part_cursor(tx: &Transaction<'_>) -> Result<PartCursor, ShadowSourceError> {
    let sql = "SELECT time_updated, message_id, ordinal FROM session_part ORDER BY time_updated DESC, message_id DESC, ordinal DESC LIMIT 1";
    let row: Option<(i64, String, i64)> = tx
        .query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()
        .map_err(map_sqlite_error)?;
    Ok(row
        .map(|(wm_ms, last_message_id, last_ordinal)| PartCursor {
            wm_ms,
            last_message_id,
            last_ordinal,
        })
        .unwrap_or_default())
}

fn query_active_sessions(
    tx: &Transaction<'_>,
    after_id: &str,
    cutoff_ms: i64,
    limit: usize,
) -> Result<Vec<SessionRow>, ShadowSourceError> {
    let sql = format!(
        "SELECT {ACTIVE_SESSION_COLUMNS} FROM session_v2 s \
         WHERE s.id > ?1 \
           AND (s.time_archived IS NULL OR s.time_archived = 0) \
           AND ( \
             (s.time_busy IS NOT NULL AND s.time_busy >= ?2) \
             OR (s.time_idle IS NOT NULL AND s.time_idle >= ?2) \
             OR EXISTS (SELECT 1 FROM session_message m WHERE m.session_id = s.id AND m.time_updated >= ?2) \
             OR EXISTS (SELECT 1 FROM session_part p WHERE p.session_id = s.id AND p.time_updated >= ?2) \
           ) \
         ORDER BY s.id ASC LIMIT ?3"
    );
    let mut stmt = tx.prepare(&sql).map_err(map_sqlite_error)?;
    let rows = stmt
        .query_map(
            rusqlite::params![
                after_id,
                cutoff_ms,
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            row_to_session,
        )
        .map_err(map_sqlite_error)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(map_sqlite_error)?);
    }
    Ok(out)
}

fn query_sessions_forward(
    tx: &Transaction<'_>,
    cursor: &KeyCursor,
    limit: usize,
) -> Result<Vec<SessionRow>, ShadowSourceError> {
    let sql = format!(
        "SELECT {ACTIVE_SESSION_COLUMNS} FROM session_v2 \
         WHERE (time_updated > ?1 OR (time_updated = ?1 AND id > ?2)) \
         ORDER BY time_updated ASC, id ASC LIMIT ?3"
    );
    let mut stmt = tx.prepare(&sql).map_err(map_sqlite_error)?;
    let rows = stmt
        .query_map(
            rusqlite::params![
                cursor.wm_ms,
                cursor.last_id,
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            row_to_session,
        )
        .map_err(map_sqlite_error)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(map_sqlite_error)?);
    }
    Ok(out)
}

fn query_session_by_id(
    tx: &Transaction<'_>,
    session_id: &str,
) -> Result<Option<SessionRow>, ShadowSourceError> {
    let sql = format!("SELECT {ACTIVE_SESSION_COLUMNS} FROM session_v2 WHERE id = ?1 LIMIT 1");
    tx.query_row(&sql, [session_id], row_to_session)
        .optional()
        .map_err(map_sqlite_error)
}

fn query_sessions_in_range(
    tx: &Transaction<'_>,
    lower_ms: i64,
    upper_ms: i64,
    after: Option<&KeyCursor>,
    limit: usize,
) -> Result<Vec<SessionRow>, ShadowSourceError> {
    let sql = format!(
        "SELECT {ACTIVE_SESSION_COLUMNS} FROM session_v2 \
         WHERE time_updated >= ?1 AND time_updated <= ?2 \
           AND (time_updated > ?3 OR (time_updated = ?3 AND id > ?4)) \
         ORDER BY time_updated ASC, id ASC LIMIT ?5"
    );
    let (after_ms, after_id) = after
        .map(|c| (c.wm_ms, c.last_id.as_str()))
        .unwrap_or((i64::MIN, ""));
    let mut stmt = tx.prepare(&sql).map_err(map_sqlite_error)?;
    let rows = stmt
        .query_map(
            rusqlite::params![
                lower_ms,
                upper_ms,
                after_ms,
                after_id,
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            row_to_session,
        )
        .map_err(map_sqlite_error)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(map_sqlite_error)?);
    }
    Ok(out)
}

fn query_messages_forward(
    tx: &Transaction<'_>,
    cursor: &KeyCursor,
    limit: usize,
) -> Result<Vec<MessageRow>, ShadowSourceError> {
    let sql = format!(
        "SELECT {MESSAGE_COLUMNS} FROM session_message \
         WHERE (time_updated > ?1 OR (time_updated = ?1 AND id > ?2)) \
         ORDER BY time_updated ASC, id ASC LIMIT ?3"
    );
    run_message_query(
        tx,
        &sql,
        rusqlite::params![
            cursor.wm_ms,
            cursor.last_id,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
    )
}

fn query_messages_in_range(
    tx: &Transaction<'_>,
    lower_ms: i64,
    upper_ms: i64,
    after: Option<&KeyCursor>,
    limit: usize,
) -> Result<Vec<MessageRow>, ShadowSourceError> {
    let sql = format!(
        "SELECT {MESSAGE_COLUMNS} FROM session_message \
         WHERE time_updated >= ?1 AND time_updated <= ?2 \
           AND (time_updated > ?3 OR (time_updated = ?3 AND id > ?4)) \
         ORDER BY time_updated ASC, id ASC LIMIT ?5"
    );
    let (after_ms, after_id) = after
        .map(|c| (c.wm_ms, c.last_id.as_str()))
        .unwrap_or((i64::MIN, ""));
    run_message_query(
        tx,
        &sql,
        rusqlite::params![
            lower_ms,
            upper_ms,
            after_ms,
            after_id,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
    )
}

fn run_message_query(
    tx: &Transaction<'_>,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<Vec<MessageRow>, ShadowSourceError> {
    let mut stmt = tx.prepare(sql).map_err(map_sqlite_error)?;
    let rows = stmt
        .query_map(params, row_to_message)
        .map_err(map_sqlite_error)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(map_sqlite_error)?);
    }
    Ok(out)
}

fn exists_message_after(
    tx: &Transaction<'_>,
    cursor: &KeyCursor,
) -> Result<bool, ShadowSourceError> {
    let sql = "SELECT 1 FROM session_message WHERE (time_updated > ?1 OR (time_updated = ?1 AND id > ?2)) LIMIT 1";
    let found: Option<i64> = tx
        .query_row(sql, rusqlite::params![cursor.wm_ms, cursor.last_id], |r| {
            r.get(0)
        })
        .optional()
        .map_err(map_sqlite_error)?;
    Ok(found.is_some())
}

fn query_parts_forward(
    tx: &Transaction<'_>,
    cursor: &PartCursor,
    limit: usize,
) -> Result<Vec<PartRow>, ShadowSourceError> {
    let sql = format!(
        "{PART_SELECT} WHERE (time_updated > ?1 OR (time_updated = ?1 AND (message_id > ?2 OR (message_id = ?2 AND ordinal > ?3)))) \
         ORDER BY time_updated ASC, message_id ASC, ordinal ASC LIMIT ?4"
    );
    run_part_query(
        tx,
        &sql,
        rusqlite::params![
            cursor.wm_ms,
            cursor.last_message_id,
            cursor.last_ordinal,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
    )
}

fn query_parts_in_range(
    tx: &Transaction<'_>,
    lower_ms: i64,
    upper_ms: i64,
    after: Option<&PartCursor>,
    limit: usize,
) -> Result<Vec<PartRow>, ShadowSourceError> {
    let sql = format!(
        "{PART_SELECT} WHERE time_updated >= ?1 AND time_updated <= ?2 \
           AND (time_updated > ?3 OR (time_updated = ?3 AND (message_id > ?4 OR (message_id = ?4 AND ordinal > ?5)))) \
         ORDER BY time_updated ASC, message_id ASC, ordinal ASC LIMIT ?6"
    );
    let (after_ms, after_msg, after_ord) = after
        .map(|c| (c.wm_ms, c.last_message_id.as_str(), c.last_ordinal))
        .unwrap_or((i64::MIN, "", i64::MIN));
    run_part_query(
        tx,
        &sql,
        rusqlite::params![
            lower_ms,
            upper_ms,
            after_ms,
            after_msg,
            after_ord,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
    )
}

fn run_part_query(
    tx: &Transaction<'_>,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<Vec<PartRow>, ShadowSourceError> {
    let mut stmt = tx.prepare(sql).map_err(map_sqlite_error)?;
    let rows = stmt
        .query_map(params, row_to_part)
        .map_err(map_sqlite_error)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(map_sqlite_error)?);
    }
    Ok(out)
}

fn exists_part_after(tx: &Transaction<'_>, cursor: &PartCursor) -> Result<bool, ShadowSourceError> {
    let sql = "SELECT 1 FROM session_part WHERE (time_updated > ?1 OR (time_updated = ?1 AND (message_id > ?2 OR (message_id = ?2 AND ordinal > ?3)))) LIMIT 1";
    let found: Option<i64> = tx
        .query_row(
            sql,
            rusqlite::params![cursor.wm_ms, cursor.last_message_id, cursor.last_ordinal],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sqlite_error)?;
    Ok(found.is_some())
}

fn query_part_by_pk(
    tx: &Transaction<'_>,
    message_id: &str,
    ordinal: i64,
) -> Result<Option<PartRow>, ShadowSourceError> {
    let sql = format!("{PART_SELECT} WHERE message_id = ?1 AND ordinal = ?2 LIMIT 1");
    tx.query_row(&sql, rusqlite::params![message_id, ordinal], row_to_part)
        .optional()
        .map_err(map_sqlite_error)
}

fn query_open_tool_parts(
    tx: &Transaction<'_>,
    limit: usize,
) -> Result<Vec<OpenTool>, ShadowSourceError> {
    let sql = "SELECT message_id, session_id, ordinal, time_created FROM session_part \
               WHERE type = 'tool' AND lower(COALESCE(json_extract(data, '$.state.status'), '')) IN ('running', 'pending') \
               ORDER BY message_id ASC, ordinal ASC LIMIT ?1";
    let mut stmt = tx.prepare(sql).map_err(map_sqlite_error)?;
    let rows = stmt
        .query_map(
            rusqlite::params![i64::try_from(limit).unwrap_or(i64::MAX)],
            |r| {
                Ok(OpenTool {
                    message_id: r.get(0)?,
                    session_id: r.get(1)?,
                    ordinal: r.get(2)?,
                    first_seen_ms: r.get(3)?,
                })
            },
        )
        .map_err(map_sqlite_error)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(map_sqlite_error)?);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn reconcile_sessions(
    tx: &Transaction<'_>,
    ctx: &EventContext<'_>,
    cur: &mut OpenCodeCursor,
    events: &mut Vec<ShadowEvent>,
    rows_scanned: &mut usize,
    budget: usize,
    overlap_ms: i64,
) -> Result<(), ShadowSourceError> {
    let rem = budget.saturating_sub(*rows_scanned);
    if rem == 0 {
        return Ok(());
    }
    let lower = cur.sessions_scan.wm_ms.saturating_sub(overlap_ms);
    let upper = cur.sessions_scan.wm_ms;
    let start = lower.saturating_sub(1);
    let mut rc = cur.reconcile_sessions.clone().unwrap_or(KeyCursor {
        wm_ms: start,
        last_id: String::new(),
    });
    if rc.wm_ms < start || rc.wm_ms > upper {
        rc = KeyCursor {
            wm_ms: start,
            last_id: String::new(),
        };
    }
    let rows = query_sessions_in_range(tx, lower, upper, Some(&rc), rem)?;
    for row in &rows {
        *rows_scanned += 1;
        rc = KeyCursor {
            wm_ms: row.time_updated,
            last_id: row.id.clone(),
        };
        apply_session_row(ctx, cur, events, row)?;
    }
    cur.reconcile_sessions = if rows.len() < rem { None } else { Some(rc) };
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn reconcile_messages(
    tx: &Transaction<'_>,
    ctx: &EventContext<'_>,
    cur: &mut OpenCodeCursor,
    events: &mut Vec<ShadowEvent>,
    rows_scanned: &mut usize,
    budget: usize,
    overlap_ms: i64,
    activity_window_secs: u64,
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
            wm_ms: row.time_updated,
            last_id: row.id.clone(),
        };
        process_message_row(tx, ctx, cur, events, row, activity_window_secs)?;
    }
    cur.reconcile_messages = if rows.len() < rem { None } else { Some(rc) };
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn reconcile_parts(
    tx: &Transaction<'_>,
    cur: &mut OpenCodeCursor,
    rows_scanned: &mut usize,
    budget: usize,
    overlap_ms: i64,
    activity_window_secs: u64,
) -> Result<(), ShadowSourceError> {
    let rem = budget.saturating_sub(*rows_scanned);
    if rem == 0 {
        return Ok(());
    }
    let lower = cur.parts_scan.wm_ms.saturating_sub(overlap_ms);
    let upper = cur.parts_scan.wm_ms;
    let start = lower.saturating_sub(1);
    let mut rc = cur.reconcile_parts.clone().unwrap_or(PartCursor {
        wm_ms: start,
        last_message_id: String::new(),
        last_ordinal: i64::MIN,
    });
    if rc.wm_ms < start || rc.wm_ms > upper {
        rc = PartCursor {
            wm_ms: start,
            last_message_id: String::new(),
            last_ordinal: i64::MIN,
        };
    }
    let rows = query_parts_in_range(tx, lower, upper, Some(&rc), rem)?;
    for row in &rows {
        *rows_scanned += 1;
        rc = PartCursor {
            wm_ms: row.time_updated,
            last_message_id: row.message_id.clone(),
            last_ordinal: row.ordinal,
        };
        process_part_row(tx, cur, row, activity_window_secs)?;
    }
    cur.reconcile_parts = if rows.len() < rem { None } else { Some(rc) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DB: AtomicU64 = AtomicU64::new(1);
    const T: i64 = 1_700_000_000_000;

    const SCHEMA: &str = "
        CREATE TABLE session_v2 (
            id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL DEFAULT 'proj',
            parent_id TEXT,
            directory TEXT,
            title TEXT,
            model TEXT,
            agent TEXT,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            time_busy INTEGER,
            time_idle INTEGER,
            time_archived INTEGER,
            idle_outcome TEXT
        );
        CREATE TABLE session_message (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            type TEXT NOT NULL,
            seq INTEGER NOT NULL DEFAULT 0,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            data TEXT NOT NULL
        );
        CREATE TABLE session_part (
            message_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL,
            type TEXT NOT NULL,
            call_id TEXT,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            data TEXT NOT NULL,
            PRIMARY KEY (message_id, ordinal)
        );
    ";

    struct TestDb {
        path: PathBuf,
        conn: Option<Connection>,
    }

    impl TestDb {
        fn new() -> Self {
            let id = NEXT_DB.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "gestalt_shadow_test_{}_{}.db",
                std::process::id(),
                id
            ));
            let _ = std::fs::remove_file(&path);
            let conn = Connection::open(&path).expect("open temp db");
            conn.execute_batch(SCHEMA).expect("create schema");
            Self {
                path,
                conn: Some(conn),
            }
        }

        fn new_wal() -> Self {
            let db = Self::new();
            db.conn()
                .execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
                .expect("enable wal");
            db
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn conn(&self) -> &Connection {
            match &self.conn {
                Some(c) => c,
                None => unreachable!("test connection closed"),
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn insert_session(
            &self,
            id: &str,
            model: Option<&str>,
            created: i64,
            updated: i64,
            busy: Option<i64>,
            idle: Option<i64>,
            archived: Option<i64>,
            outcome: Option<&str>,
        ) {
            self.conn()
                .execute(
                    "INSERT INTO session_v2 (id, model, time_created, time_updated, time_busy, time_idle, time_archived, idle_outcome) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    rusqlite::params![id, model, created, updated, busy, idle, archived, outcome],
                )
                .expect("insert session");
        }

        fn update_session(
            &self,
            id: &str,
            model: Option<&str>,
            updated: i64,
            busy: Option<i64>,
            idle: Option<i64>,
            archived: Option<i64>,
            outcome: Option<&str>,
        ) {
            self.conn()
                .execute(
                    "UPDATE session_v2 SET model = ?2, time_updated = ?3, time_busy = ?4, time_idle = ?5, time_archived = ?6, idle_outcome = ?7 WHERE id = ?1",
                    rusqlite::params![id, model, updated, busy, idle, archived, outcome],
                )
                .expect("update session");
        }

        fn insert_message(
            &self,
            id: &str,
            session_id: &str,
            msg_type: &str,
            created: i64,
            updated: i64,
            data: &str,
        ) {
            self.conn()
                .execute(
                    "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
                     VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6)",
                    rusqlite::params![id, session_id, msg_type, created, updated, data],
                )
                .expect("insert message");
        }

        #[allow(clippy::too_many_arguments)]
        fn insert_part(
            &self,
            message_id: &str,
            session_id: &str,
            ordinal: i64,
            part_type: &str,
            created: i64,
            updated: i64,
            data: &str,
        ) {
            self.conn()
                .execute(
                    "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data) \
                     VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7)",
                    rusqlite::params![message_id, session_id, ordinal, part_type, created, updated, data],
                )
                .expect("insert part");
        }

        fn update_part(&self, message_id: &str, ordinal: i64, updated: i64, data: &str) {
            self.conn()
                .execute(
                    "UPDATE session_part SET time_updated = ?3, data = ?4 WHERE message_id = ?1 AND ordinal = ?2",
                    rusqlite::params![message_id, ordinal, updated, data],
                )
                .expect("update part");
        }
    }

    impl Drop for TestDb {
        fn drop(&mut self) {
            self.conn.take();
            let _ = std::fs::remove_file(&self.path);
            let mut wal = self.path.as_os_str().to_os_string();
            wal.push("-wal");
            let _ = std::fs::remove_file(PathBuf::from(wal));
            let mut shm = self.path.as_os_str().to_os_string();
            shm.push("-shm");
            let _ = std::fs::remove_file(PathBuf::from(shm));
        }
    }

    fn source_for(db: &TestDb, config: &SqliteShadowConfig) -> OpenCodeSource {
        let src = SqliteSourceConfig {
            name: "opencode".to_string(),
            adapter: "opencode".to_string(),
            path: db.path().to_string_lossy().to_string(),
            enabled: true,
        };
        // SAFETY: tests only read env through std; no unsafe used here.
        OpenCodeSource::new(&src, config)
            .expect("source opens")
            .with_pseudonym_salt(b"unit-test-salt")
    }

    fn count_type(events: &[ShadowEvent], event_type: &str) -> usize {
        events.iter().filter(|e| e.event_type == event_type).count()
    }

    fn serialized_emitted(events: &[ShadowEvent]) -> String {
        let mut out = String::new();
        for e in events {
            out.push_str(&serde_json::to_string(e).expect("serialize event"));
            out.push_str(&serde_json::to_string(&e.to_bus_event()).expect("serialize bus event"));
        }
        out
    }

    fn serialized_all(events: &[ShadowEvent], cursor: &OpenCodeCursor) -> String {
        let mut out = serialized_emitted(events);
        out.push_str(&cursor.to_json().expect("cursor json"));
        out
    }

    fn tool_data(status: &str, secrets: &str) -> String {
        format!(
            "{{\"state\":{{\"status\":\"{status}\",\"output\":\"{secrets}\"}},\"input\":{{\"command\":\"{secrets}\"}},\"name\":\"shell\"}}"
        )
    }

    #[test]
    fn config_defaults_and_toml_section_parse() {
        let cfg = SqliteShadowConfig::default();
        assert!(cfg.enabled);
        assert_eq!(cfg.bootstrap, "active_only");
        assert_eq!(cfg.active_within_secs, 900);
        assert_eq!(cfg.overlap_secs, 120);
        assert_eq!(cfg.max_rows_per_poll, 500);
        assert_eq!(cfg.busy_timeout_ms, 150);
        assert!(!cfg.privacy.capture_content);
        assert!(!cfg.privacy.capture_titles);
        assert!(!cfg.privacy.capture_paths);
        assert!(!cfg.privacy.capture_tool_args);
        assert!(!cfg.privacy.capture_tool_results);
        assert!(!cfg.privacy.capture_errors);
        assert!(!cfg.privacy.capture_reasoning);
        assert_eq!(cfg.delivery.batch_size, 32);
        assert_eq!(cfg.delivery.activity_window_secs, 60);
        assert_eq!(cfg.delivery.xavier_summary_interval_secs, 300);
        assert_eq!(cfg.delivery.xavier_budget_per_hour, 120);

        let toml_raw = r#"
            [sqlite]
            enabled = true
            bootstrap = "active_only"
            active_within_secs = 900
            overlap_secs = 120
            max_rows_per_poll = 500
            busy_timeout_ms = 150

            [[sqlite.sources]]
            name = "opencode"
            adapter = "opencode"
            path = "~/.local/share/opencode/opencode.db"
            enabled = true
        "#;
        let parsed: crate::shadow::ShadowSqliteFileConfig =
            toml::from_str(toml_raw).expect("parse sqlite toml");
        assert_eq!(parsed.sqlite.sources.len(), 1);
        assert_eq!(parsed.sqlite.sources[0].name, "opencode");
        assert_eq!(parsed.sqlite.sources[0].adapter, "opencode");
        assert!(parsed.sqlite.sources[0].enabled);
        assert_eq!(parsed.sqlite.delivery.batch_size, 32);
    }

    #[test]
    fn bootstrap_active_only_emits_at_most_one_resumed_and_no_backfill() {
        let db = TestDb::new();
        // Active session with recent time_busy.
        db.insert_session(
            "ses_active_busy",
            Some("{\"id\":\"gpt-5\"}"),
            T - 20_000,
            T - 5_000,
            Some(T - 5_000),
            None,
            None,
            None,
        );
        // Active session detected only via recent message.
        db.insert_session(
            "ses_active_msg",
            Some("{\"id\":\"deepseek-v4\"}"),
            T - 30_000,
            T - 10_000,
            None,
            None,
            None,
            None,
        );
        db.insert_message(
            "msg_old_active",
            "ses_active_msg",
            "user",
            T - 10_000,
            T - 10_000,
            "{\"text\":\"SECRET_OLD_PROMPT\"}",
        );
        // Inactive old session with history.
        db.insert_session(
            "ses_old",
            Some("{\"id\":\"old-model\"}"),
            T - 2_000_000,
            T - 1_900_000,
            Some(T - 2_000_000),
            Some(T - 1_900_000),
            None,
            Some("succeeded"),
        );
        db.insert_message(
            "msg_old_1",
            "ses_old",
            "user",
            T - 1_950_000,
            T - 1_950_000,
            "{\"text\":\"SECRET_HISTORY\"}",
        );
        db.insert_part(
            "msg_old_1",
            "ses_old",
            0,
            "tool",
            T - 1_950_000,
            T - 1_900_000,
            &tool_data("completed", "SECRET_HISTORY"),
        );

        let mut src = source_for(&db, &SqliteShadowConfig::default());
        let page = src
            .poll(&OpenCodeCursor::default(), &src.poll_limits(), T)
            .expect("bootstrap poll");

        assert_eq!(
            page.events.len(),
            2,
            "only active sessions produce bootstrap events"
        );
        assert_eq!(count_type(&page.events, "session_resumed"), 2);
        assert_eq!(count_type(&page.events, "session_started"), 0);
        assert_eq!(count_type(&page.events, "session_activity"), 0);
        for e in &page.events {
            assert_eq!(e.metadata.get("bootstrap"), Some(&Value::from(true)));
            assert_eq!(
                e.metadata.get("source").and_then(|v| v.as_str()),
                Some("opencode")
            );
            assert_eq!(
                e.metadata.get("provider").and_then(|v| v.as_str()),
                Some("opencode")
            );
            assert_eq!(
                e.metadata.get("transport").and_then(|v| v.as_str()),
                Some("sqlite")
            );
            assert_eq!(
                e.metadata.get("kind").and_then(|v| v.as_str()),
                Some("execution")
            );
            assert_eq!(e.metadata.get("schema_version"), Some(&Value::from(2)));
            assert_eq!(e.to_bus_event().run_id, None);
        }
        let emitted = serialized_emitted(&page.events);
        for secret in [
            "SECRET_OLD_PROMPT",
            "SECRET_HISTORY",
            "ses_active_busy",
            "ses_active_msg",
            "ses_old",
        ] {
            assert!(!emitted.contains(secret), "secret/raw id leaked: {secret}");
        }
        assert!(emitted.contains("oc_"));

        // Re-poll after bootstrap: no backfill and no duplicate.
        let page2 = src
            .poll(&page.cursor, &src.poll_limits(), T + 1000)
            .expect("second poll");
        assert!(
            page2.events.is_empty(),
            "no backfill after bootstrap: {:?}",
            page2.events
        );
        assert!(!page2.has_more);

        // New activity after bootstrap is processed.
        db.insert_message(
            "msg_new_1",
            "ses_active_busy",
            "user",
            T + 2000,
            T + 2000,
            "{\"text\":\"SECRET_NEW\"}",
        );
        let page3 = src
            .poll(&page2.cursor, &src.poll_limits(), T + 4000)
            .expect("third poll");
        let activity: Vec<_> = page3
            .events
            .iter()
            .filter(|e| e.event_type == "session_activity")
            .collect();
        assert_eq!(activity.len(), 1);
        let meta = &activity[0].metadata;
        assert_eq!(meta.get("user_messages"), Some(&Value::from(1)));
        assert_eq!(meta.get("assistant_messages"), Some(&Value::from(0)));
        assert_eq!(meta.get("tool_calls"), Some(&Value::from(0)));
        assert_eq!(meta.get("tool_failures"), Some(&Value::from(0)));
        assert_eq!(meta.get("window_secs"), Some(&Value::from(60)));
        let leaked = serialized_emitted(&page3.events);
        assert!(!leaked.contains("SECRET_NEW"));
        assert!(!leaked.contains("ses_active_busy"));
    }

    #[test]
    fn messages_and_tools_count_once_and_tools_count_on_terminal() {
        let db = TestDb::new();
        let mut src = source_for(&db, &SqliteShadowConfig::default());
        let boot = src
            .poll(&OpenCodeCursor::default(), &src.poll_limits(), T)
            .expect("bootstrap empty");
        assert!(boot.events.is_empty());
        let cursor = boot.cursor;

        db.insert_session(
            "ses_work",
            Some("{\"id\":\"model-a\"}"),
            T + 1000,
            T + 1000,
            Some(T + 1000),
            None,
            None,
            None,
        );
        db.insert_message(
            "m_u1",
            "ses_work",
            "user",
            T + 2000,
            T + 2000,
            "SECRET_PROMPT_ONE",
        );
        db.insert_message(
            "m_u2",
            "ses_work",
            "user",
            T + 2500,
            T + 2500,
            "SECRET_PROMPT_TWO",
        );
        db.insert_message(
            "m_a1",
            "ses_work",
            "assistant",
            T + 3000,
            T + 3000,
            "SECRET_ANSWER_ONE",
        );
        db.insert_message(
            "m_a2",
            "ses_work",
            "assistant",
            T + 3200,
            T + 3200,
            "SECRET_ANSWER_TWO",
        );
        db.insert_message(
            "m_a3",
            "ses_work",
            "assistant",
            T + 3400,
            T + 3400,
            "SECRET_ANSWER_THREE",
        );
        db.insert_message(
            "m_sys",
            "ses_work",
            "system",
            T + 3500,
            T + 3500,
            "SECRET_SYSTEM",
        );
        db.insert_message(
            "m_idle",
            "ses_work",
            "idle",
            T + 3600,
            T + 3600,
            "{\"outcome\":\"succeeded\"}",
        );
        db.insert_part(
            "m_a1",
            "ses_work",
            0,
            "tool",
            T + 4100,
            T + 4100,
            &tool_data("running", "SECRET_CMD_ARGS_RESULT"),
        );
        db.insert_part(
            "m_a2",
            "ses_work",
            0,
            "tool",
            T + 4200,
            T + 4200,
            &tool_data("running", "SECRET_CMD2"),
        );
        db.insert_part(
            "m_a3",
            "ses_work",
            0,
            "text",
            T + 4300,
            T + 4300,
            "{\"text\":\"SECRET_REASONING_TEXT\"}",
        );

        let page1 = src
            .poll(&cursor, &src.poll_limits(), T + 5000)
            .expect("poll running tools");
        assert_eq!(count_type(&page1.events, "session_started"), 1);
        let acts1: Vec<_> = page1
            .events
            .iter()
            .filter(|e| e.event_type == "session_activity")
            .collect();
        assert_eq!(
            acts1.len(),
            1,
            "one consolidated activity event per session/window"
        );
        assert_eq!(
            acts1[0].metadata.get("user_messages"),
            Some(&Value::from(2))
        );
        assert_eq!(
            acts1[0].metadata.get("assistant_messages"),
            Some(&Value::from(3))
        );
        assert_eq!(
            acts1[0].metadata.get("tool_calls"),
            Some(&Value::from(0)),
            "running tools are not counted"
        );
        assert_eq!(page1.cursor.open_tools.len(), 2);
        let json1 = serialized_all(&page1.events, &page1.cursor);
        for s in [
            "SECRET_PROMPT_ONE",
            "SECRET_ANSWER_ONE",
            "SECRET_CMD_ARGS_RESULT",
            "SECRET_REASONING_TEXT",
            "SECRET_SYSTEM",
        ] {
            assert!(!json1.contains(s), "content leaked: {s}");
        }

        // Tools become terminal later.
        db.update_part(
            "m_a1",
            0,
            T + 5200,
            &tool_data("completed", "SECRET_CMD_ARGS_RESULT"),
        );
        db.update_part("m_a2", 0, T + 5300, &tool_data("error", "SECRET_ERR_BODY"));
        let page2 = src
            .poll(&page1.cursor, &src.poll_limits(), T + 6000)
            .expect("poll terminal tools");
        let acts2: Vec<_> = page2
            .events
            .iter()
            .filter(|e| e.event_type == "session_activity")
            .collect();
        assert_eq!(acts2.len(), 1);
        assert_eq!(
            acts2[0].metadata.get("user_messages"),
            Some(&Value::from(0))
        );
        assert_eq!(
            acts2[0].metadata.get("assistant_messages"),
            Some(&Value::from(0))
        );
        assert_eq!(acts2[0].metadata.get("tool_calls"), Some(&Value::from(2)));
        assert_eq!(
            acts2[0].metadata.get("tool_failures"),
            Some(&Value::from(1))
        );
        assert!(page2.cursor.open_tools.is_empty());

        // Polling again yields nothing and never recounts messages/tools.
        let page3 = src
            .poll(&page2.cursor, &src.poll_limits(), T + 7000)
            .expect("stable poll");
        assert!(
            page3.events.is_empty(),
            "no double counting: {:?}",
            page3.events
        );
        let all_ids: Vec<String> = page1
            .events
            .iter()
            .chain(page2.events.iter())
            .map(|e| e.event_id.clone())
            .collect();
        let mut unique = all_ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), all_ids.len(), "event ids unique across pages");
    }

    #[test]
    fn late_message_and_open_tool_updates_reconcile_without_duplicates() {
        let db = TestDb::new();
        let mut src = source_for(&db, &SqliteShadowConfig::default());
        let boot = src
            .poll(&OpenCodeCursor::default(), &src.poll_limits(), T)
            .expect("bootstrap");
        let mut cursor = boot.cursor;

        db.insert_session(
            "ses_late",
            Some("{\"id\":\"m-late\"}"),
            T + 1000,
            T + 1000,
            Some(T + 1000),
            None,
            None,
            None,
        );
        db.insert_message("m_1", "ses_late", "user", T + 2000, T + 2000, "x");
        db.insert_part(
            "m_1",
            "ses_late",
            0,
            "tool",
            T + 3000,
            T + 3000,
            &tool_data("running", "SECRET"),
        );
        let page1 = src
            .poll(&cursor, &src.poll_limits(), T + 5000)
            .expect("poll1");
        cursor = page1.cursor;
        let act1 = page1
            .events
            .iter()
            .find(|e| e.event_type == "session_activity")
            .expect("activity1");
        assert_eq!(act1.metadata.get("user_messages"), Some(&Value::from(1)));
        assert_eq!(act1.metadata.get("tool_calls"), Some(&Value::from(0)));

        // Late message backdated inside the overlap window, below the scan watermark.
        db.insert_message(
            "m_late",
            "ses_late",
            "user",
            T + 2500,
            T + 2500,
            "SECRET_LATE",
        );
        // Tool completes without advancing time_updated (only open-tool reconciliation finds it).
        db.update_part("m_1", 0, T + 3000, &tool_data("completed", "SECRET"));

        let page2 = src
            .poll(&cursor, &src.poll_limits(), T + 6000)
            .expect("poll2 reconcile");
        cursor = page2.cursor.clone();
        let act2 = page2
            .events
            .iter()
            .find(|e| e.event_type == "session_activity")
            .expect("activity2");
        assert_eq!(act2.metadata.get("user_messages"), Some(&Value::from(1)));
        assert_eq!(act2.metadata.get("tool_calls"), Some(&Value::from(1)));
        let leaked = serialized_all(&page2.events, &page2.cursor);
        assert!(!leaked.contains("SECRET_LATE"));

        let page3 = src
            .poll(&cursor, &src.poll_limits(), T + 7000)
            .expect("poll3 stable");
        assert!(
            page3.events.is_empty(),
            "reconciled rows are deduped: {:?}",
            page3.events
        );
    }

    #[test]
    fn two_sessions_same_summary_get_distinct_event_ids_and_cursor_roundtrip_is_idempotent() {
        let db = TestDb::new();
        let mut src = source_for(&db, &SqliteShadowConfig::default());
        let boot = src
            .poll(&OpenCodeCursor::default(), &src.poll_limits(), T)
            .expect("bootstrap");
        let base_cursor = boot.cursor;

        db.insert_session(
            "ses_alpha",
            Some("{\"id\":\"same-model\"}"),
            T + 1000,
            T + 1000,
            Some(T + 1000),
            None,
            None,
            None,
        );
        db.insert_session(
            "ses_beta",
            Some("{\"id\":\"same-model\"}"),
            T + 1000,
            T + 1000,
            Some(T + 1000),
            None,
            None,
            None,
        );

        let page1 = src
            .poll(&base_cursor, &src.poll_limits(), T + 2000)
            .expect("poll1");
        let started: Vec<_> = page1
            .events
            .iter()
            .filter(|e| e.event_type == "session_started")
            .collect();
        assert_eq!(started.len(), 2);
        assert_ne!(started[0].event_id, started[1].event_id);
        assert_ne!(
            started[0].metadata.get("session_alias"),
            started[1].metadata.get("session_alias")
        );

        let json = page1.cursor.to_json().expect("cursor to json");
        let restored = OpenCodeCursor::from_json(&json).expect("cursor from json");
        assert_eq!(restored, page1.cursor);
        let page2 = src
            .poll(&restored, &src.poll_limits(), T + 3000)
            .expect("poll restored cursor");
        assert!(
            page2.events.is_empty(),
            "restored cursor must not duplicate events"
        );

        // Re-polling the original pre-event cursor deterministically yields the same event ids.
        let replay = src
            .poll(&base_cursor, &src.poll_limits(), T + 2000)
            .expect("replay poll");
        let replay_started: Vec<_> = replay
            .events
            .iter()
            .filter(|e| e.event_type == "session_started")
            .collect();
        assert_eq!(
            started
                .iter()
                .map(|e| e.event_id.clone())
                .collect::<Vec<_>>(),
            replay_started
                .iter()
                .map(|e| e.event_id.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(page1.cursor, replay.cursor);
    }

    #[test]
    fn privacy_filters_content_and_bounds_sizes_and_sanitizes_model() {
        let db = TestDb::new();
        let secret_values = [
            "sk-supersecret1234567890abcdef",
            "Bearer TOKEN_SECRET_ABC",
            "SECRET_PROMPT_TEXT",
            "SECRET_REPLY_TEXT",
            "SECRET_TOOL_COMMAND",
            "SECRET_TOOL_ARGS",
            "SECRET_TOOL_RESULT",
            "SECRET_TOOL_ERROR",
            "SECRET_REASONING",
            "SECRET_TITLE",
            "/home/example-user/secret-project-path",
            "https://secret.example.com/token",
        ];
        let mut src = source_for(&db, &SqliteShadowConfig::default());
        let boot = src
            .poll(&OpenCodeCursor::default(), &src.poll_limits(), T)
            .expect("privacy bootstrap");
        assert!(boot.events.is_empty());
        db.insert_session(
            "ses_privacy",
            Some("{\"id\":\"bad model id sk-supersecret1234567890abcdef\",\"providerID\":\"p\"}"),
            T + 1000,
            T + 1000,
            Some(T + 1000),
            None,
            None,
            None,
        );
        db.conn()
            .execute(
                "UPDATE session_v2 SET title = ?1, directory = ?2, project_id = 'SECRET_PROJECT_ID' WHERE id = 'ses_privacy'",
                rusqlite::params![secret_values[9], secret_values[10]],
            )
            .expect("update title/dir");
        db.insert_message(
            "m_priv_user",
            "ses_privacy",
            "user",
            T + 2000,
            T + 2000,
            &format!("{{\"text\":\"{} {}\"}}", secret_values[2], secret_values[0]),
        );
        db.insert_message(
            "m_priv_asst",
            "ses_privacy",
            "assistant",
            T + 2100,
            T + 2100,
            &format!(
                "{{\"text\":\"{} {}\",\"reasoning\":\"{}\"}}",
                secret_values[3], secret_values[1], secret_values[8]
            ),
        );
        db.insert_part(
            "m_priv_asst",
            "ses_privacy",
            0,
            "tool",
            T + 2200,
            T + 2300,
            &format!(
                "{{\"state\":{{\"status\":\"failed\",\"output\":\"{}\",\"error\":\"{}\"}},\"input\":{{\"command\":\"{}\",\"args\":\"{}\"}},\"name\":\"{}\",\"url\":\"{}\"}}",
                secret_values[6], secret_values[7], secret_values[4], secret_values[5], secret_values[8], secret_values[11]
            ),
        );
        db.insert_part(
            "m_priv_asst",
            "ses_privacy",
            1,
            "text",
            T + 2400,
            T + 2400,
            &format!("{{\"text\":\"{}\"}}", secret_values[3]),
        );

        let page = src
            .poll(&boot.cursor, &src.poll_limits(), T + 5000)
            .expect("privacy poll");
        assert!(!page.events.is_empty());

        let all = serialized_all(&page.events, &page.cursor);
        for secret in secret_values {
            assert!(!all.contains(secret), "sensitive content leaked: {secret}");
        }
        let emitted = serialized_emitted(&page.events);
        for raw in [
            "ses_privacy",
            "m_priv_user",
            "m_priv_asst",
            "SECRET_PROJECT_ID",
        ] {
            assert!(!emitted.contains(raw), "raw native id leaked: {raw}");
        }

        for ev in &page.events {
            assert!(ev.summary.chars().count() <= super::super::MAX_SUMMARY_CHARS);
            let meta_json = serde_json::to_string(&ev.metadata).expect("meta json");
            assert!(meta_json.len() <= super::super::MAX_METADATA_BYTES);
            let ev_json = serde_json::to_string(ev).expect("event json");
            assert!(ev_json.len() <= super::super::MAX_EVENT_BYTES);
            assert_eq!(ev.metadata.get("schema_version"), Some(&Value::from(2)));
            assert_eq!(
                ev.metadata.get("transport").and_then(|v| v.as_str()),
                Some("sqlite")
            );
            assert_eq!(
                ev.metadata.get("kind").and_then(|v| v.as_str()),
                Some("execution")
            );
            assert_eq!(
                ev.metadata.get("provider").and_then(|v| v.as_str()),
                Some("opencode")
            );
            assert_eq!(
                ev.metadata.get("model").and_then(|v| v.as_str()),
                Some("unknown")
            );
            let alias = ev
                .metadata
                .get("session_alias")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            assert!(alias.starts_with("oc_") && alias.len() == 19);
            let bus = ev.to_bus_event();
            assert_eq!(bus.agent, ev.agent);
            assert_eq!(bus.event_type, ev.event_type);
            assert_eq!(bus.summary, ev.summary);
            assert_eq!(bus.project, Some(ev.project.clone()));
            assert_eq!(bus.state, Some(ev.state.clone()));
            assert_eq!(bus.metadata, ev.metadata);
            assert_eq!(bus.ts, ev.ts);
            assert_eq!(bus.run_id, None);
            assert!(ev.ts.ends_with('Z'));
        }
        let failed = page
            .events
            .iter()
            .find(|e| e.event_type == "session_activity")
            .expect("activity");
        assert_eq!(failed.metadata.get("tool_failures"), Some(&Value::from(1)));
        assert_eq!(failed.metadata.get("tool_calls"), Some(&Value::from(1)));
    }

    #[test]
    fn configurable_busy_timeout_and_conservative_lifecycle_states() {
        let db = TestDb::new();
        let cfg = SqliteShadowConfig {
            busy_timeout_ms: 175,
            ..Default::default()
        };
        let mut src = source_for(&db, &cfg);
        assert_eq!(src.reader.busy_timeout_ms(), 175);
        let boot = src
            .poll(&OpenCodeCursor::default(), &src.poll_limits(), T)
            .expect("bootstrap");

        // Session created and failed between two polls: started + failed, no Success/Crashed.
        db.insert_session(
            "ses_fail",
            Some("{\"id\":\"model-v1\"}"),
            T + 1000,
            T + 1500,
            Some(T + 1000),
            Some(T + 1500),
            None,
            Some("failed"),
        );
        let page1 = src
            .poll(&boot.cursor, &src.poll_limits(), T + 2000)
            .expect("poll opaque failure");
        assert_eq!(count_type(&page1.events, "session_started"), 1);
        assert_eq!(count_type(&page1.events, "session_failed"), 1);
        let failed = page1
            .events
            .iter()
            .find(|e| e.event_type == "session_failed")
            .expect("failed event");
        assert_eq!(failed.state, "Pending");
        assert_eq!(failed.metadata.get("outcome"), Some(&Value::from("failed")));
        for ev in &page1.events {
            assert_ne!(ev.state, "Success");
            assert_ne!(ev.state, "Crashed");
        }

        // Model change + archive transition, idle timestamp unchanged.
        db.update_session(
            "ses_fail",
            Some("{\"id\":\"model-v2\"}"),
            T + 2500,
            Some(T + 1000),
            Some(T + 1500),
            Some(T + 2500),
            Some("failed"),
        );
        let page2 = src
            .poll(&page1.cursor, &src.poll_limits(), T + 3000)
            .expect("poll archive");
        let model_change = page2
            .events
            .iter()
            .find(|e| e.event_type == "session_model_changed")
            .expect("model changed");
        assert_eq!(model_change.state, "Running");
        assert_eq!(
            model_change.metadata.get("model").and_then(|v| v.as_str()),
            Some("model-v2")
        );
        let archived = page2
            .events
            .iter()
            .find(|e| e.event_type == "session_archived")
            .expect("archived");
        assert_eq!(archived.state, "Pending");
        assert_eq!(
            count_type(&page2.events, "session_failed"),
            0,
            "unchanged idle not re-emitted"
        );

        // Busy advance after idle -> session_resumed.
        db.update_session(
            "ses_fail",
            Some("{\"id\":\"model-v2\"}"),
            T + 3500,
            Some(T + 3500),
            Some(T + 1500),
            Some(T + 2500),
            Some("failed"),
        );
        let page3 = src
            .poll(&page2.cursor, &src.poll_limits(), T + 4000)
            .expect("poll resumed");
        assert_eq!(count_type(&page3.events, "session_resumed"), 1);
        let resumed = page3
            .events
            .iter()
            .find(|e| e.event_type == "session_resumed")
            .expect("resumed");
        assert_eq!(resumed.state, "Running");
    }

    #[test]
    fn direct_event_builder_enforces_size_and_redaction_limits() {
        let long_summary = format!("session oc_0123456789abcdef {}", "x".repeat(600));
        let ctx = EventContext {
            salt: b"salt",
            source: "opencode",
            provider: "opencode",
            agent: "shadow-opencode",
            project: "gestalt",
            generation: 1,
        };
        let extra_static: Vec<(&str, Value)> = vec![
            ("k0", Value::from("y".repeat(5000))),
            ("k1", Value::from("y".repeat(5000))),
        ];
        let event = build_event(
            &ctx,
            "ses_raw_id",
            "{\"id\":\"valid-model-1\"}",
            "session_activity",
            "Running",
            "key:1",
            T,
            &long_summary,
            &extra_static,
        )
        .expect("bounded event");
        assert!(event.summary.chars().count() <= super::super::MAX_SUMMARY_CHARS);
        assert!(
            serde_json::to_string(&event.metadata).expect("meta").len()
                <= super::super::MAX_METADATA_BYTES
        );
        assert!(
            serde_json::to_string(&event).expect("event").len() <= super::super::MAX_EVENT_BYTES
        );
        assert!(
            event.metadata.get("k0").is_none(),
            "oversized metadata falls back to minimal"
        );
        assert_eq!(
            event.metadata.get("session_alias").and_then(|v| v.as_str()),
            Some(pseudonymize_session_id(b"salt", "ses_raw_id").as_str())
        );

        let redacted = build_event(
            &ctx,
            "ses_raw_id",
            "{\"id\":\"valid-model-1\"}",
            "session_idle",
            "Pending",
            "key:2",
            T,
            "token sk-1234567890abcdef and Authorization: Bearer supersupersecret",
            &[],
        )
        .expect("redacted event");
        assert!(!redacted.summary.contains("sk-1234567890abcdef"));
        assert!(!redacted.summary.contains("supersupersecret"));
        assert!(redacted.summary.contains("[REDACTED]"));
    }

    #[test]
    fn pagination_respects_max_rows_and_never_skips_or_duplicates() {
        let db = TestDb::new();
        let cfg = SqliteShadowConfig {
            max_rows_per_poll: 2,
            ..Default::default()
        };
        let mut src = source_for(&db, &cfg);
        let boot = src
            .poll(&OpenCodeCursor::default(), &PollLimits::new(2), T)
            .expect("bootstrap");
        let mut cursor = boot.cursor;

        db.insert_session(
            "ses_page",
            Some("{\"id\":\"m\"}"),
            T + 1000,
            T + 1000,
            Some(T + 1000),
            None,
            None,
            None,
        );
        for i in 0..7 {
            db.insert_message(
                &format!("m_p{i}"),
                "ses_page",
                "user",
                T + 2000 + i,
                T + 2000 + i,
                "SECRET",
            );
        }
        let limits = PollLimits::new(2);
        let mut all_events = Vec::new();
        let mut saw_more = false;
        let mut iterations = 0;
        loop {
            iterations += 1;
            assert!(iterations <= 20, "pagination did not converge");
            let page = src
                .poll(&cursor, &limits, T + 10_000 + iterations * 100)
                .expect("page poll");
            assert!(
                page.rows_scanned <= 2,
                "row budget exceeded: {}",
                page.rows_scanned
            );
            saw_more |= page.has_more;
            all_events.extend(page.events);
            cursor = page.cursor;
            if !page.has_more {
                break;
            }
        }
        assert!(saw_more, "expected has_more on early pages");
        assert_eq!(count_type(&all_events, "session_started"), 1);
        let activity: Vec<_> = all_events
            .iter()
            .filter(|e| e.event_type == "session_activity")
            .collect();
        assert_eq!(
            activity.len(),
            1,
            "activity consolidates after draining pages"
        );
        assert_eq!(
            activity[0].metadata.get("user_messages"),
            Some(&Value::from(7))
        );
        let mut ids: Vec<_> = all_events.iter().map(|e| e.event_id.clone()).collect();
        let total = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), total);
        let stable = src
            .poll(&cursor, &limits, T + 20_000)
            .expect("final stable poll");
        assert!(stable.events.is_empty());
    }

    #[test]
    fn wal_database_with_concurrent_writer_polls_without_failure() {
        let db = TestDb::new_wal();
        db.insert_session(
            "ses_wal",
            Some("{\"id\":\"wal-model\"}"),
            T,
            T,
            Some(T),
            None,
            None,
            None,
        );
        let mut src = source_for(&db, &SqliteShadowConfig::default());
        let boot = src
            .poll(&OpenCodeCursor::default(), &src.poll_limits(), T + 1000)
            .expect("bootstrap wal");
        let mut cursor = boot.cursor;

        let path = db.path().to_path_buf();
        let writer = std::thread::spawn(move || -> Result<(), String> {
            let conn = Connection::open(&path).map_err(|e| e.to_string())?;
            conn.busy_timeout(std::time::Duration::from_millis(200))
                .map_err(|e| e.to_string())?;
            for i in 0..40i64 {
                conn.execute(
                    "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES (?1, ?2, 'user', 0, ?3, ?3, '{\"text\":\"SECRET_WAL\"}')",
                    rusqlite::params![format!("m_wal_{i}"), "ses_wal", T + 2000 + i],
                ).map_err(|e| e.to_string())?;
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            Ok(())
        });

        // Poll concurrently with the writer (bounded loop).
        let mut polls = 0;
        let mut total_users: u64 = 0;
        let add_users = |events: &[ShadowEvent], total: &mut u64| {
            for ev in events.iter().filter(|e| e.event_type == "session_activity") {
                if let Some(v) = ev.metadata.get("user_messages").and_then(|v| v.as_u64()) {
                    *total += v;
                }
            }
        };
        for _ in 0..80 {
            let page = src
                .poll(&cursor, &src.poll_limits(), T + 5000 + polls as i64 * 10)
                .expect("poll under wal writer");
            assert!(page.events.iter().all(|e| !serde_json::to_string(e)
                .unwrap_or_default()
                .contains("SECRET_WAL")));
            add_users(&page.events, &mut total_users);
            cursor = page.cursor;
            polls += 1;
        }
        writer
            .join()
            .expect("writer thread join")
            .expect("writer succeeded");
        // Drain remaining rows after writer finishes.
        for _ in 0..10 {
            let page = src
                .poll(&cursor, &src.poll_limits(), T + 20_000 + polls as i64 * 10)
                .expect("drain wal");
            add_users(&page.events, &mut total_users);
            cursor = page.cursor;
            polls += 1;
            if !page.has_more {
                break;
            }
        }
        // One more poll flushes any pending aggregation.
        let final_page = src
            .poll(&cursor, &src.poll_limits(), T + 30_000)
            .expect("final wal poll");
        add_users(&final_page.events, &mut total_users);
        assert_eq!(
            total_users, 40,
            "all concurrent messages counted exactly once"
        );
    }

    #[test]
    fn typed_errors_for_missing_or_incompatible_database() {
        let src_cfg = SqliteSourceConfig {
            name: "opencode".to_string(),
            adapter: "opencode".to_string(),
            path: "/tmp/gestalt_shadow_missing_file_does_not_exist_12345.db".to_string(),
            enabled: true,
        };
        let err = OpenCodeSource::new(&src_cfg, &SqliteShadowConfig::default()).err();
        assert!(matches!(
            err,
            Some(ShadowSourceError::OpenFailed(_)) | Some(ShadowSourceError::Busy(_))
        ));

        let traversal = SqliteSourceConfig {
            path: "../escape.db".to_string(),
            ..src_cfg.clone()
        };
        let err = OpenCodeSource::new(&traversal, &SqliteShadowConfig::default()).err();
        assert!(matches!(err, Some(ShadowSourceError::PathTraversal(_))));

        let empty = SqliteSourceConfig {
            path: "   ".to_string(),
            ..src_cfg
        };
        let err = OpenCodeSource::new(&empty, &SqliteShadowConfig::default()).err();
        assert!(matches!(err, Some(ShadowSourceError::InvalidPath(_))));
    }
}
