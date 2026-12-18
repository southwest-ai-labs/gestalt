//! Universal event bus — ingress for events from ANY agent (Hermes, Jules,
//! agent CLI, Gestalt native) with durable persistence + Xavier streaming.
//!
//! Design: `docs/design/xavier-thinking-bus.md` (P0, section 4.1).
//!
//! Flow:
//!   1. Any agent POSTs a [`BusEvent`] to `POST /api/event` (fire-and-forget)
//!   2. [`handle_event`] persists it durably in the SQLite timeline (StateDb)
//!   3. An optional [`XavierEventSink`](crate::xavier_sink::XavierEventSink)
//!      forwards it to Xavier as `kind=execution` in real time
//!
//! The bus is append-only and best-effort: if Xavier is down, events remain in
//! StateDb and can be re-sunk later (cursor-based replay).

use gestalt_state::StateDb;

use std::sync::Arc;
use tracing::warn;

/// How many seconds back we consider an event a duplicate (same stable hash).
pub const DEDUP_WINDOW_SECS: i64 = 300;

/// Re-export the canonical `BusEvent` from `gestalt-ws`.
pub use gestalt_ws::BusEvent;

/// Maximum accepted length (bytes) of a durable shadow event identifier.
pub const SHADOW_EVENT_ID_MAX_LEN: usize = 128;

/// Extract the durable shadow event identifier from a bus event's metadata.
///
/// Reads `metadata["event_id"]`; falls back to `metadata["dedup_key"]` only
/// when `event_id` is absent or `null`. The value must be a non-empty string
/// of at most [`SHADOW_EVENT_ID_MAX_LEN`] bytes using only safe characters
/// `[A-Za-z0-9._:-]`. Any other value returns `None`, which keeps the legacy
/// timeline dedup behavior for that event.
pub fn extract_shadow_event_id(ev: &BusEvent) -> Option<String> {
    let map = ev.metadata.as_object()?;
    let candidate = match map.get("event_id") {
        Some(serde_json::Value::String(s)) => s,
        Some(serde_json::Value::Null) | None => match map.get("dedup_key") {
            Some(serde_json::Value::String(s)) => s,
            _ => return None,
        },
        Some(_) => return None,
    };
    validate_shadow_event_id(candidate).map(str::to_string)
}

fn validate_shadow_event_id(value: &str) -> Option<&str> {
    if value.is_empty() || value.len() > SHADOW_EVENT_ID_MAX_LEN {
        return None;
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return None;
    }
    Some(value)
}

/// Dedup hash used for batch persistence.
///
/// Events carrying a valid shadow `event_id` fold that id into the semantic
/// hash so two collector atoms with identical summaries never collide, while
/// legacy events keep the exact historical hash.
fn batch_dedup_hash(ev: &BusEvent, shadow_event_id: Option<&str>) -> String {
    match shadow_event_id {
        Some(event_id) => {
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(ev.dedup_hash().as_bytes());
            hasher.update([0u8]);
            hasher.update(event_id.as_bytes());
            format!("{:x}", hasher.finalize())
        },
        None => ev.dedup_hash(),
    }
}

/// Persist a bus event durably in the StateDb timeline.
///
/// This is step 1 of the P0 flow — durable storage that survives a Xavier
/// outage. Returns the assigned sequence number.
pub fn persist_event(db: &StateDb, ev: &BusEvent) -> Result<i64, String> {
    let payload = serde_json::to_string(ev).map_err(|e| e.to_string())?;
    db.push_event_with_hash(
        &ev.timeline_run_id(),
        Some(&ev.agent),
        &ev.event_type,
        &payload,
        Some(&ev.dedup_hash()),
    )
    .map(|t| t.seq.unwrap_or(0))
    .map_err(|e| e.to_string())
}

/// Check whether an identical event (same dedup hash) was persisted within the
/// dedup window. Retries, replays and double-pushes are skipped — this keeps
/// both StateDb and Xavier free of repetitive duplicates.
///
/// The window is measured against the SERVER-side `created_at` of existing
/// timeline rows (not the emitter-provided `ts`), so emitters with skewed
/// clocks still deduplicate correctly.
pub fn is_duplicate(db: &StateDb, ev: &BusEvent) -> Result<bool, String> {
    let hash = ev.dedup_hash();
    let cutoff = chrono::Utc::now() - chrono::Duration::seconds(DEDUP_WINDOW_SECS);

    // Query template for static analysis: WHERE dedup_hash=?
    db.has_event_with_hash(&hash, cutoff)
        .map_err(|e| format!("Failed to check duplicates in StateDb: {}", e))
}

/// Prune event bus timeline records older than the given cutoff date/time.
///
/// If `dry_run` is true, no deletion or archiving will occur.
/// If `archive` is true, matching events will be posted to Xavier via `XavierClient`
/// as `kind=execution` on path `gestalt/bus/archive/<date>` before they are deleted.
///
/// Returns the number of events pruned (or matched if `dry_run`).
pub async fn prune_events(
    db: &StateDb,
    cutoff_ts: chrono::DateTime<chrono::Utc>,
    archive: bool,
    dry_run: bool,
) -> Result<usize, String> {
    let events = db
        .get_events_older_than(cutoff_ts)
        .map_err(|e| format!("Failed to fetch events older than cutoff: {}", e))?;
    if events.is_empty() {
        return Ok(0);
    }

    if dry_run {
        let count = events.len();
        let oldest = events.first().unwrap().created_at;
        let newest = events.last().unwrap().created_at;
        println!(
            "Dry run matching {} event(s). Oldest: {}, Newest: {}. Delete nothing.",
            count, oldest, newest
        );
        return Ok(count);
    }

    if archive {
        use gestalt_core::application::agent::xavier::XavierClient;
        let client = XavierClient::from_env();
        for ev in &events {
            let date_str = ev.created_at.format("%Y-%m-%d").to_string();
            let path = format!("gestalt/bus/archive/{}", date_str);
            client
                .add(&ev.payload, &path, "execution", serde_json::Value::Null)
                .await
                .map_err(|e| format!("Failed to archive event to Xavier: {}", e))?;
        }
    }

    let deleted = db
        .prune_events_older_than(cutoff_ts)
        .map_err(|e| format!("Failed to delete timeline events: {}", e))?;
    Ok(deleted)
}

/// Handle a bus event end-to-end: dedup check (skip repeats) → durable
/// persistence (always) → optional Xavier streaming (fire-and-forget).
///
/// - `db`: durable SQLite timeline (required).
/// - `sink`: optional real-time forwarder to Xavier (`kind=execution`).
///   Errors are logged as warnings and never block the caller.
///
/// Returns `Ok(Some(seq))` when persisted, `Ok(None)` when skipped as a
/// duplicate within the dedup window.
pub async fn handle_event(
    db: &Arc<StateDb>,
    ev: &BusEvent,
    sink: Option<&crate::xavier_sink::XavierEventSink>,
) -> Result<Option<i64>, String> {
    // Dedup: skip identical events within the window (retries/replays).
    if is_duplicate(db, ev)? {
        warn!(
            agent = %ev.agent,
            event_type = %ev.event_type,
            run_id = ?ev.run_id,
            "bus event SKIPPED (duplicate within window)"
        );
        return Ok(None);
    }

    let seq = persist_event(db, ev)?;

    if let Some(sink) = sink {
        if let Err(e) = sink.sink(ev).await {
            warn!(
                agent = %ev.agent,
                event_type = %ev.event_type,
                "bus → Xavier sink failed (event kept in StateDb): {}",
                e
            );
        }
    }

    Ok(Some(seq))
}

/// Handle a batch of bus events in a single SQLite `BEGIN IMMEDIATE` transaction
/// with deduplication, then forward newly persisted events to `sink` (best-effort,
/// detached from the HTTP response so slow Xavier embeddings cannot time out the
/// emitter and cancel the handler mid-loop).
pub async fn handle_events_batch(
    db: &Arc<StateDb>,
    events: &[BusEvent],
    sink: Option<Arc<crate::xavier_sink::XavierEventSink>>,
) -> Result<Vec<Option<i64>>, String> {
    if events.is_empty() {
        return Ok(Vec::new());
    }
    let cutoff = chrono::Utc::now() - chrono::Duration::seconds(DEDUP_WINDOW_SECS);
    let prepared: Vec<(String, String, String)> = events
        .iter()
        .map(|ev| {
            let payload = serde_json::to_string(ev).map_err(|e| e.to_string())?;
            let shadow_id = extract_shadow_event_id(ev);
            Ok((
                ev.timeline_run_id(),
                payload,
                batch_dedup_hash(ev, shadow_id.as_deref()),
            ))
        })
        .collect::<Result<Vec<_>, String>>()?;

    let items: Vec<_> = events
        .iter()
        .zip(prepared.iter())
        .map(|(ev, (run_id, payload, hash))| {
            (
                run_id.as_str(),
                Some(ev.agent.as_str()),
                ev.event_type.as_str(),
                payload.as_str(),
                Some(hash.as_str()),
            )
        })
        .collect();

    let seqs = db
        .push_events_batch_with_dedup(&items, cutoff)
        .map_err(|e| format!("Failed to persist event batch in StateDb: {e}"))?;

    if let Some(sink) = sink {
        let pending: Vec<BusEvent> = events
            .iter()
            .zip(seqs.iter())
            .filter(|(_, seq)| seq.is_some())
            .map(|(ev, _)| ev.clone())
            .collect();
        if !pending.is_empty() {
            tokio::spawn(async move {
                for ev in pending {
                    if let Err(e) = sink.sink(&ev).await {
                        warn!(
                            agent = %ev.agent,
                            event_type = %ev.event_type,
                            error = %e,
                            "Xavier sink failed for batch event (event preserved in StateDb)"
                        );
                    }
                }
            });
        }
    }

    Ok(seqs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bus_event_roundtrip_serialization() {
        let ev = BusEvent::new("hermes", "run_finished", "verify-pipeline 27/27 PASS")
            .with_run_id("run-42")
            .with_project("xavier")
            .with_state("Success")
            .with_metadata(serde_json::json!({
                "llm": "deepseek-v4-flash",
                "provider": "opencode",
                "requested_by": "bela",
                "tool_calls": 42,
            }));

        let json = serde_json::to_string(&ev).unwrap();
        let back: BusEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(back, ev);
        assert!(back.ts.contains("T"));
    }

    #[test]
    fn bus_event_defaults_are_safe() {
        let ev = BusEvent::new("gestalt", "checkpoint", "checkpoint committed");
        assert_eq!(ev.run_id, None);
        assert_eq!(ev.project, None);
        assert_eq!(ev.state, None);
        assert!(ev.metadata.is_null());
        assert_eq!(ev.timeline_run_id(), "bus");
        assert!(!ev.ts.is_empty());
    }

    #[test]
    fn bus_event_timeline_run_id_uses_own_run() {
        let ev = BusEvent::new("jules", "agent_state", "running")
            .with_run_id("01ABCD")
            .with_state("Running");
        assert_eq!(ev.timeline_run_id(), "01ABCD");
    }

    #[test]
    fn dedup_hash_is_stable_and_distinct() {
        let a = BusEvent::new("hermes", "run_finished", "27/27 PASS")
            .with_run_id("r1")
            .with_ts("2026-08-05T10:00:00Z");
        let b = BusEvent::new("hermes", "run_finished", "27/27 PASS")
            .with_run_id("r1")
            .with_ts("2026-08-05T10:00:01Z");
        let c = BusEvent::new("hermes", "run_finished", "27/27 PASS")
            .with_run_id("r1")
            .with_ts("2026-08-05T10:01:00Z")
            .with_metadata(serde_json::json!({"llm": "deepseek"}));

        // ts is NOT part of the semantic identity — same event, different ts.
        assert_eq!(
            a.dedup_hash(),
            b.dedup_hash(),
            "same event with different ts shares hash"
        );
        assert_eq!(
            a.dedup_hash(),
            c.dedup_hash(),
            "metadata is not part of the semantic identity either"
        );
        assert_eq!(a.dedup_hash().len(), 64, "sha256 hex");

        // Different summary → different hash.
        let d = BusEvent::new("hermes", "run_finished", "28/28 PASS")
            .with_run_id("r1")
            .with_ts("2026-08-05T10:00:00Z");
        assert_ne!(
            a.dedup_hash(),
            d.dedup_hash(),
            "different summary → different hash"
        );
    }

    #[tokio::test]
    async fn handle_event_dedups_identical_pushes() {
        let db = Arc::new(
            StateDb::open(
                std::env::temp_dir()
                    .join(format!("gestalt-dedup-test-{}.db", uuid::Uuid::new_v4())),
            )
            .unwrap(),
        );

        let ev = BusEvent::new("hermes", "run_finished", "dedup test")
            .with_run_id("run-dedup")
            .with_ts(chrono::Utc::now().to_rfc3339());

        // First push persists.
        let first = handle_event(&db, &ev, None).await.unwrap();
        assert!(first.is_some(), "first push persists");

        // Identical push within the window is skipped.
        let second = handle_event(&db, &ev, None).await.unwrap();
        assert!(second.is_none(), "duplicate push is deduplicated");
    }

    #[test]
    fn extract_shadow_event_id_prefers_event_id_and_validates() {
        let ev = BusEvent::new("a", "run_finished", "s")
            .with_metadata(serde_json::json!({"event_id": "evt-1", "dedup_key": "key-1"}));
        assert_eq!(extract_shadow_event_id(&ev).as_deref(), Some("evt-1"));

        // Fallback to dedup_key when event_id is absent/null.
        let fallback = BusEvent::new("a", "run_finished", "s")
            .with_metadata(serde_json::json!({"dedup_key": "key-1"}));
        assert_eq!(extract_shadow_event_id(&fallback).as_deref(), Some("key-1"));
        let null_fallback = BusEvent::new("a", "run_finished", "s")
            .with_metadata(serde_json::json!({"event_id": null, "dedup_key": "key-2"}));
        assert_eq!(
            extract_shadow_event_id(&null_fallback).as_deref(),
            Some("key-2")
        );

        // Allowed safe charset includes . _ : -
        let safe = BusEvent::new("a", "run_finished", "s")
            .with_metadata(serde_json::json!({"event_id": "Sess_1:a.b-c"}));
        assert_eq!(
            extract_shadow_event_id(&safe).as_deref(),
            Some("Sess_1:a.b-c")
        );

        // Absent metadata / non-object metadata / invalid values.
        assert_eq!(
            extract_shadow_event_id(&BusEvent::new("a", "run_finished", "s")),
            None
        );
        for bad in [
            serde_json::json!({"event_id": ""}),
            serde_json::json!({"event_id": "bad id"}),
            serde_json::json!({"event_id": "bad/id"}),
            serde_json::json!({"event_id": 42}),
            serde_json::json!({"event_id": "a".repeat(SHADOW_EVENT_ID_MAX_LEN + 1)}),
        ] {
            let bad_ev = BusEvent::new("a", "run_finished", "s").with_metadata(bad.clone());
            assert_eq!(
                extract_shadow_event_id(&bad_ev),
                None,
                "should reject {bad}"
            );
        }
        let max_len = BusEvent::new("a", "run_finished", "s")
            .with_metadata(serde_json::json!({"event_id": "a".repeat(SHADOW_EVENT_ID_MAX_LEN)}));
        assert!(extract_shadow_event_id(&max_len).is_some());
    }

    #[tokio::test]
    async fn handle_events_batch_distinguishes_shadow_event_ids_with_same_summary() {
        let db = Arc::new(
            StateDb::open(std::env::temp_dir().join(format!(
                "gestalt-batch-shadow-ids-{}.db",
                uuid::Uuid::new_v4()
            )))
            .unwrap(),
        );
        let events = vec![
            BusEvent::new("claude-code", "run_finished", "same summary")
                .with_run_id("r1")
                .with_metadata(serde_json::json!({"event_id": "evt-a"})),
            BusEvent::new("claude-code", "run_finished", "same summary")
                .with_run_id("r1")
                .with_metadata(serde_json::json!({"event_id": "evt-b"})),
        ];
        let seqs = handle_events_batch(&db, &events, None).await.unwrap();
        assert_eq!(seqs.len(), 2);
        assert!(seqs.iter().all(Option::is_some));
        assert_ne!(seqs[0], seqs[1]);
        assert_eq!(db.event_count().unwrap(), 2);
    }

    #[tokio::test]
    async fn handle_events_batch_returns_before_slow_sink_completes() {
        // Sink endpoint accepts connections but never responds: if forwarding
        // were awaited inline, the handler would block for the 30 s Xavier
        // client timeout instead of returning after SQLite persistence.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let accept_task = tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                open.push(stream);
            }
        });

        let db = Arc::new(
            StateDb::open(std::env::temp_dir().join(format!(
                "gestalt-batch-sink-test-{}.db",
                uuid::Uuid::new_v4()
            )))
            .unwrap(),
        );
        let client = gestalt_core::application::agent::xavier::XavierClient::new(
            endpoint,
            "test-token".to_string(),
        )
        .unwrap();
        let sink = Arc::new(crate::xavier_sink::XavierEventSink::new(client));
        let events = vec![
            BusEvent::new("test", "tool_executed", "slow sink batch event 1")
                .with_run_id("slow-sink-test-1"),
            BusEvent::new("test", "tool_executed", "slow sink batch event 2")
                .with_run_id("slow-sink-test-2"),
        ];

        let seqs = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            handle_events_batch(&db, &events, Some(sink)),
        )
        .await
        .expect("batch persistence must not wait for the Xavier sink")
        .unwrap();
        assert_eq!(seqs.len(), events.len());
        assert!(seqs.iter().all(Option::is_some), "both events persisted");
        accept_task.abort();
    }
}
