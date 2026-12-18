//! Single background worker for durable verified Xavier delivery (F08-06).
//!
//! Bus ingress persists F08 events and enqueues them in
//! `xavier_deliveries` without spawning per-batch deliveries. This worker
//! claims due pending/retry rows at startup and periodically, reconstructs the
//! original [`BusEvent`] from the durable timeline via the event receipt, and
//! drives [`deliver_event_verified`] against Xavier.
//!
//! Missing receipts, missing/corrupt timeline rows, and delivery errors are
//! rescheduled with deterministic backoff and never panic. The loop exits
//! cleanly when its cancellation token is cancelled.

use chrono::{DateTime, Utc};
use gestalt_router::{
    event_bus::BusEvent,
    xavier_delivery::{deliver_event_verified, retry_backoff},
    xavier_sink::{DeliveryOutcome, XavierEventSink},
};
use gestalt_state::{ShadowStore, StateDb, XavierDelivery};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

/// Maximum number of due deliveries claimed per worker pass.
pub const WORKER_BATCH_LIMIT: usize = 16;
/// Delay between passes while work was processed.
pub const WORKER_ACTIVE_SLEEP: Duration = Duration::from_millis(250);
/// Delay between passes when no due deliveries were found.
pub const WORKER_IDLE_SLEEP: Duration = Duration::from_secs(2);

/// Counters produced by one [`process_due_deliveries`] pass.
///
/// `processed` is the number of claimed deliveries. `verified`, `unverified`,
/// and `failed` are the outcomes returned by [`deliver_event_verified`].
/// `retried` counts deliveries that the worker itself rescheduled (missing
/// receipt, missing/corrupt timeline row, or a delivery error).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryBatchReport {
    pub processed: usize,
    pub verified: usize,
    pub unverified: usize,
    pub failed: usize,
    pub retried: usize,
}

/// Claim and process up to `limit` due Xavier deliveries at `now`.
pub async fn process_due_deliveries(
    store: &ShadowStore,
    sink: &XavierEventSink,
    db: &StateDb,
    now: DateTime<Utc>,
    limit: usize,
) -> Result<DeliveryBatchReport, String> {
    let limit = limit.min(i64::MAX as usize) as i64;
    let claimed = store
        .claim_due_xavier_deliveries(now, limit)
        .map_err(|e| format!("failed to claim due Xavier deliveries: {e}"))?;

    let mut report = DeliveryBatchReport::default();
    for delivery in claimed {
        report.processed += 1;

        let receipt = match store.get_receipt(&delivery.event_id) {
            Ok(Some(receipt)) => receipt,
            Ok(None) => {
                let error = format!("missing receipt for event {}", delivery.event_id);
                if schedule_retry(store, &delivery, now, error) {
                    report.retried += 1;
                }
                continue;
            },
            Err(e) => {
                let error = format!("failed to read receipt for {}: {e}", delivery.event_id);
                if schedule_retry(store, &delivery, now, error) {
                    report.retried += 1;
                }
                continue;
            },
        };

        let timeline_event = match db.get_timeline_event_by_seq(receipt.timeline_seq) {
            Ok(Some(event)) => event,
            Ok(None) => {
                let error = format!(
                    "missing timeline event seq {} for {}",
                    receipt.timeline_seq, delivery.event_id
                );
                if schedule_retry(store, &delivery, now, error) {
                    report.retried += 1;
                }
                continue;
            },
            Err(e) => {
                let error = format!(
                    "failed to read timeline event seq {} for {}: {e}",
                    receipt.timeline_seq, delivery.event_id
                );
                if schedule_retry(store, &delivery, now, error) {
                    report.retried += 1;
                }
                continue;
            },
        };

        if timeline_event.seq != Some(receipt.timeline_seq) {
            let error = format!(
                "timeline seq mismatch for {}: expected {}, got {:?}",
                delivery.event_id, receipt.timeline_seq, timeline_event.seq
            );
            if schedule_retry(store, &delivery, now, error) {
                report.retried += 1;
            }
            continue;
        }

        let event: BusEvent = match serde_json::from_str(&timeline_event.payload) {
            Ok(event) => event,
            Err(e) => {
                let error = format!(
                    "corrupt timeline payload at seq {} for {}: {e}",
                    receipt.timeline_seq, delivery.event_id
                );
                if schedule_retry(store, &delivery, now, error) {
                    report.retried += 1;
                }
                continue;
            },
        };

        let attempts = delivery.attempts;
        match deliver_event_verified(store, sink, &event, &delivery.event_id, now).await {
            Ok(DeliveryOutcome::Verified { .. }) => report.verified += 1,
            Ok(DeliveryOutcome::Unverified { .. }) => report.unverified += 1,
            Ok(DeliveryOutcome::Failed { .. }) => report.failed += 1,
            Err(e) => {
                let error = format!("delivery error for {}: {e}", delivery.event_id);
                if schedule_retry_attempts(store, &delivery.event_id, attempts, now, error) {
                    report.retried += 1;
                }
            },
        }
    }

    Ok(report)
}

fn schedule_retry(
    store: &ShadowStore,
    delivery: &XavierDelivery,
    now: DateTime<Utc>,
    error: String,
) -> bool {
    schedule_retry_attempts(store, &delivery.event_id, delivery.attempts, now, error)
}

fn schedule_retry_attempts(
    store: &ShadowStore,
    event_id: &str,
    attempts: i64,
    now: DateTime<Utc>,
    error: String,
) -> bool {
    let next_attempt_at = now + retry_backoff(attempts);
    match store.mark_xavier_retry(event_id, next_attempt_at, &error, now) {
        Ok(true) => {
            warn!(
                event_id = %event_id,
                attempts = attempts + 1,
                next_attempt_at = %next_attempt_at.to_rfc3339(),
                error = %error,
                "Xavier delivery worker scheduled retry"
            );
            true
        },
        Ok(false) => {
            warn!(
                event_id = %event_id,
                "Xavier delivery row disappeared before retry scheduling"
            );
            false
        },
        Err(e) => {
            warn!(
                event_id = %event_id,
                error = %e,
                "failed to schedule Xavier delivery retry"
            );
            false
        },
    }
}

/// Run the single background Xavier delivery coordinator until `cancel` fires.
///
/// The first pass runs immediately so pending rows left by a previous process
/// are recovered at startup without waiting for new bus traffic.
pub async fn run_xavier_delivery_worker(
    store: ShadowStore,
    sink: Arc<XavierEventSink>,
    db: Arc<StateDb>,
    cancel: CancellationToken,
) {
    loop {
        if cancel.is_cancelled() {
            break;
        }

        let processed = match process_due_deliveries(
            &store,
            sink.as_ref(),
            db.as_ref(),
            Utc::now(),
            WORKER_BATCH_LIMIT,
        )
        .await
        {
            Ok(report) => {
                if report.processed > 0 {
                    debug!(
                        processed = report.processed,
                        verified = report.verified,
                        unverified = report.unverified,
                        failed = report.failed,
                        retried = report.retried,
                        "Xavier delivery worker pass completed"
                    );
                }
                report.processed
            },
            Err(e) => {
                warn!(
                    error = %e,
                    "Xavier delivery worker pass failed; continuing after backoff"
                );
                0
            },
        };

        let sleep_for = if processed > 0 {
            WORKER_ACTIVE_SLEEP
        } else {
            WORKER_IDLE_SLEEP
        };
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(sleep_for) => {}
        }
    }
}
