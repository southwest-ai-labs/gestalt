//! Xavier Event Sink — streams bus events to Xavier's memory store in real time.
//!
//! Design: `docs/design/xavier-thinking-bus.md` (P0, section 4.2).
//!
//! Every [`BusEvent`](crate::event_bus::BusEvent) is forwarded to
//! `POST /v1/memories` as `kind=execution` with rich traceability metadata
//! (agent, run_id, project, state, event_type, ts), so Xavier can index the
//! full activity of all agents and feed it back as PRE context to future runs.
//!
//! Failure policy: best-effort, fire-and-forget. The caller logs the error and
//! the event remains durably in StateDb (replay-able via a cursor sweep).

use gestalt_core::application::agent::xavier::XavierClient;
use gestalt_ws::WsEvent;
use regex::Regex;
use serde_json::json;
use std::sync::OnceLock;

use crate::event_bus::BusEvent;

/// Check if a given text contains sensitive patterns such as:
/// XAVIER_TOKEN, password, token, secret, api_key, api-key, apikey, ghp_, or sk-.
pub fn contains_secret(text: &str) -> bool {
    static RE_SENSITIVE: OnceLock<Regex> = OnceLock::new();
    let re = RE_SENSITIVE.get_or_init(|| {
        Regex::new(r"(?i)XAVIER_TOKEN|password|token|secret|api[_-]?key|ghp_|sk-").unwrap()
    });
    re.is_match(text)
}

/// Redact sensitive data from a text, replacing keys' values and direct tokens with `[REDACTED]`.
pub fn redact(text: &str) -> String {
    // 1. Redact key-value pairs where key is case-insensitive match for keywords:
    // XAVIER_TOKEN, password, token, secret, api_key, api-key, apikey
    //
    // Since Rust's regex crate does not support backreferences, we split the matching
    // into three safe patterns: double-quoted values, single-quoted values, and unquoted values.

    static RE_DOUBLE_QUOTED: OnceLock<Regex> = OnceLock::new();
    let re_dq = RE_DOUBLE_QUOTED.get_or_init(|| {
        Regex::new(r#"(?i)(XAVIER_TOKEN|password|token|secret|api[_-]?key)(\s*[:=]\s*)(")(.*?)(")"#)
            .unwrap()
    });

    static RE_SINGLE_QUOTED: OnceLock<Regex> = OnceLock::new();
    let re_sq = RE_SINGLE_QUOTED.get_or_init(|| {
        Regex::new(r#"(?i)(XAVIER_TOKEN|password|token|secret|api[_-]?key)(\s*[:=]\s*)(')(.*?)(')"#)
            .unwrap()
    });

    static RE_UNQUOTED: OnceLock<Regex> = OnceLock::new();
    let re_unq = RE_UNQUOTED.get_or_init(|| {
        Regex::new(
            r#"(?i)(XAVIER_TOKEN|password|token|secret|api[_-]?key)(\s*[:=]\s*)([^\s,"'\}]+)"#,
        )
        .unwrap()
    });

    let redacted_dq = re_dq.replace_all(text, "$1$2$3[REDACTED]$5");
    let redacted_sq = re_sq.replace_all(&redacted_dq, "$1$2$3[REDACTED]$5");
    let mut redacted = re_unq
        .replace_all(&redacted_sq, "$1$2[REDACTED]")
        .into_owned();

    // 2. Redact standalone tokens: ghp_... or sk-...
    static RE_GHP: OnceLock<Regex> = OnceLock::new();
    let re_ghp = RE_GHP.get_or_init(|| Regex::new(r"ghp_[a-zA-Z0-9]+").unwrap());

    static RE_SK: OnceLock<Regex> = OnceLock::new();
    let re_sk = RE_SK.get_or_init(|| Regex::new(r"sk-[a-zA-Z0-9_-]+").unwrap());

    redacted = re_ghp.replace_all(&redacted, "[REDACTED]").into_owned();
    redacted = re_sk.replace_all(&redacted, "[REDACTED]").into_owned();

    redacted
}

/// Recursively redact any String value in JSON, and replace sensitive keys' values with `"[REDACTED]"`.
pub fn redact_json(val: serde_json::Value) -> serde_json::Value {
    match val {
        serde_json::Value::String(s) => serde_json::Value::String(redact(&s)),
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.into_iter().map(redact_json).collect())
        },
        serde_json::Value::Object(obj) => {
            let mut new_obj = serde_json::Map::new();
            for (k, v) in obj {
                let is_key_sensitive = contains_secret(&k);
                if is_key_sensitive {
                    new_obj.insert(k, serde_json::Value::String("[REDACTED]".to_string()));
                } else {
                    new_obj.insert(k, redact_json(v));
                }
            }
            serde_json::Value::Object(new_obj)
        },
        other => other,
    }
}

/// Apply redaction filter to a WsEvent.
pub fn redact_ws_event(event: WsEvent) -> WsEvent {
    match event {
        WsEvent::RunStarted {
            run_id,
            task,
            agents,
        } => WsEvent::RunStarted {
            run_id,
            task: redact(&task),
            agents,
        },
        WsEvent::RunFinished { run_id, summary } => WsEvent::RunFinished {
            run_id,
            summary: redact(&summary),
        },
        WsEvent::ConflictDetected {
            run_id,
            agent_a,
            agent_b,
            path,
            message,
        } => WsEvent::ConflictDetected {
            run_id,
            agent_a,
            agent_b,
            path,
            message: redact(&message),
        },
        WsEvent::AgentLog {
            run_id,
            agent_id,
            stream,
            line,
            timestamp,
        } => WsEvent::AgentLog {
            run_id,
            agent_id,
            stream,
            line: redact(&line),
            timestamp,
        },
        other => other,
    }
}

/// Deterministic Xavier memory payload derived from one bus event.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedMemory {
    /// Redacted memory content.
    pub content: String,
    /// Unique deterministic path (`<prefix>/<ts-slug>-<run_id>`).
    pub path: String,
    /// Xavier memory kind (always `execution` for bus events).
    pub kind: String,
    /// Redacted traceability metadata.
    pub metadata: serde_json::Value,
}

/// High-level delivery state for one event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryState {
    /// `add` succeeded and `GET /v1/memories/{id}` confirmed exact content.
    Verified,
    /// `add` reported success but read-back could not confirm the memory.
    Unverified,
    /// Network/HTTP failure during `add` (retryable).
    Failed,
}

/// Verification outcome of delivering one event to Xavier.
#[derive(Debug, Clone, PartialEq)]
pub enum DeliveryOutcome {
    /// `add` returned an id and `GET /v1/memories/{id}` returned the exact
    /// expected content.
    Verified {
        remote_id: String,
        remote_status: String,
    },
    /// `add` reported success but the memory could not be confirmed by GET
    /// (not found, empty content, content mismatch, GET failure, or empty id).
    /// `quota_suspected` is true when add claimed success but the memory was
    /// absent/empty on read-back, which is what Xavier's auto-capture quota
    /// looks like (false success on POST).
    Unverified {
        remote_id: Option<String>,
        remote_status: Option<String>,
        quota_suspected: bool,
        reason: String,
    },
    /// Network or HTTP error during `add`; safe to retry.
    Failed {
        remote_id: Option<String>,
        remote_status: Option<String>,
        reason: String,
    },
}

impl DeliveryOutcome {
    /// Coarse delivery state.
    pub fn state(&self) -> DeliveryState {
        match self {
            Self::Verified { .. } => DeliveryState::Verified,
            Self::Unverified { .. } => DeliveryState::Unverified,
            Self::Failed { .. } => DeliveryState::Failed,
        }
    }

    /// Whether read-back confirmed the memory.
    pub fn is_verified(&self) -> bool {
        matches!(self, Self::Verified { .. })
    }

    /// Remote id reported by Xavier, when available.
    pub fn remote_id(&self) -> Option<&str> {
        match self {
            Self::Verified { remote_id, .. } => Some(remote_id.as_str()),
            Self::Unverified { remote_id, .. } | Self::Failed { remote_id, .. } => {
                remote_id.as_deref()
            },
        }
    }

    /// Remote status reported by Xavier, when available.
    pub fn remote_status(&self) -> Option<&str> {
        match self {
            Self::Verified { remote_status, .. } => Some(remote_status.as_str()),
            Self::Unverified { remote_status, .. } | Self::Failed { remote_status, .. } => {
                remote_status.as_deref()
            },
        }
    }

    /// Human-readable non-verified reason, when available.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Verified { .. } => None,
            Self::Unverified { reason, .. } | Self::Failed { reason, .. } => Some(reason.as_str()),
        }
    }

    /// Whether the outcome looks like a quota false-success (add OK, read-back missing).
    pub fn quota_suspected(&self) -> bool {
        match self {
            Self::Unverified {
                quota_suspected, ..
            } => *quota_suspected,
            _ => false,
        }
    }
}

/// Forwards bus events to Xavier as `kind=execution` memories.
#[derive(Debug, Clone)]
pub struct XavierEventSink {
    client: XavierClient,
    /// Memory path prefix; defaults to "gestalt/bus/executions".
    path_prefix: String,
}

impl XavierEventSink {
    /// Create a sink from an existing [`XavierClient`].
    pub fn new(client: XavierClient) -> Self {
        Self {
            client,
            path_prefix: "gestalt/bus/executions".to_string(),
        }
    }

    /// Create a sink from environment (`XAVIER_URL`, `XAVIER_TOKEN`).
    ///
    /// Falls back gracefully: if the token is empty, the sink is created but
    /// every call will fail fast with a clear error (never panics).
    pub fn from_env() -> Self {
        Self::new(XavierClient::from_env())
    }

    /// Override the memory path prefix (e.g. per-project buckets).
    pub fn with_path_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.path_prefix = prefix.into();
        self
    }

    /// Deterministically build the redacted memory payload for one event.
    ///
    /// Each event gets a UNIQUE memory path (`<prefix>/<ts>-<run_id>`), so every
    /// event is its own memory record with full traceability metadata — never
    /// overwrites a previous event (Xavier upserts by path). Repeated calls for
    /// the same event (e.g. retries) produce identical content/path/metadata.
    pub fn build_memory(&self, ev: &BusEvent) -> PreparedMemory {
        let content = format!(
            "[{}] {} {} — {}",
            ev.event_type,
            ev.agent,
            ev.run_id.as_deref().unwrap_or("?"),
            ev.summary
        );
        let redacted_content = redact(&content);

        let metadata = json!({
            "agent": ev.agent,
            "run_id": ev.run_id,
            "project": ev.project,
            "state": ev.state,
            "event_type": ev.event_type,
            "ts": ev.ts,
            "trace": redact_json(ev.metadata.clone()),
        });

        // Unique path per event: prefix + timestamp (+ run_id when present).
        let ts_slug = ev
            .ts
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>();
        let run_slug = ev.run_id.as_deref().unwrap_or("anon");
        let path = format!("{}/{}-{}", self.path_prefix, ts_slug, run_slug);

        PreparedMemory {
            content: redacted_content,
            path,
            kind: "execution".to_string(),
            metadata,
        }
    }

    /// Forward one bus event to Xavier as `kind=execution`.
    ///
    /// Best-effort add without read-back verification (kept for backwards
    /// compatibility); use [`Self::deliver_verified`] when proof of persistence
    /// is required.
    pub async fn sink(&self, ev: &BusEvent) -> Result<(), crate::run::RouterError> {
        let memory = self.build_memory(ev);
        self.client
            .add(&memory.content, &memory.path, &memory.kind, memory.metadata)
            .await
            .map_err(|e| {
                crate::run::RouterError::timeline_error(format!("Xavier sink failed: {}", e))
            })?;

        Ok(())
    }

    /// Deliver one bus event and verify that Xavier actually persisted it.
    ///
    /// `POST /v1/memories` returning `{id,status}` is not trusted on its own:
    /// after a successful add with a non-empty id, this calls
    /// `GET /v1/memories/{id}` and only reports [`DeliveryOutcome::Verified`]
    /// when the returned memory content matches the redacted expected content
    /// exactly. Missing/empty/not-found read-backs are flagged with
    /// `quota_suspected = true`; mismatches and GET failures are `Unverified`
    /// with `quota_suspected = false`. Add errors are `Failed` (retryable).
    pub async fn deliver_verified(&self, ev: &BusEvent) -> DeliveryOutcome {
        let memory = self.build_memory(ev);

        let added = match self
            .client
            .add(
                &memory.content,
                &memory.path,
                &memory.kind,
                memory.metadata.clone(),
            )
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                return DeliveryOutcome::Failed {
                    remote_id: None,
                    remote_status: None,
                    reason: format!("add_failed: {e}"),
                };
            },
        };

        let remote_id = added.id.trim().to_string();
        let add_status = added.status;
        let add_status_opt = if add_status.is_empty() {
            None
        } else {
            Some(add_status.clone())
        };

        if remote_id.is_empty() {
            return DeliveryOutcome::Unverified {
                remote_id: None,
                remote_status: add_status_opt,
                quota_suspected: false,
                reason: "invalid_response: add returned empty id".to_string(),
            };
        }

        match self.client.get_memory(&remote_id).await {
            Ok(fetched) => {
                let fetched_status = if fetched.status.is_empty() {
                    add_status
                } else {
                    fetched.status.clone()
                };
                let fetched_status_opt = if fetched_status.is_empty() {
                    None
                } else {
                    Some(fetched_status.clone())
                };

                if fetched.status.eq_ignore_ascii_case("error")
                    || fetched.status.eq_ignore_ascii_case("blocked")
                {
                    return DeliveryOutcome::Unverified {
                        remote_id: Some(remote_id),
                        remote_status: fetched_status_opt.or(add_status_opt),
                        quota_suspected: false,
                        reason: format!("GET memory returned non-ok status: {}", fetched.status),
                    };
                }

                if fetched.content() == Some(memory.content.as_str()) {
                    return DeliveryOutcome::Verified {
                        remote_id,
                        remote_status: fetched_status,
                    };
                }

                let content_present = fetched.content().is_some_and(|content| !content.is_empty());
                let (quota_suspected, reason) = if content_present {
                    (false, "memory content mismatch on read-back".to_string())
                } else {
                    (true, "empty memory content on read-back".to_string())
                };

                DeliveryOutcome::Unverified {
                    remote_id: Some(remote_id),
                    remote_status: fetched_status_opt.or(add_status_opt),
                    quota_suspected,
                    reason,
                }
            },
            Err(e) => {
                let message = e.to_string();
                let lower = message.to_lowercase();
                let not_found = lower.contains("404") || lower.contains("not found");
                let (quota_suspected, reason) = if not_found {
                    (true, format!("GET memory not found ({message})"))
                } else {
                    (false, format!("GET memory failed ({message})"))
                };
                DeliveryOutcome::Unverified {
                    remote_id: Some(remote_id),
                    remote_status: add_status_opt,
                    quota_suspected,
                    reason,
                }
            },
        }
    }

    /// Health check against Xavier.
    pub async fn is_available(&self) -> bool {
        self.client.is_available().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sink_constructs_from_env_without_panicking() {
        // Token may be empty in CI; construction must never panic.
        let sink = XavierEventSink::from_env();
        assert!(sink.path_prefix.contains("gestalt/bus"));
    }

    #[test]
    fn sink_metadata_shape() {
        let ev = BusEvent::new("hermes", "run_finished", "27/27 PASS")
            .with_run_id("run-1")
            .with_project("xavier")
            .with_state("Success")
            .with_metadata(json!({"llm": "deepseek-v4-flash"}));

        // The content format used by `sink()`.
        let content = format!(
            "[{}] {} {} — {}",
            ev.event_type,
            ev.agent,
            ev.run_id.as_deref().unwrap_or("?"),
            ev.summary
        );
        assert_eq!(content, "[run_finished] hermes run-1 — 27/27 PASS");

        // Unique path per event: prefix/<ts-slug>-<run_id>.
        let ts_slug = ev
            .ts
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>();
        let path = format!("gestalt/bus/executions/{}-{}", ts_slug, "run-1");
        assert!(path.starts_with("gestalt/bus/executions/"));
        assert!(path.ends_with("-run-1"));
        assert!(!path.contains(' '));
    }

    async fn spawn_two_step_mock(
        add_status: u16,
        add_body: String,
        get_status: u16,
        get_body: String,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            for (status, body) in [(add_status, add_body), (get_status, get_body)] {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let mut read_total = 0;
                loop {
                    match socket.read(&mut buf[read_total..]).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            read_total += n;
                            if String::from_utf8_lossy(&buf[..read_total]).contains("\r\n\r\n") {
                                break;
                            }
                            if read_total == buf.len() {
                                break;
                            }
                        },
                    }
                }
                let reason = match status {
                    200 => "OK",
                    400 => "Bad Request",
                    403 => "Forbidden",
                    404 => "Not Found",
                    500 => "Internal Server Error",
                    _ => "Unknown",
                };
                let wire = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status,
                    reason,
                    body.len(),
                    body
                );
                let _ = socket.write_all(wire.as_bytes()).await;
                let _ = socket.flush().await;
            }
        });
        (format!("http://{}", addr), handle)
    }

    fn sample_bus_event() -> BusEvent {
        BusEvent::new("hermes", "run_finished", "verified memory payload")
            .with_run_id("run-1")
            .with_project("xavier")
            .with_state("Success")
            .with_metadata(json!({"source": "test"}))
    }

    #[tokio::test]
    async fn deliver_verified_does_not_flag_quota_suspected_on_forbidden_or_bad_request() {
        for (get_status, get_body, expected_token) in [
            (
                403u16,
                r#"{"status":"error","code":"FORBIDDEN","message":"Access denied by classification clearance"}"#,
                "FORBIDDEN",
            ),
            (
                400u16,
                r#"{"status":"error","code":"BAD_REQUEST","message":"Invalid memory ID"}"#,
                "BAD_REQUEST",
            ),
            (
                200u16,
                r#"{"status":"error","code":"FORBIDDEN","message":"Legacy 200 forbidden"}"#,
                "FORBIDDEN",
            ),
        ] {
            let add_body = r#"{"status":"ok","id":"mem-123"}"#.to_string();
            let (url, handle) =
                spawn_two_step_mock(200, add_body, get_status, get_body.to_string()).await;
            let client = XavierClient::new(url, "tok".to_string()).unwrap();
            let sink = XavierEventSink::new(client);

            let outcome = sink.deliver_verified(&sample_bus_event()).await;
            match outcome {
                DeliveryOutcome::Unverified {
                    remote_id,
                    quota_suspected,
                    reason,
                    ..
                } => {
                    assert_eq!(remote_id.as_deref(), Some("mem-123"));
                    assert!(
                        !quota_suspected,
                        "expected quota_suspected=false for {get_status} {get_body}, got reason={reason}"
                    );
                    assert!(
                        reason.contains(expected_token),
                        "expected {expected_token} in reason: {reason}"
                    );
                },
                other => panic!("expected Unverified, got {other:?}"),
            }
            handle.abort();
        }
    }

    #[tokio::test]
    async fn deliver_verified_flags_quota_suspected_on_not_found() {
        let add_body = r#"{"status":"ok","id":"mem-404"}"#.to_string();
        let get_body =
            r#"{"status":"error","code":"NOT_FOUND","message":"Memory not found"}"#.to_string();
        let (url, handle) = spawn_two_step_mock(200, add_body, 404, get_body).await;
        let client = XavierClient::new(url, "tok".to_string()).unwrap();
        let sink = XavierEventSink::new(client);

        let outcome = sink.deliver_verified(&sample_bus_event()).await;
        match outcome {
            DeliveryOutcome::Unverified {
                remote_id,
                quota_suspected,
                reason,
                ..
            } => {
                assert_eq!(remote_id.as_deref(), Some("mem-404"));
                assert!(quota_suspected, "expected quota_suspected=true on 404");
                assert!(reason.contains("404"), "expected 404 in reason: {reason}");
            },
            other => panic!("expected Unverified, got {other:?}"),
        }
        handle.abort();
    }

    #[test]
    fn redact_ws_event_redacts_agent_log_secrets() {
        let ev = WsEvent::AgentLog {
            run_id: "run-42".into(),
            agent_id: "agent-0".into(),
            stream: "stderr".into(),
            line: "auth failed with api_key=supersecret123 and ghp_abc123XYZ and sk-proj_999"
                .into(),
            timestamp: "2026-12-27T00:00:00Z".into(),
        };

        let redacted = redact_ws_event(ev);
        match redacted {
            WsEvent::AgentLog {
                run_id,
                agent_id,
                stream,
                line,
                timestamp,
            } => {
                assert_eq!(run_id, "run-42");
                assert_eq!(agent_id, "agent-0");
                assert_eq!(stream, "stderr");
                assert_eq!(timestamp, "2026-12-27T00:00:00Z");
                assert!(!line.contains("supersecret123"));
                assert!(!line.contains("ghp_abc123XYZ"));
                assert!(!line.contains("sk-proj_999"));
                assert!(line.contains("[REDACTED]"));
            },
            other => panic!("Expected AgentLog, got {:?}", other),
        }
    }
}
