//! Windows-native SQLite shadow collector profile (F08-07).
//!
//! `gestalt observe collect --profile windows-sqlite` polls read-only SQLite
//! sources (OpenCode, T3 projections) using durable cursors and a local outbox
//! (`gestalt_state::ShadowStore`), then delivers events in bounded batches to
//! `POST {bus_url}/api/events/batch`.
//!
//! The legacy log-tail collector (`commands::shadow::run_collect`) is kept
//! untouched. This profile is fail-open: source/DB/HTTP errors are logged and
//! surfaced in the cycle summary, while undelivered events stay in the outbox
//! with deterministic backoff.

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use gestalt_router::perf_tuning::AdaptivePoller;
use gestalt_router::shadow::{
    OpenCodeCursor, OpenCodeSource, PollLimits, ShadowEvent, SqliteShadowConfig,
    SqliteSourceConfig, T3Cursor, T3Source,
};
use gestalt_router::shadow_collector::ShadowCollectorConfig;
use gestalt_state::{
    BatchOutboxOutcome, BatchPageEvent, OutboxStats, ShadowOutboxItem, ShadowStore,
    XavierDeliveryStats,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// CLI profile name for this collector.
pub const PROFILE_WINDOWS_SQLITE: &str = "windows-sqlite";

/// Default state DB file name under `~/.gestalt/`.
const DEFAULT_STATE_DB_FILE: &str = "shadow-collector.db";
/// Environment override for the local state DB path.
pub const STATE_DB_ENV: &str = "GESTALT_SHADOW_STATE_DB";

/// Cursor partition stored in `shadow_cursors`.
const CURSOR_PARTITION: &str = "v1";

/// Maximum SQLite pages consumed per source per cycle (bounded in `--once`).
const MAX_PAGES_PER_CYCLE: usize = 10;
/// Bus endpoint accepts micro-batches; never send more than 32 events at once.
const MAX_BUS_BATCH: usize = 32;
/// Maximum outbox flush rounds per cycle (bounded work when backlog is large).
const MAX_FLUSH_ROUNDS: usize = 16;
/// HTTP timeout for a single batch delivery attempt.
const BUS_POST_TIMEOUT: Duration = Duration::from_secs(5);

/// Minimum retry delay after a failed outbox delivery (5 minutes).
pub const MIN_RETRY_BACKOFF_SECS: i64 = 300;
/// Maximum deterministic retry delay (1 hour).
pub const MAX_RETRY_BACKOFF_SECS: i64 = 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqliteAdapterKind {
    OpenCode,
    T3,
}

impl SqliteAdapterKind {
    /// Maps configured adapter names onto supported SQLite adapters.
    pub fn parse(adapter: &str) -> Option<Self> {
        match adapter.trim().to_ascii_lowercase().as_str() {
            "opencode" | "opencode_v2" => Some(Self::OpenCode),
            "t3" | "t3_projection_v2" => Some(Self::T3),
            _ => None,
        }
    }

    pub fn entity(self) -> &'static str {
        match self {
            Self::OpenCode => "opencode",
            Self::T3 => "t3",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenCode => "opencode",
            Self::T3 => "t3",
        }
    }

    /// Stable adapter version persisted in `shadow_sources`.
    pub fn adapter_version(self) -> &'static str {
        match self {
            Self::OpenCode => "opencode:v1",
            Self::T3 => "t3:v1",
        }
    }
}

/// Resolved local state DB path plus whether it came from the default location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedStateDb {
    pub path: PathBuf,
    pub is_default: bool,
}

/// Resolves `--state-db` > `GESTALT_SHADOW_STATE_DB` > `~/.gestalt/shadow-collector.db`.
pub fn resolve_state_db_path(explicit: Option<&Path>) -> Result<ResolvedStateDb> {
    if let Some(path) = explicit {
        if path.as_os_str().is_empty() {
            return Err(anyhow!("--state-db path must not be empty"));
        }
        return Ok(ResolvedStateDb {
            path: path.to_path_buf(),
            is_default: false,
        });
    }
    if let Ok(raw) = std::env::var(STATE_DB_ENV) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(ResolvedStateDb {
                path: PathBuf::from(trimmed),
                is_default: false,
            });
        }
    }
    let home = home::home_dir().ok_or_else(|| {
        anyhow!(
            "cannot resolve home directory for default shadow state DB; set {STATE_DB_ENV} or pass --state-db"
        )
    })?;
    Ok(ResolvedStateDb {
        path: home.join(".gestalt").join(DEFAULT_STATE_DB_FILE),
        is_default: true,
    })
}

/// Loads `.gestalt/collectors.toml` and validates the `[sqlite]` profile section.
pub fn load_sqlite_config(repo_root: &Path) -> Result<(ShadowCollectorConfig, SqliteShadowConfig)> {
    let config = ShadowCollectorConfig::load_or_default(repo_root).map_err(anyhow::Error::msg)?;
    let sqlite = config.sqlite.clone().ok_or_else(|| {
        anyhow!(
            "missing [sqlite] section in {}/.gestalt/collectors.toml (required for --profile windows-sqlite)",
            repo_root.display()
        )
    })?;
    if !sqlite.enabled {
        return Err(anyhow!(
            "[sqlite].enabled = false in {}/.gestalt/collectors.toml; windows-sqlite profile is disabled",
            repo_root.display()
        ));
    }
    Ok((config, sqlite))
}

/// One receipt returned by `POST /api/events/batch` for a positional event.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct BatchReceipt {
    #[serde(default)]
    pub accepted: bool,
    #[serde(default)]
    pub duplicate: bool,
    #[serde(default)]
    pub seq: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct BatchResponse {
    #[serde(default)]
    receipts: Vec<BatchReceipt>,
}

/// Per-position delivery outcome derived from the bus receipts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryOutcome {
    Acked,
    Failed,
}

/// Builds the JSON array body for `/api/events/batch` from outbox payloads.
pub fn build_batch_body(payloads: &[&str]) -> Result<String, String> {
    let mut values = Vec::with_capacity(payloads.len());
    for (idx, raw) in payloads.iter().enumerate() {
        let value: Value = serde_json::from_str(raw)
            .map_err(|e| format!("outbox payload at position {idx} is not valid JSON: {e}"))?;
        values.push(value);
    }
    serde_json::to_string(&values).map_err(|e| format!("failed to serialize batch: {e}"))
}

/// Parses the bus batch response, returning receipts in positional order.
pub fn parse_batch_response(body: &str) -> Result<Vec<BatchReceipt>, String> {
    let parsed: BatchResponse =
        serde_json::from_str(body).map_err(|e| format!("invalid bus batch response: {e}"))?;
    Ok(parsed.receipts)
}

/// Maps positional receipts onto claimed outbox items. A missing receipt (or
/// one that is neither accepted nor duplicate) is treated as a failed delivery.
pub fn batch_outcomes(item_count: usize, receipts: &[BatchReceipt]) -> Vec<DeliveryOutcome> {
    (0..item_count)
        .map(|idx| match receipts.get(idx) {
            Some(receipt) if receipt.accepted || receipt.duplicate => DeliveryOutcome::Acked,
            _ => DeliveryOutcome::Failed,
        })
        .collect()
}

/// Deterministic retry delay: `max(300s, min(3600s, 2^attempts * 2s))`.
///
/// `attempts` is the failure count already recorded on the outbox row before
/// this failure is marked.
pub fn retry_backoff_secs(attempts: i64) -> i64 {
    let exp = attempts.clamp(0, 20) as u32;
    let exponential = 2i64.saturating_mul(1i64 << exp);
    exponential.clamp(MIN_RETRY_BACKOFF_SECS, MAX_RETRY_BACKOFF_SECS)
}

/// Reads the bus bearer token from `GESTALT_BUS_TOKEN` or `GESTALT_API_TOKEN`.
pub fn bus_auth_token() -> Option<String> {
    ["GESTALT_BUS_TOKEN", "GESTALT_API_TOKEN"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|t| t.trim().to_string())
        .find(|t| !t.is_empty())
}

/// Builds a reqwest client with the bearer token (when valid) and a fixed timeout.
pub fn bus_client_with_token(token: Option<&str>) -> reqwest::Client {
    let mut builder = reqwest::Client::builder().timeout(BUS_POST_TIMEOUT);
    if let Some(token) = token {
        if let Ok(value) = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}")) {
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(reqwest::header::AUTHORIZATION, value);
            builder = builder.default_headers(headers);
        }
    }
    builder.build().unwrap_or_else(|_| reqwest::Client::new())
}

enum SourceAdapter {
    OpenCode(OpenCodeSource),
    T3(T3Source),
}

struct PolledPage {
    events: Vec<ShadowEvent>,
    cursor_json: String,
    has_more: bool,
}

impl SourceAdapter {
    fn entity(&self) -> &'static str {
        match self {
            Self::OpenCode(_) => "opencode",
            Self::T3(_) => "t3",
        }
    }

    fn poll(
        &mut self,
        cursor_json: Option<&str>,
        limits: &PollLimits,
        now_ms: i64,
        source_name: &str,
    ) -> Result<PolledPage, String> {
        match self {
            Self::OpenCode(source) => {
                let cursor = match cursor_json {
                    Some(raw) => match OpenCodeCursor::from_json(raw) {
                        Ok(cursor) => cursor,
                        Err(e) => {
                            tracing::warn!(
                                "[shadow-sqlite] source '{source_name}' has an invalid cursor, resetting: {e}"
                            );
                            OpenCodeCursor::default()
                        },
                    },
                    None => OpenCodeCursor::default(),
                };
                let page = source
                    .poll(&cursor, limits, now_ms)
                    .map_err(|e| e.to_string())?;
                let cursor_json = page.cursor.to_json().map_err(|e| e.to_string())?;
                Ok(PolledPage {
                    events: page.events,
                    cursor_json,
                    has_more: page.has_more,
                })
            },
            Self::T3(source) => {
                let cursor = match cursor_json {
                    Some(raw) => match T3Cursor::from_json(raw) {
                        Ok(cursor) => cursor,
                        Err(e) => {
                            tracing::warn!(
                                "[shadow-sqlite] source '{source_name}' has an invalid cursor, resetting: {e}"
                            );
                            T3Cursor::default()
                        },
                    },
                    None => T3Cursor::default(),
                };
                let page = source
                    .poll(&cursor, limits, now_ms)
                    .map_err(|e| e.to_string())?;
                let cursor_json = page.cursor.to_json().map_err(|e| e.to_string())?;
                Ok(PolledPage {
                    events: page.events,
                    cursor_json,
                    has_more: page.has_more,
                })
            },
        }
    }
}

struct ConfiguredSource {
    cfg: SqliteSourceConfig,
    name: String,
    kind: SqliteAdapterKind,
    adapter_version: &'static str,
    adapter: Option<SourceAdapter>,
}

fn resolved_source_name(cfg: &SqliteSourceConfig, kind: SqliteAdapterKind) -> String {
    let name = cfg.name.trim();
    if name.is_empty() {
        kind.as_str().to_string()
    } else {
        name.to_string()
    }
}

fn build_adapter(
    cfg: &SqliteSourceConfig,
    kind: SqliteAdapterKind,
    sqlite: &SqliteShadowConfig,
    project_id: &str,
) -> Result<SourceAdapter, String> {
    let project = project_id.trim();
    let adapter = match kind {
        SqliteAdapterKind::OpenCode => {
            let mut source = OpenCodeSource::new(cfg, sqlite).map_err(|e| e.to_string())?;
            if !project.is_empty() {
                source = source.with_project(project);
            }
            SourceAdapter::OpenCode(source)
        },
        SqliteAdapterKind::T3 => {
            let mut source = T3Source::new(cfg, sqlite).map_err(|e| e.to_string())?;
            if !project.is_empty() {
                source = source.with_project(project);
            }
            SourceAdapter::T3(source)
        },
    };
    Ok(adapter)
}

fn truncate_error(msg: &str) -> String {
    let cleaned = msg.replace(['\r', '\n'], " ");
    cleaned.chars().take(240).collect()
}

fn init_sources(
    sqlite: &SqliteShadowConfig,
    project_id: &str,
    store: &ShadowStore,
) -> (Vec<ConfiguredSource>, Vec<String>) {
    let mut sources = Vec::new();
    let mut warnings = Vec::new();
    for cfg in sqlite.sources.iter().filter(|s| s.enabled) {
        let Some(kind) = SqliteAdapterKind::parse(&cfg.adapter) else {
            let name = if cfg.name.trim().is_empty() {
                cfg.adapter.clone()
            } else {
                cfg.name.trim().to_string()
            };
            let msg = format!(
                "source '{name}': unsupported adapter '{}' (supported: opencode, opencode_v2, t3, t3_projection_v2); skipping",
                cfg.adapter
            );
            tracing::warn!("[shadow-sqlite] {msg}");
            warnings.push(msg);
            continue;
        };
        let name = resolved_source_name(cfg, kind);
        let mut source = ConfiguredSource {
            cfg: cfg.clone(),
            name,
            kind,
            adapter_version: kind.adapter_version(),
            adapter: None,
        };
        match build_adapter(&source.cfg, source.kind, sqlite, project_id) {
            Ok(adapter) => source.adapter = Some(adapter),
            Err(e) => {
                let msg = format!("source '{}' init failed: {e}", source.name);
                tracing::warn!("[shadow-sqlite] {msg}");
                warnings.push(msg);
                let now = Utc::now();
                let _ = store.upsert_source(
                    &source.name,
                    source.adapter_version,
                    Some("degraded"),
                    Some(now),
                    None,
                    Some(&truncate_error(&e)),
                );
            },
        }
        sources.push(source);
    }
    (sources, warnings)
}

#[derive(Debug, Default, Clone, Copy)]
struct PollStats {
    events: usize,
    enqueued: usize,
    warnings: usize,
}

fn poll_sources_cycle(
    sources: &mut [ConfiguredSource],
    sqlite: &SqliteShadowConfig,
    project_id: &str,
    store: &ShadowStore,
    now: DateTime<Utc>,
) -> PollStats {
    let now_ms = now.timestamp_millis();
    let limits = PollLimits::new(sqlite.max_rows_per_poll.max(1));
    let mut stats = PollStats::default();

    for source in sources.iter_mut() {
        if source.adapter.is_none() {
            match build_adapter(&source.cfg, source.kind, sqlite, project_id) {
                Ok(adapter) => source.adapter = Some(adapter),
                Err(e) => {
                    let msg = format!("source '{}' init failed: {e}", source.name);
                    tracing::warn!("[shadow-sqlite] {msg}");
                    stats.warnings += 1;
                    let _ = store.upsert_source(
                        &source.name,
                        source.adapter_version,
                        Some("degraded"),
                        Some(now),
                        None,
                        Some(&truncate_error(&e)),
                    );
                    continue;
                },
            }
        }

        let entity = source.kind.entity();
        let mut cursor_json = match store.get_cursor(&source.name, entity, CURSOR_PARTITION) {
            Ok(Some(cursor)) => Some(cursor.cursor_json),
            Ok(None) => None,
            Err(e) => {
                tracing::warn!(
                    "[shadow-sqlite] failed reading cursor for '{}': {e}",
                    source.name
                );
                stats.warnings += 1;
                None
            },
        };

        let mut source_failed = false;
        let Some(adapter) = source.adapter.as_mut() else {
            continue;
        };

        for page_index in 0..MAX_PAGES_PER_CYCLE {
            let page = match adapter.poll(cursor_json.as_deref(), &limits, now_ms, &source.name) {
                Ok(page) => page,
                Err(e) => {
                    let msg = format!("poll failed for '{}': {e}", source.name);
                    tracing::warn!("[shadow-sqlite] {msg}");
                    stats.warnings += 1;
                    let _ = store.upsert_source(
                        &source.name,
                        source.adapter_version,
                        Some("degraded"),
                        Some(now),
                        None,
                        Some(&truncate_error(&msg)),
                    );
                    source_failed = true;
                    break;
                },
            };

            stats.events += page.events.len();
            let mut serialized_payloads = Vec::with_capacity(page.events.len());
            let mut serialization_failed = false;
            for event in &page.events {
                let bus_event = event.to_bus_event();
                match serde_json::to_string(&bus_event) {
                    Ok(payload) => serialized_payloads.push(payload),
                    Err(e) => {
                        tracing::warn!(
                            "[shadow-sqlite] failed serializing event {}: {e}",
                            event.event_id
                        );
                        stats.warnings += 1;
                        serialization_failed = true;
                    },
                }
            }
            if serialization_failed {
                source_failed = true;
                break;
            }
            let batch_events: Vec<BatchPageEvent<'_>> = page
                .events
                .iter()
                .zip(serialized_payloads.iter())
                .map(|(event, payload)| BatchPageEvent {
                    event_id: &event.event_id,
                    event_type: &event.event_type,
                    payload_json: payload.as_str(),
                })
                .collect();
            match store.record_page_and_cursor_batch(
                &source.name,
                entity,
                CURSOR_PARTITION,
                &page.cursor_json,
                &batch_events,
                now,
            ) {
                Ok(outcome) => {
                    stats.enqueued += outcome.outbox_enqueued;
                },
                Err(e) => {
                    tracing::warn!(
                        "[shadow-sqlite] failed persisting page and cursor for '{}': {e}",
                        source.name
                    );
                    stats.warnings += 1;
                    source_failed = true;
                    break;
                },
            }
            cursor_json = Some(page.cursor_json);
            if !page.has_more {
                break;
            }
            if page_index + 1 == MAX_PAGES_PER_CYCLE {
                tracing::warn!(
                    "[shadow-sqlite] source '{}' reached max pages per cycle ({}); continuing next cycle",
                    source.name,
                    MAX_PAGES_PER_CYCLE
                );
                break;
            }
        }

        if !source_failed {
            let _ = store.upsert_source(
                &source.name,
                source.adapter_version,
                Some("active"),
                Some(now),
                Some(now),
                None,
            );
        }
    }

    stats
}

async fn post_outbox_batch(
    client: &reqwest::Client,
    bus_url: &str,
    items: &[ShadowOutboxItem],
) -> Result<Vec<BatchReceipt>, String> {
    let payloads: Vec<&str> = items
        .iter()
        .map(|item| item.payload_json.as_str())
        .collect();
    let body = build_batch_body(&payloads)?;
    let url = format!("{}/api/events/batch", bus_url.trim_end_matches('/'));
    let response = client
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .map_err(|e| format!("bus request failed: {e}"))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|e| format!("bus response read failed: {e}"))?;
    if !status.is_success() {
        return Err(format!(
            "bus returned HTTP {status}: {}",
            truncate_error(&text)
        ));
    }
    parse_batch_response(&text)
}

#[derive(Debug, Default, Clone, Copy)]
struct FlushStats {
    delivered: usize,
    warnings: usize,
}

async fn flush_outbox(
    client: &reqwest::Client,
    bus_url: &str,
    store: &ShadowStore,
    batch_size: usize,
) -> FlushStats {
    let mut stats = FlushStats::default();
    let batch_size = batch_size.clamp(1, MAX_BUS_BATCH) as i64;

    for _ in 0..MAX_FLUSH_ROUNDS {
        let now = Utc::now();
        let claimed = match store.claim_due_outbox(now, batch_size) {
            Ok(items) => items,
            Err(e) => {
                tracing::warn!("[shadow-sqlite] failed claiming outbox items: {e}");
                stats.warnings += 1;
                break;
            },
        };
        if claimed.is_empty() {
            break;
        }

        let mut stop_after_round = false;
        for chunk in claimed.chunks(MAX_BUS_BATCH) {
            match post_outbox_batch(client, bus_url, chunk).await {
                Ok(receipts) => {
                    let outcomes = batch_outcomes(chunk.len(), &receipts);
                    let ack_time = Utc::now();
                    let mut batch_updates = Vec::with_capacity(chunk.len());
                    for (idx, (item, outcome)) in chunk.iter().zip(outcomes).enumerate() {
                        match outcome {
                            DeliveryOutcome::Acked => {
                                batch_updates.push(BatchOutboxOutcome::Acked {
                                    event_id: &item.event_id,
                                    now: ack_time,
                                });
                            },
                            DeliveryOutcome::Failed => {
                                let next_attempt = ack_time
                                    + ChronoDuration::seconds(retry_backoff_secs(item.attempts));
                                let error = if receipts.get(idx).is_some() {
                                    "bus receipt rejected event"
                                } else {
                                    "bus response missing receipt for event"
                                };
                                batch_updates.push(BatchOutboxOutcome::Failed {
                                    event_id: &item.event_id,
                                    next_attempt_at: next_attempt,
                                    error,
                                });
                                stats.warnings += 1;
                            },
                        }
                    }
                    match store.apply_outbox_outcomes_batch(&batch_updates) {
                        Ok(summary) => {
                            stats.delivered += summary.acked_updated;
                        },
                        Err(e) => {
                            tracing::warn!(
                                "[shadow-sqlite] failed persisting outbox batch outcomes: {e}"
                            );
                            stats.warnings += 1;
                        },
                    }
                },
                Err(error) => {
                    let fail_time = Utc::now();
                    let truncated_error = truncate_error(&error);
                    let batch_updates: Vec<BatchOutboxOutcome<'_>> = chunk
                        .iter()
                        .map(|item| {
                            let next_attempt = fail_time
                                + ChronoDuration::seconds(retry_backoff_secs(item.attempts));
                            BatchOutboxOutcome::Failed {
                                event_id: &item.event_id,
                                next_attempt_at: next_attempt,
                                error: &truncated_error,
                            }
                        })
                        .collect();
                    if let Err(e) = store.apply_outbox_outcomes_batch(&batch_updates) {
                        tracing::warn!("[shadow-sqlite] failed scheduling retry batch: {e}");
                    }
                    stats.warnings += 1;
                    tracing::warn!("[shadow-sqlite] batch delivery failed: {error}");
                    stop_after_round = true;
                    break;
                },
            }
        }
        if stop_after_round || claimed.len() < batch_size as usize {
            break;
        }
    }

    stats
}

/// Runs the `windows-sqlite` collector profile: one cycle with `once`, or an
/// adaptive polling loop until `shutdown` resolves.
pub async fn run_sqlite_collect(
    repo_root: PathBuf,
    once: bool,
    bus_url: Option<String>,
    state_db: Option<PathBuf>,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<()> {
    tokio::pin!(shutdown);
    let (config, sqlite) = load_sqlite_config(&repo_root)?;
    let bus_url = bus_url.unwrap_or_else(|| config.bus_url.clone());
    let resolved_db = resolve_state_db_path(state_db.as_deref())?;
    if let Some(parent) = resolved_db.path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create shadow state DB directory {}",
                    parent.display()
                )
            })?;
        }
    }
    let store = ShadowStore::open(&resolved_db.path).with_context(|| {
        format!(
            "failed to open shadow state DB at {}",
            resolved_db.path.display()
        )
    })?;
    store
        .ensure_schema()
        .context("failed to ensure shadow store schema")?;

    let client = bus_client_with_token(bus_auth_token().as_deref());
    let mut poller = AdaptivePoller::new(config.poll_interval_ms.max(500), 10_000);
    let enabled_sources = sqlite.sources.iter().filter(|s| s.enabled).count();
    let (mut sources, startup_warnings) = init_sources(&sqlite, &config.project_id, &store);
    let mut carried_warnings = startup_warnings.len();

    loop {
        let now = Utc::now();
        let poll_stats = poll_sources_cycle(&mut sources, &sqlite, &config.project_id, &store, now);
        let flush_stats = flush_outbox(&client, &bus_url, &store, sqlite.delivery.batch_size).await;
        let pending = store
            .outbox_stats(Utc::now())
            .map(|stats| stats.pending + stats.claimed + stats.retry)
            .unwrap_or_else(|e| {
                tracing::warn!("[shadow-sqlite] failed computing outbox stats: {e}");
                0
            });
        let warnings = poll_stats.warnings + flush_stats.warnings + carried_warnings;
        carried_warnings = 0;
        println!(
            "[shadow-sqlite] sources={} events={} enqueued={} delivered={} pending={} warnings={} bus={}",
            enabled_sources,
            poll_stats.events,
            poll_stats.enqueued,
            flush_stats.delivered,
            pending,
            warnings,
            bus_url
        );
        if once {
            return Ok(());
        }
        let next_ms = poller.next_interval_ms(poll_stats.events);
        tokio::select! {
            _ = &mut shutdown => return Ok(()),
            _ = tokio::time::sleep(Duration::from_millis(next_ms)) => {},
        }
    }
}

fn empty_outbox_stats() -> OutboxStats {
    OutboxStats::default()
}

fn empty_xavier_stats() -> XavierDeliveryStats {
    XavierDeliveryStats::default()
}

fn outbox_stats_json(stats: &OutboxStats) -> Value {
    json!({
        "pending": stats.pending,
        "claimed": stats.claimed,
        "retry": stats.retry,
        "acked": stats.acked,
        "due": stats.due,
        "oldest_due_at": stats.oldest_due_at,
    })
}

fn xavier_stats_json(stats: &XavierDeliveryStats) -> Value {
    json!({
        "pending": stats.pending,
        "claimed": stats.claimed,
        "retry": stats.retry,
        "sent": stats.sent,
        "verified": stats.verified,
        "due": stats.due,
        "oldest_due_at": stats.oldest_due_at,
    })
}

fn expand_home_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(trimmed)
}

fn collect_cursors_json(store: &ShadowStore) -> Vec<Value> {
    let mut out = Vec::new();
    let Ok(sources) = store.list_sources() else {
        return out;
    };
    for source in sources {
        match store.list_cursors(&source.source) {
            Ok(cursors) => {
                for cursor in cursors {
                    out.push(json!({
                        "source": cursor.source,
                        "entity": cursor.entity,
                        "partition": cursor.partition,
                        "updated_at": cursor.updated_at,
                        "cursor_bytes": cursor.cursor_json.len(),
                    }));
                }
            },
            Err(e) => {
                tracing::warn!(
                    "[shadow-sqlite] failed listing cursors for '{}': {e}",
                    source.source
                );
            },
        }
    }
    out
}

/// Builds the `sqlite` section for `gestalt observe --status`.
///
/// Never opens or creates the state DB when it does not exist.
pub fn build_sqlite_status(config: &ShadowCollectorConfig) -> Value {
    let Some(sqlite) = config.sqlite.as_ref() else {
        return Value::Null;
    };
    let resolved = resolve_state_db_path(None).ok();
    let state_db_path = resolved
        .as_ref()
        .map(|r| r.path.display().to_string())
        .unwrap_or_default();
    let is_default = resolved.as_ref().map(|r| r.is_default).unwrap_or(false);
    let exists = resolved.as_ref().map(|r| r.path.exists()).unwrap_or(false);

    let sources: Vec<Value> = sqlite
        .sources
        .iter()
        .map(|src| {
            let expanded = expand_home_path(&src.path);
            let present = !src.path.trim().is_empty() && expanded.is_file();
            let kind = SqliteAdapterKind::parse(&src.adapter)
                .map(|k| k.as_str())
                .unwrap_or("unsupported");
            json!({
                "name": src.name,
                "adapter": src.adapter,
                "path": expanded.display().to_string(),
                "present": present,
                "enabled": src.enabled,
                "kind": kind,
            })
        })
        .collect();

    let mut tracked = 0i64;
    let mut outbox = empty_outbox_stats();
    let mut xavier = empty_xavier_stats();
    let mut cursors = Vec::new();
    let mut error: Option<String> = None;

    if exists {
        if let Some(res) = &resolved {
            match ShadowStore::open(&res.path) {
                Ok(store) => {
                    let now = Utc::now();
                    match store.outbox_stats(now) {
                        Ok(stats) => {
                            tracked = stats.pending + stats.claimed + stats.retry + stats.acked;
                            outbox = stats;
                        },
                        Err(e) => {
                            error = Some(format!("failed to compute outbox stats: {e}"));
                        },
                    }
                    if let Ok(stats) = store.xavier_delivery_stats(now) {
                        xavier = stats;
                    }
                    cursors = collect_cursors_json(&store);
                },
                Err(e) => {
                    error = Some(format!("failed to open shadow state DB: {e}"));
                },
            }
        }
    }

    json!({
        "enabled": sqlite.enabled,
        "profile": sqlite.profile,
        "state_db_path": state_db_path,
        "state_db_is_default": is_default,
        "state_db_exists": exists,
        "tracked": tracked,
        "sources": sources,
        "outbox": outbox_stats_json(&outbox),
        "xavier": xavier_stats_json(&xavier),
        "cursors": cursors,
        "error": error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn write_collectors(repo: &Path, toml: &str) {
        let dir = repo.join(".gestalt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("collectors.toml"), toml).unwrap();
    }

    #[test]
    fn config_loads_legacy_without_sqlite_section() {
        let dir = tempfile::tempdir().unwrap();
        write_collectors(
            dir.path(),
            r#"
bus_url = "http://127.0.0.1:8081"
project_id = "legacy"
poll_interval_ms = 2500

[[sources]]
name = "codex"
root_dir = "~/.codex/sessions"
extensions = ["jsonl"]
enabled = true
"#,
        );
        let cfg = ShadowCollectorConfig::load_or_default(dir.path()).unwrap();
        assert_eq!(cfg.project_id, "legacy");
        assert_eq!(cfg.sources.len(), 1);
        assert!(cfg.sqlite.is_none());
    }

    #[test]
    fn config_loads_sqlite_section_and_sources() {
        let dir = tempfile::tempdir().unwrap();
        write_collectors(
            dir.path(),
            r#"
bus_url = "http://127.0.0.1:8081"
project_id = "demo"
poll_interval_ms = 1000

[[sources]]
name = "codex"
root_dir = "~/.codex/sessions"
enabled = true

[sqlite]
enabled = true
profile = "windows-sqlite"
bootstrap = "active_only"
active_within_secs = 900
overlap_secs = 120
max_rows_per_poll = 500
busy_timeout_ms = 150

[sqlite.privacy]
capture_content = false
pseudonym_salt_env = "GESTALT_SHADOW_PSEUDONYM_SALT"

[sqlite.delivery]
batch_size = 32
activity_window_secs = 60

[[sqlite.sources]]
name = "opencode"
adapter = "opencode_v2"
path = "~/.local/share/opencode/opencode.db"
enabled = true

[[sqlite.sources]]
name = "t3"
adapter = "t3_projection_v2"
path = "~/.t3/userdata/statev2.sqlite"
enabled = true
"#,
        );
        let (cfg, sqlite) = load_sqlite_config(dir.path()).unwrap();
        assert_eq!(cfg.sources.len(), 1);
        assert_eq!(sqlite.profile, "windows-sqlite");
        assert_eq!(sqlite.bootstrap, "active_only");
        assert_eq!(sqlite.max_rows_per_poll, 500);
        assert_eq!(sqlite.busy_timeout_ms, 150);
        assert_eq!(sqlite.delivery.batch_size, 32);
        assert_eq!(sqlite.sources.len(), 2);
        assert_eq!(sqlite.sources[0].adapter, "opencode_v2");
        assert_eq!(sqlite.sources[1].adapter, "t3_projection_v2");
        assert!(!sqlite.privacy.capture_content);
    }

    #[test]
    fn config_rejects_missing_or_disabled_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        write_collectors(dir.path(), "bus_url = \"http://127.0.0.1:8081\"\n");
        assert!(load_sqlite_config(dir.path()).is_err());

        write_collectors(
            dir.path(),
            "bus_url = \"http://127.0.0.1:8081\"\nproject_id = \"default\"\npoll_interval_ms = 2500\n[sqlite]\nenabled = false\nprofile = \"windows-sqlite\"\n",
        );
        let err = load_sqlite_config(dir.path()).unwrap_err().to_string();
        assert!(err.contains("disabled"));
    }

    #[test]
    fn repo_example_config_stays_valid_toml_with_sqlite_sources() {
        let example = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join(".gestalt")
            .join("collectors.toml.example");
        let raw = std::fs::read_to_string(&example).unwrap();
        let cfg: ShadowCollectorConfig = toml::from_str(&raw).unwrap();
        assert!(!cfg.sources.is_empty(), "legacy sources must remain");
        let sqlite = cfg.sqlite.expect("example must include [sqlite]");
        assert_eq!(sqlite.profile, "windows-sqlite");
        assert!(sqlite.sources.iter().any(|s| s.adapter == "opencode_v2"));
        assert!(sqlite
            .sources
            .iter()
            .any(|s| s.adapter == "t3_projection_v2"));
    }

    #[test]
    fn adapter_kind_maps_supported_names_and_rejects_unknown() {
        assert_eq!(
            SqliteAdapterKind::parse("opencode"),
            Some(SqliteAdapterKind::OpenCode)
        );
        assert_eq!(
            SqliteAdapterKind::parse("OpenCode_V2"),
            Some(SqliteAdapterKind::OpenCode)
        );
        assert_eq!(SqliteAdapterKind::parse("t3"), Some(SqliteAdapterKind::T3));
        assert_eq!(
            SqliteAdapterKind::parse("t3_projection_v2"),
            Some(SqliteAdapterKind::T3)
        );
        assert_eq!(SqliteAdapterKind::parse("mystery"), None);
    }

    #[test]
    fn batch_body_and_receipts_are_positional() {
        let a = r#"{"agent":"shadow-opencode","event_type":"a"}"#;
        let b = r#"{"agent":"shadow-opencode","event_type":"b"}"#;
        let body = build_batch_body(&[a, b]).unwrap();
        let parsed: Vec<Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0]["event_type"], "a");
        assert!(build_batch_body(&["not-json"]).is_err());

        let receipts = parse_batch_response(
            r#"{"status":"ok","accepted":1,"deduped":1,"seqs":[1,2],
                "receipts":[
                    {"accepted":true,"duplicate":false,"seq":1},
                    {"accepted":false,"duplicate":true,"seq":2}
                ]}"#,
        )
        .unwrap();
        assert_eq!(receipts.len(), 2);
        assert_eq!(
            batch_outcomes(2, &receipts),
            vec![DeliveryOutcome::Acked, DeliveryOutcome::Acked]
        );

        let short = parse_batch_response(r#"{"receipts":[{"accepted":true}]}"#).unwrap();
        assert_eq!(
            batch_outcomes(2, &short),
            vec![DeliveryOutcome::Acked, DeliveryOutcome::Failed]
        );
        let rejected = parse_batch_response(
            r#"{"receipts":[{"accepted":false,"duplicate":false,"seq":null}]}"#,
        )
        .unwrap();
        assert_eq!(batch_outcomes(1, &rejected), vec![DeliveryOutcome::Failed]);
        assert!(parse_batch_response("not-json").is_err());
    }

    #[test]
    fn retry_backoff_is_deterministic_with_min_and_cap() {
        assert_eq!(retry_backoff_secs(-1), 300);
        assert_eq!(retry_backoff_secs(0), 300);
        assert_eq!(retry_backoff_secs(7), 300);
        assert_eq!(retry_backoff_secs(8), 512);
        assert_eq!(retry_backoff_secs(9), 1024);
        assert_eq!(retry_backoff_secs(10), 2048);
        assert_eq!(retry_backoff_secs(11), 3600);
        assert_eq!(retry_backoff_secs(80), 3600);
    }

    #[test]
    fn outbox_enqueue_is_idempotent_in_temp_shadow_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = ShadowStore::open(dir.path().join("shadow.db")).unwrap();
        let now = Utc::now();
        let payload = r#"{"agent":"shadow-opencode","event_type":"session_started"}"#;
        assert!(store
            .enqueue_outbox("evt-1", "opencode", "session_started", payload, now, now)
            .unwrap());
        assert!(!store
            .enqueue_outbox("evt-1", "opencode", "session_started", payload, now, now)
            .unwrap());
        let stats = store.outbox_stats(now).unwrap();
        assert_eq!(stats.pending, 1);
        assert_eq!(store.list_outbox(None, 10).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn bus_client_sends_bearer_token() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = r#"{"status":"ok","receipts":[]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            req
        });
        let client = bus_client_with_token(Some("collector-test-token"));
        let resp = client
            .post(format!("http://{addr}/api/events/batch"))
            .json(&serde_json::json!([]))
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success());
        let raw = server.await.unwrap();
        assert!(
            raw.to_ascii_lowercase()
                .contains("authorization: bearer collector-test-token"),
            "collector must send bearer auth header; got: {raw}"
        );
    }

    fn create_test_opencode_db(path: &Path, session_count: usize, now_ms: i64) {
        let conn = rusqlite::Connection::open(path).expect("open opencode test db");
        conn.execute_batch(
            "CREATE TABLE session_v2 (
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
            );",
        )
        .expect("create opencode schema");

        for i in 0..session_count {
            let sid = format!("sess-{i:04}");
            let ts = now_ms - 10_000 + (i as i64);
            conn.execute(
                "INSERT INTO session_v2 (id, model, time_created, time_updated, time_busy, time_idle, time_archived, idle_outcome)
                 VALUES (?1, 'claude-sonnet', ?2, ?2, ?2, NULL, NULL, NULL)",
                rusqlite::params![sid, ts],
            )
            .expect("insert session");
        }
    }

    #[test]
    fn poll_sources_cycle_batches_page_and_cursor_writes_and_handles_duplicates() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let source_db_path = dir.path().join("opencode.db");
        let now = Utc::now();
        let now_ms = now.timestamp_millis();
        let session_count = 40usize;
        create_test_opencode_db(&source_db_path, session_count, now_ms);

        let store = ShadowStore::open(dir.path().join("shadow.db")).unwrap();
        let sqlite = SqliteShadowConfig {
            enabled: true,
            profile: PROFILE_WINDOWS_SQLITE.to_string(),
            bootstrap: "active_only".to_string(),
            active_within_secs: 900,
            overlap_secs: 120,
            max_rows_per_poll: 500,
            busy_timeout_ms: 150,
            sources: vec![SqliteSourceConfig {
                name: "opencode".to_string(),
                adapter: "opencode_v2".to_string(),
                path: source_db_path.to_string_lossy().to_string(),
                enabled: true,
            }],
            ..SqliteShadowConfig::default()
        };

        let (mut sources, startup_warnings) = init_sources(&sqlite, "demo", &store);
        assert!(startup_warnings.is_empty());
        assert_eq!(sources.len(), 1);

        // First poll: ingests all events in 1 page transaction + 1 source status upsert = 2 writes.
        let writes_before = store.db().metrics().write_count.load(Ordering::SeqCst);
        let stats = poll_sources_cycle(&mut sources, &sqlite, "demo", &store, now);
        let writes_used = store.db().metrics().write_count.load(Ordering::SeqCst) - writes_before;

        assert!(
            stats.events >= session_count,
            "expected at least {session_count} events, got {}",
            stats.events
        );
        assert_eq!(stats.enqueued, stats.events);
        assert_eq!(stats.warnings, 0);
        assert_eq!(
            writes_used, 2,
            "1 page batch write + 1 source upsert = 2 writes (not 2N+2)"
        );
        assert_eq!(store.seen_count().unwrap(), stats.events as i64);
        assert_eq!(
            store.outbox_stats(now).unwrap().pending,
            stats.events as i64
        );
        assert!(store
            .get_cursor("opencode", "opencode", CURSOR_PARTITION)
            .unwrap()
            .is_some());

        // Reset cursor to re-poll the exact same rows as duplicates; idempotency must hold
        // with the same bounded transaction count and 0 newly enqueued outbox rows.
        assert!(store
            .delete_cursor("opencode", "opencode", CURSOR_PARTITION)
            .unwrap());
        let writes_before = store.db().metrics().write_count.load(Ordering::SeqCst);
        let dup_stats = poll_sources_cycle(&mut sources, &sqlite, "demo", &store, now);
        let dup_writes = store.db().metrics().write_count.load(Ordering::SeqCst) - writes_before;

        assert_eq!(dup_stats.events, stats.events);
        assert_eq!(
            dup_stats.enqueued, 0,
            "duplicate events must not re-enqueue"
        );
        assert_eq!(dup_stats.warnings, 0);
        assert_eq!(dup_writes, 2);
        assert_eq!(store.seen_count().unwrap(), stats.events as i64);
        assert_eq!(
            store.outbox_stats(now).unwrap().pending,
            stats.events as i64
        );
    }

    async fn spawn_mock_bus(status_line: &'static str, response_body: String) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65_536];
            let _ = stream.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 {status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn flush_outbox_batches_mixed_bus_receipts_in_single_update_transaction() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = ShadowStore::open(dir.path().join("shadow.db")).unwrap();
        let now = Utc::now() - ChronoDuration::seconds(10);

        let count = 32usize;
        let ids: Vec<String> = (0..count).map(|i| format!("flush-evt-{i:02}")).collect();
        let payloads: Vec<String> = (0..count)
            .map(|i| format!(r#"{{"agent":"shadow-opencode","event_type":"turn","seq":{i}}}"#))
            .collect();
        let events: Vec<BatchPageEvent<'_>> = ids
            .iter()
            .zip(payloads.iter())
            .map(|(id, payload)| BatchPageEvent {
                event_id: id.as_str(),
                event_type: "turn",
                payload_json: payload.as_str(),
            })
            .collect();
        store
            .record_page_and_cursor_batch("opencode", "opencode", "v1", "{}", &events, now)
            .unwrap();

        // Build 30 receipts for 32 items:
        // - 0..20: accepted
        // - 20..25: duplicate (also acked)
        // - 25..30: rejected (accepted=false, duplicate=false)
        // - 30..32: missing receipt (treated as failed)
        let mut receipts = Vec::new();
        for i in 0..30 {
            if i < 20 {
                receipts.push(json!({"accepted": true, "duplicate": false, "seq": i + 1}));
            } else if i < 25 {
                receipts.push(json!({"accepted": false, "duplicate": true, "seq": i + 1}));
            } else {
                receipts.push(json!({"accepted": false, "duplicate": false, "seq": null}));
            }
        }
        let body = json!({"status": "ok", "receipts": receipts}).to_string();
        let bus_url = spawn_mock_bus("200 OK", body).await;

        let client = bus_client_with_token(None);
        let writes_before = store.db().metrics().write_count.load(Ordering::SeqCst);
        let stats = flush_outbox(&client, &bus_url, &store, 32).await;
        let writes_used = store.db().metrics().write_count.load(Ordering::SeqCst) - writes_before;

        assert_eq!(stats.delivered, 25);
        assert_eq!(stats.warnings, 7);
        // Round 1: 1 claim + 1 batch outcome update; Round 2: 1 claim (0 due) -> 3 writes total
        // (strictly bounded, versus 35 writes with per-item updates).
        assert!(
            writes_used <= 3,
            "expected <= 3 write transactions for 32-item flush, got {writes_used}"
        );

        for (i, id) in ids.iter().enumerate() {
            let row = store.get_outbox(id).unwrap().unwrap();
            if i < 25 {
                assert_eq!(row.state, "acked");
                assert_eq!(row.attempts, 0);
                assert!(row.last_error.is_none());
            } else if i < 30 {
                assert_eq!(row.state, "retry");
                assert_eq!(row.attempts, 1);
                assert_eq!(
                    row.last_error.as_deref(),
                    Some("bus receipt rejected event")
                );
            } else {
                assert_eq!(row.state, "retry");
                assert_eq!(row.attempts, 1);
                assert_eq!(
                    row.last_error.as_deref(),
                    Some("bus response missing receipt for event")
                );
            }
        }
    }

    #[tokio::test]
    async fn flush_outbox_batches_http_failure_retries_in_single_update_transaction() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = ShadowStore::open(dir.path().join("shadow.db")).unwrap();
        let now = Utc::now() - ChronoDuration::seconds(10);

        let count = 32usize;
        let ids: Vec<String> = (0..count).map(|i| format!("http-err-evt-{i:02}")).collect();
        let payloads: Vec<String> = (0..count)
            .map(|i| format!(r#"{{"agent":"shadow-opencode","event_type":"turn","seq":{i}}}"#))
            .collect();
        let events: Vec<BatchPageEvent<'_>> = ids
            .iter()
            .zip(payloads.iter())
            .map(|(id, payload)| BatchPageEvent {
                event_id: id.as_str(),
                event_type: "turn",
                payload_json: payload.as_str(),
            })
            .collect();
        store
            .record_page_and_cursor_batch("opencode", "opencode", "v1", "{}", &events, now)
            .unwrap();

        let long_err = format!("upstream\n{}", "x".repeat(300));
        let bus_url = spawn_mock_bus("500 Internal Server Error", long_err).await;

        let client = bus_client_with_token(None);
        let writes_before = store.db().metrics().write_count.load(Ordering::SeqCst);
        let stats = flush_outbox(&client, &bus_url, &store, 32).await;
        let writes_used = store.db().metrics().write_count.load(Ordering::SeqCst) - writes_before;

        assert_eq!(stats.delivered, 0);
        assert_eq!(stats.warnings, 1);
        // 1 claim + 1 batch retry update = 2 writes (stops after error round).
        assert_eq!(
            writes_used, 2,
            "expected exactly 2 write transactions (1 claim + 1 batch retry), got {writes_used}"
        );

        for id in &ids {
            let row = store.get_outbox(id).unwrap().unwrap();
            assert_eq!(row.state, "retry");
            assert_eq!(row.attempts, 1);
            let err = row.last_error.as_deref().expect("last_error recorded");
            assert!(err.contains("HTTP 500"));
            assert!(
                !err.contains('\n'),
                "error text must have newlines stripped"
            );
            assert!(
                err.chars().count() <= 240,
                "error text must be truncated to 240 chars"
            );
        }
    }
}
