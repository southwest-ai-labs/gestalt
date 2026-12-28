//! Verified delivery of bus events to Xavier with durable ShadowStore state.
//!
//! Xavier 0.2.30 can return `{id, status}` from `POST /v1/memories` even when
//! its auto-capture quota discards the memory (a false success). This module
//! drives [`XavierEventSink::deliver_verified`] (add + GET read-back check) and
//! persists the outcome in `ShadowStore::xavier_deliveries`.
//!
//! # Exact state transitions
//!
//! Every call first ensures the row exists with
//! [`ShadowStore::enqueue_xavier_delivery`] (`pending`, idempotent: existing
//! rows are untouched).
//!
//! - [`DeliveryOutcome::Verified`]:
//!   `enqueue` -> `mark_xavier_sent` (state `sent`, stores `remote_id` /
//!   `remote_status`, clears `last_error`) -> `mark_xavier_verified`
//!   (state `verified`, sets `verified_at = now`). `attempts` is unchanged.
//! - [`DeliveryOutcome::Unverified`]:
//!   `enqueue` -> when `remote_id` is present, `mark_xavier_sent` records the
//!   accepted remote id/status (state `sent`) -> `mark_xavier_retry`
//!   (state `retry`, `attempts += 1`, `next_attempt_at = now + backoff`,
//!   `last_error = "unverified: ..."`). When `quota_suspected`, `last_error`
//!   is prefixed `"unverified: quota_suspected: ..."`. `remote_id` and
//!   `remote_status` stay persisted. `verified_at` is never set.
//! - [`DeliveryOutcome::Failed`]:
//!   `enqueue` -> `mark_xavier_retry` (state `retry`, `attempts += 1`,
//!   `next_attempt_at = now + backoff`, `last_error = "failed: ..."`).
//!   `verified_at` is never set.
//!
//! `ShadowStore` has no dedicated `unverified` state, so unverified/quota
//! outcomes are intentionally recorded as `retry` (future `next_attempt_at`)
//! with the reason in `last_error`; the row remains eligible for a later
//! worker pass.

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Duration, Utc};
use gestalt_state::ShadowStore;

use crate::event_bus::BusEvent;
use crate::xavier_sink::{DeliveryOutcome, XavierEventSink};

/// Base retry delay in seconds (2^attempts * base).
pub const XAVIER_RETRY_BASE_SECS: i64 = 2;
/// Maximum retry delay in seconds (5 minutes).
pub const XAVIER_RETRY_MAX_SECS: i64 = 300;

/// Deterministic bounded exponential backoff:
/// `min(5 min, 2^attempts * 2 s)`.
///
/// `attempts` is the number of prior failed attempts (0 => 2 s, 1 => 4 s,
/// 2 => 8 s, ... capped at 300 s).
pub fn retry_backoff(attempts: i64) -> Duration {
    let shift = attempts.clamp(0, 16) as u32;
    let secs = 2i64
        .saturating_pow(shift)
        .saturating_mul(XAVIER_RETRY_BASE_SECS)
        .min(XAVIER_RETRY_MAX_SECS);
    Duration::seconds(secs)
}

/// Deliver one bus event to Xavier, verify persistence by read-back, and
/// persist the resulting transition in [`ShadowStore`].
///
/// `event_id` is the idempotency key in `xavier_deliveries`; `now` makes
/// scheduling deterministic for callers/tests.
pub async fn deliver_event_verified(
    store: &ShadowStore,
    sink: &XavierEventSink,
    event: &BusEvent,
    event_id: &str,
    now: DateTime<Utc>,
) -> Result<DeliveryOutcome> {
    let source = if event.agent.trim().is_empty() {
        "gestalt"
    } else {
        event.agent.as_str()
    };

    store
        .enqueue_xavier_delivery(event_id, source, now, now)
        .with_context(|| format!("failed to enqueue xavier delivery {event_id}"))?;

    let prior_attempts = store
        .get_xavier_delivery(event_id)
        .with_context(|| format!("failed to read xavier delivery {event_id}"))?
        .map(|row| row.attempts)
        .unwrap_or(0);

    let outcome = sink.deliver_verified(event).await;
    let next_attempt_at = now + retry_backoff(prior_attempts);

    match &outcome {
        DeliveryOutcome::Verified {
            remote_id,
            remote_status,
        } => {
            let sent = store
                .mark_xavier_sent(event_id, remote_id, Some(remote_status.as_str()), now)
                .with_context(|| format!("failed to mark xavier delivery {event_id} sent"))?;
            if !sent {
                bail!("xavier delivery {event_id} disappeared before mark_xavier_sent");
            }

            let verified = store
                .mark_xavier_verified(event_id, now)
                .with_context(|| format!("failed to mark xavier delivery {event_id} verified"))?;
            if !verified {
                bail!("xavier delivery {event_id} disappeared before mark_xavier_verified");
            }
        },
        DeliveryOutcome::Unverified {
            remote_id,
            remote_status,
            quota_suspected,
            reason,
        } => {
            if let Some(remote_id) = remote_id.as_deref().filter(|id| !id.trim().is_empty()) {
                let sent = store
                    .mark_xavier_sent(event_id, remote_id, remote_status.as_deref(), now)
                    .with_context(|| {
                        format!("failed to mark xavier delivery {event_id} sent before retry")
                    })?;
                if !sent {
                    bail!("xavier delivery {event_id} disappeared before mark_xavier_sent");
                }
            }

            let error = if *quota_suspected {
                format!("unverified: quota_suspected: {reason}")
            } else {
                format!("unverified: {reason}")
            };
            let retried = store
                .mark_xavier_retry(event_id, next_attempt_at, &error, now)
                .with_context(|| format!("failed to schedule xavier retry for {event_id}"))?;
            if !retried {
                bail!("xavier delivery {event_id} disappeared before mark_xavier_retry");
            }
        },
        DeliveryOutcome::Failed { reason, .. } => {
            let error = format!("failed: {reason}");
            let retried = store
                .mark_xavier_retry(event_id, next_attempt_at, &error, now)
                .with_context(|| format!("failed to schedule xavier retry for {event_id}"))?;
            if !retried {
                bail!("xavier delivery {event_id} disappeared before mark_xavier_retry");
            }
        },
    }

    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use gestalt_core::application::agent::xavier::XavierClient;
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    struct TempDb {
        path: PathBuf,
    }

    impl TempDb {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "gestalt_xavier_delivery_{tag}_{}_{}.db",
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

    fn fixed_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 8, 5, 10, 0, 0)
            .single()
            .expect("valid timestamp")
    }

    fn sample_event() -> BusEvent {
        BusEvent::new("hermes", "run_finished", "27/27 PASS")
            .with_run_id("run-42")
            .with_project("gestalt")
            .with_state("Success")
            .with_ts("2026-08-05T10:00:00Z")
            .with_metadata(json!({"llm": "deepseek"}))
    }

    fn sink_for(endpoint: &str) -> XavierEventSink {
        let client = XavierClient::new(endpoint.to_string(), "test-token".to_string())
            .expect("build client");
        XavierEventSink::new(client)
    }

    #[derive(Clone)]
    struct MockResponse {
        status: u16,
        body: String,
    }

    impl MockResponse {
        fn json(status: u16, body: serde_json::Value) -> Self {
            Self {
                status,
                body: body.to_string(),
            }
        }
    }

    #[derive(Debug, Clone)]
    struct CapturedRequest {
        method: String,
        path: String,
        token: Option<String>,
        body: String,
    }

    async fn read_http_request(
        socket: &mut tokio::net::TcpStream,
    ) -> Option<(String, String, Vec<(String, String)>, String)> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = socket.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
        };

        let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let mut lines = header_str.split("\r\n");
        let request_line = lines.next()?;
        let mut parts = request_line.split_whitespace();
        let method = parts.next()?.to_string();
        let path = parts.next()?.to_string();

        let mut headers = Vec::new();
        let mut content_length = 0usize;
        for line in lines {
            if let Some((key, value)) = line.split_once(':') {
                let key = key.trim().to_ascii_lowercase();
                let value = value.trim().to_string();
                if key == "content-length" {
                    content_length = value.parse().unwrap_or(0);
                }
                headers.push((key, value));
            }
        }

        let mut body = buf[header_end + 4..].to_vec();
        while body.len() < content_length {
            let n = socket.read(&mut tmp).await.ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(content_length);

        Some((
            method,
            path,
            headers,
            String::from_utf8_lossy(&body).to_string(),
        ))
    }

    async fn spawn_mock_xavier(
        add: MockResponse,
        get: MockResponse,
    ) -> (String, Arc<Mutex<Vec<CapturedRequest>>>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock xavier");
        let addr = listener.local_addr().expect("mock addr");
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_for_task = captured.clone();

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let captured = captured_for_task.clone();
                let add = add.clone();
                let get = get.clone();
                tokio::spawn(async move {
                    let Some((method, path, headers, body)) = read_http_request(&mut socket).await
                    else {
                        return;
                    };
                    let token = headers
                        .iter()
                        .find(|(key, _)| key == "x-xavier-token")
                        .map(|(_, value)| value.clone());
                    captured
                        .lock()
                        .expect("captured lock")
                        .push(CapturedRequest {
                            method: method.clone(),
                            path: path.clone(),
                            token,
                            body,
                        });

                    let resp = if method == "POST" && path == "/v1/memories" {
                        &add
                    } else {
                        &get
                    };
                    let reason = match resp.status {
                        200 => "OK",
                        404 => "Not Found",
                        500 => "Internal Server Error",
                        _ => "Unknown",
                    };
                    let wire = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.status,
                        reason,
                        resp.body.len(),
                        resp.body
                    );
                    let _ = socket.write_all(wire.as_bytes()).await;
                    let _ = socket.flush().await;
                });
            }
        });

        (format!("http://{}", addr), captured, handle)
    }

    fn verified_get_response(content: &str) -> MockResponse {
        MockResponse::json(
            200,
            json!({
                "status": "ok",
                "memory": {
                    "id": "mem-1",
                    "memory": content,
                    "embedding_status": "indexed",
                    "metadata": {}
                },
                "extra_field": "ignored"
            }),
        )
    }

    #[test]
    fn xavier_retry_backoff_is_deterministic_and_bounded() {
        assert_eq!(retry_backoff(0), Duration::seconds(2));
        assert_eq!(retry_backoff(1), Duration::seconds(4));
        assert_eq!(retry_backoff(4), Duration::seconds(32));
        assert_eq!(retry_backoff(8), Duration::seconds(300));
        assert_eq!(retry_backoff(100), Duration::seconds(300));
        assert_eq!(retry_backoff(-5), Duration::seconds(2));
    }

    #[tokio::test]
    async fn xavier_verified_delivery_marks_shadow_store_verified() {
        let db = TempDb::new("verified");
        let store = db.store();
        let event = sample_event();
        let sink = sink_for("http://127.0.0.1:1");
        let prepared = sink.build_memory(&event);

        let (url, captured, handle) = spawn_mock_xavier(
            MockResponse::json(200, json!({"id": "mem-1", "status": "ok"})),
            verified_get_response(&prepared.content),
        )
        .await;
        let sink = sink_for(&url);

        let outcome = deliver_event_verified(&store, &sink, &event, "evt-verified", fixed_now())
            .await
            .expect("deliver verified");

        match &outcome {
            DeliveryOutcome::Verified {
                remote_id,
                remote_status,
            } => {
                assert_eq!(remote_id, "mem-1");
                assert_eq!(remote_status, "ok");
            },
            other => panic!("expected Verified, got {other:?}"),
        }
        assert!(outcome.is_verified());

        let row = store
            .get_xavier_delivery("evt-verified")
            .expect("read delivery")
            .expect("delivery row");
        assert_eq!(row.state, "verified");
        assert_eq!(row.remote_id.as_deref(), Some("mem-1"));
        assert_eq!(row.remote_status.as_deref(), Some("ok"));
        assert_eq!(row.verified_at.as_deref(), Some("2026-08-05T10:00:00.000Z"));
        assert_eq!(row.attempts, 0);
        assert_eq!(row.last_error, None);

        let requests = captured.lock().expect("captured lock").clone();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/v1/memories");
        assert_eq!(requests[0].token.as_deref(), Some("test-token"));
        assert_eq!(requests[1].method, "GET");
        assert_eq!(requests[1].path, "/v1/memories/mem-1");
        assert_eq!(requests[1].token.as_deref(), Some("test-token"));

        handle.abort();
    }

    async fn run_unverified_case(
        get_response: MockResponse,
        expected_quota: bool,
    ) -> (DeliveryOutcome, gestalt_state::XavierDelivery, usize) {
        let db = TempDb::new("unverified");
        let store = db.store();
        let event = sample_event();

        let (url, captured, handle) = spawn_mock_xavier(
            MockResponse::json(200, json!({"id": "mem-1", "status": "ok"})),
            get_response,
        )
        .await;
        let sink = sink_for(&url);

        let outcome = deliver_event_verified(&store, &sink, &event, "evt-unverified", fixed_now())
            .await
            .expect("deliver unverified");

        assert!(
            !outcome.is_verified(),
            "must never be Verified: {outcome:?}"
        );
        match &outcome {
            DeliveryOutcome::Unverified {
                remote_id,
                quota_suspected,
                reason,
                ..
            } => {
                assert_eq!(remote_id.as_deref(), Some("mem-1"));
                assert_eq!(*quota_suspected, expected_quota, "reason: {reason}");
            },
            other => panic!("expected Unverified, got {other:?}"),
        }

        let row = store
            .get_xavier_delivery("evt-unverified")
            .expect("read delivery")
            .expect("delivery row");
        assert_eq!(row.state, "retry");
        assert_eq!(row.verified_at, None);
        assert_eq!(row.attempts, 1);
        assert_eq!(row.remote_id.as_deref(), Some("mem-1"));
        assert_eq!(row.remote_status.as_deref(), Some("ok"));
        assert_eq!(row.next_attempt_at, "2026-08-05T10:00:02.000Z");
        let last_error = row.last_error.clone().expect("last_error");
        assert!(
            last_error.starts_with("unverified:"),
            "unexpected last_error: {last_error}"
        );
        if expected_quota {
            assert!(
                last_error.contains("quota_suspected"),
                "expected quota marker: {last_error}"
            );
        } else {
            assert!(
                !last_error.contains("quota_suspected"),
                "unexpected quota marker: {last_error}"
            );
        }

        let request_count = captured.lock().expect("captured lock").len();
        handle.abort();
        (outcome, row, request_count)
    }

    #[tokio::test]
    async fn xavier_unverified_get_404_is_quota_suspected_retry() {
        let (outcome, row, requests) = run_unverified_case(
            MockResponse::json(
                404,
                json!({"status": "error", "message": "Memory not found"}),
            ),
            true,
        )
        .await;
        assert_eq!(requests, 2);
        assert!(outcome.quota_suspected());
        assert!(row.last_error.unwrap_or_default().contains("not found"));
    }

    #[tokio::test]
    async fn xavier_unverified_get_500_is_retry_not_verified() {
        let (outcome, row, requests) = run_unverified_case(
            MockResponse::json(500, json!({"status": "error", "message": "boom"})),
            false,
        )
        .await;
        assert_eq!(requests, 2);
        assert!(!outcome.quota_suspected());
        assert!(row
            .last_error
            .unwrap_or_default()
            .contains("GET memory failed"));
    }

    #[tokio::test]
    async fn xavier_unverified_get_empty_content_is_quota_suspected_retry() {
        let (outcome, _row, requests) = run_unverified_case(
            MockResponse::json(
                200,
                json!({"status": "ok", "memory": {"id": "mem-1", "memory": ""}}),
            ),
            true,
        )
        .await;
        assert_eq!(requests, 2);
        assert!(outcome.quota_suspected());
    }

    #[tokio::test]
    async fn xavier_unverified_get_mismatch_is_retry_not_verified() {
        let (outcome, row, requests) = run_unverified_case(
            MockResponse::json(
                200,
                json!({"status": "ok", "memory": {"id": "mem-1", "memory": "tampered content"}}),
            ),
            false,
        )
        .await;
        assert_eq!(requests, 2);
        assert!(!outcome.quota_suspected());
        assert!(row
            .last_error
            .unwrap_or_default()
            .contains("content mismatch"));
    }

    #[tokio::test]
    async fn xavier_add_empty_id_is_unverified_invalid_response() {
        let db = TempDb::new("empty_id");
        let store = db.store();
        let event = sample_event();
        let (url, captured, handle) = spawn_mock_xavier(
            MockResponse::json(200, json!({"id": "", "status": "ok"})),
            MockResponse::json(200, json!({"status": "ok"})),
        )
        .await;
        let sink = sink_for(&url);

        let outcome = deliver_event_verified(&store, &sink, &event, "evt-empty-id", fixed_now())
            .await
            .expect("deliver empty id");

        match &outcome {
            DeliveryOutcome::Unverified {
                remote_id,
                quota_suspected,
                reason,
                ..
            } => {
                assert!(remote_id.is_none());
                assert!(!quota_suspected);
                assert!(reason.contains("invalid_response"));
            },
            other => panic!("expected Unverified, got {other:?}"),
        }

        let row = store
            .get_xavier_delivery("evt-empty-id")
            .expect("read delivery")
            .expect("delivery row");
        assert_eq!(row.state, "retry");
        assert_eq!(row.attempts, 1);
        assert_eq!(row.remote_id, None);
        assert_eq!(row.verified_at, None);
        assert!(row
            .last_error
            .unwrap_or_default()
            .starts_with("unverified: invalid_response"));
        assert_eq!(captured.lock().expect("captured lock").len(), 1);

        handle.abort();
    }

    #[tokio::test]
    async fn xavier_add_http_500_schedules_retry_not_verified() {
        let db = TempDb::new("add_500");
        let store = db.store();
        let event = sample_event();
        let (url, captured, handle) = spawn_mock_xavier(
            MockResponse::json(500, json!({"status": "error"})),
            MockResponse::json(200, json!({"status": "ok"})),
        )
        .await;
        let sink = sink_for(&url);

        let outcome = deliver_event_verified(&store, &sink, &event, "evt-add-500", fixed_now())
            .await
            .expect("deliver add 500");

        match &outcome {
            DeliveryOutcome::Failed {
                remote_id, reason, ..
            } => {
                assert!(remote_id.is_none());
                assert!(reason.contains("add_failed"));
            },
            other => panic!("expected Failed, got {other:?}"),
        }

        let row = store
            .get_xavier_delivery("evt-add-500")
            .expect("read delivery")
            .expect("delivery row");
        assert_eq!(row.state, "retry");
        assert_eq!(row.attempts, 1);
        assert_eq!(row.verified_at, None);
        assert_eq!(row.next_attempt_at, "2026-08-05T10:00:02.000Z");
        assert!(row.last_error.unwrap_or_default().starts_with("failed:"));
        assert_eq!(captured.lock().expect("captured lock").len(), 1);

        handle.abort();
    }

    #[tokio::test]
    async fn xavier_connection_failure_schedules_retry_not_verified() {
        let db = TempDb::new("conn_fail");
        let store = db.store();
        let event = sample_event();

        // Bind then drop to obtain a port with no listener (connection refused).
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("addr");
        drop(listener);
        let sink = sink_for(&format!("http://{}", addr));

        let outcome = deliver_event_verified(&store, &sink, &event, "evt-conn-fail", fixed_now())
            .await
            .expect("deliver connection failure");

        assert!(matches!(outcome, DeliveryOutcome::Failed { .. }));

        let row = store
            .get_xavier_delivery("evt-conn-fail")
            .expect("read delivery")
            .expect("delivery row");
        assert_eq!(row.state, "retry");
        assert_eq!(row.attempts, 1);
        assert_eq!(row.verified_at, None);
        assert_eq!(row.next_attempt_at, "2026-08-05T10:00:02.000Z");
    }

    #[tokio::test]
    async fn xavier_redaction_and_deterministic_path_stable_across_retries() {
        let db = TempDb::new("redaction");
        let store = db.store();
        let event = BusEvent::new(
            "hermes",
            "run_finished",
            "login password=hunter2 token=tok_live_123",
        )
        .with_run_id("run-secret")
        .with_ts("2026-08-05T10:00:00Z")
        .with_metadata(json!({
            "api_key": "sk-fake123456",
            "nested": {"password": "p@ss"},
            "llm": "deepseek"
        }));

        let (url, captured, handle) = spawn_mock_xavier(
            MockResponse::json(500, json!({"status": "error"})),
            MockResponse::json(200, json!({"status": "ok"})),
        )
        .await;
        let sink = sink_for(&url);

        let prepared = sink.build_memory(&event);
        assert_eq!(prepared, sink.build_memory(&event));
        assert!(!prepared.content.contains("hunter2"));
        assert!(!prepared.content.contains("tok_live_123"));
        assert!(prepared.content.contains("[REDACTED]"));
        assert_eq!(prepared.metadata["trace"]["api_key"], "[REDACTED]");
        assert_eq!(
            prepared.metadata["trace"]["nested"]["password"],
            "[REDACTED]"
        );
        assert_eq!(prepared.metadata["trace"]["llm"], "deepseek");
        assert_eq!(prepared.kind, "execution");
        assert_eq!(
            prepared.path,
            "gestalt/bus/executions/2026-08-05T10-00-00Z-run-secret"
        );

        let first = deliver_event_verified(&store, &sink, &event, "evt-redact", fixed_now())
            .await
            .expect("first attempt");
        assert!(matches!(first, DeliveryOutcome::Failed { .. }));

        let second = deliver_event_verified(
            &store,
            &sink,
            &event,
            "evt-redact",
            fixed_now() + Duration::seconds(2),
        )
        .await
        .expect("second attempt");
        assert!(matches!(second, DeliveryOutcome::Failed { .. }));

        let requests = captured.lock().expect("captured lock").clone();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].body, requests[1].body);
        assert!(!requests[0].body.contains("hunter2"));
        assert!(!requests[0].body.contains("tok_live_123"));
        assert!(!requests[0].body.contains("sk-fake123456"));

        let sent: serde_json::Value =
            serde_json::from_str(&requests[0].body).expect("add body json");
        assert_eq!(sent["path"], prepared.path);
        assert!(sent.get("kind").is_none());
        assert_eq!(sent["content"], prepared.content);
        assert_eq!(sent["metadata"]["kind"], "event");
        assert_eq!(sent["metadata"]["evidence_kind"], "execution_trace");
        assert_eq!(sent["metadata"]["gestalt_kind"], "execution");
        for (k, v) in prepared
            .metadata
            .as_object()
            .expect("prepared metadata object")
        {
            assert_eq!(&sent["metadata"][k], v, "preserved metadata key {k}");
        }

        let row = store
            .get_xavier_delivery("evt-redact")
            .expect("read delivery")
            .expect("delivery row");
        assert_eq!(row.attempts, 2);
        assert_eq!(row.state, "retry");
        // Second failure uses backoff(prior_attempts = 1) = 4s.
        assert_eq!(
            row.next_attempt_at,
            (fixed_now() + Duration::seconds(2 + 4))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        );

        handle.abort();
    }
}
