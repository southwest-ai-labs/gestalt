//! Privacy-preserving transformations for shadow events.

use crate::bus_security::redact_sensitive_snippet;
use crate::shadow::sqlite_reader::ShadowSourceError;
use crate::shadow::ShadowEvent;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Hard maximum summary length in Unicode scalar values.
pub const MAX_SUMMARY_CHARS: usize = 240;
/// Hard maximum serialized metadata size in bytes.
pub const MAX_METADATA_BYTES: usize = 2048;
/// Hard maximum serialized event size in bytes.
pub const MAX_EVENT_BYTES: usize = 4096;
/// Event schema version included in every metadata object.
pub const EVENT_SCHEMA_VERSION: u32 = 2;

const HMAC_BLOCK_SIZE: usize = 64;
const MAX_MODEL_LEN: usize = 64;

/// HMAC-SHA256 using the `sha2` crate only.
fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut block_key = [0u8; HMAC_BLOCK_SIZE];
    if key.len() > HMAC_BLOCK_SIZE {
        let digest = Sha256::digest(key);
        block_key[..32].copy_from_slice(&digest);
    } else {
        block_key[..key.len()].copy_from_slice(key);
    }

    let mut inner_pad = [0x36u8; HMAC_BLOCK_SIZE];
    let mut outer_pad = [0x5cu8; HMAC_BLOCK_SIZE];
    for i in 0..HMAC_BLOCK_SIZE {
        inner_pad[i] ^= block_key[i];
        outer_pad[i] ^= block_key[i];
    }

    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(data);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner_digest);
    let out = outer.finalize();

    let mut result = [0u8; 32];
    result.copy_from_slice(&out);
    result
}

/// Stable pseudonym `oc_<16 hex>` for a native session id.
///
/// HMAC-SHA256 over `"gestalt-opencode-session-v1\0" || raw_id` keyed by salt.
pub fn pseudonymize_session_id(salt: &[u8], raw_id: &str) -> String {
    let mut data = Vec::with_capacity(30 + raw_id.len());
    data.extend_from_slice(b"gestalt-opencode-session-v1\0");
    data.extend_from_slice(raw_id.as_bytes());
    let mac = hmac_sha256(salt, &data);
    let mut hex = String::with_capacity(19);
    hex.push_str("oc_");
    for byte in mac.iter().take(8) {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Sanitizes a model value (raw JSON string or plain text).
///
/// Only `[A-Za-z0-9._:/-+]`, max 64 chars survives; anything else is `"unknown"`.
pub fn sanitize_model(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return "unknown".to_string();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 {
        return "unknown".to_string();
    }
    let candidate = if trimmed.starts_with('{') {
        serde_json::from_str::<Value>(trimmed)
            .ok()
            .and_then(|v| v.get("id").and_then(|x| x.as_str()).map(|s| s.to_string()))
    } else {
        Some(trimmed.to_string())
    };
    match candidate {
        Some(model) if valid_model(&model) => model,
        _ => "unknown".to_string(),
    }
}

fn valid_model(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_MODEL_LEN
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '/' | '+'))
}

/// Maps idle outcomes to a fixed allowlist; unknown values become `"unknown"`.
pub fn sanitize_outcome(raw: Option<&str>) -> &'static str {
    match raw.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "succeeded" | "success" | "ok" | "completed" => "succeeded",
        "failed" | "failure" | "error" => "failed",
        "interrupted" | "cancelled" | "canceled" | "aborted" => "interrupted",
        _ => "unknown",
    }
}

/// Truncates on a character boundary to at most `max_chars` Unicode scalars.
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    s.chars().take(max_chars).collect()
}

/// Formats epoch milliseconds as RFC3339 UTC with millisecond precision.
pub fn rfc3339_utc(ts_ms: i64) -> String {
    match chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ts_ms) {
        Some(dt) => dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        None => "1970-01-01T00:00:00.000Z".to_string(),
    }
}

/// Deterministic event id from the required logical identity tuple.
///
/// `event_id = "evt_" + hex(SHA-256(schema_version, project, generation, alias,
/// event_type, logical_key))` with NUL separators.
pub fn deterministic_event_id(
    schema_version: u32,
    project: &str,
    generation: u64,
    session_alias: &str,
    event_type: &str,
    logical_key: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(schema_version.to_string().as_bytes());
    hasher.update([0u8]);
    hasher.update(project.as_bytes());
    hasher.update([0u8]);
    hasher.update(generation.to_string().as_bytes());
    hasher.update([0u8]);
    hasher.update(session_alias.as_bytes());
    hasher.update([0u8]);
    hasher.update(event_type.as_bytes());
    hasher.update([0u8]);
    hasher.update(logical_key.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(68);
    out.push_str("evt_");
    for byte in digest.iter() {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Static context shared by all events from one source instance.
pub struct EventContext<'a> {
    pub salt: &'a [u8],
    pub source: &'a str,
    pub provider: &'a str,
    pub agent: &'a str,
    pub project: &'a str,
    pub generation: u64,
}

impl EventContext<'_> {
    fn clean_source(&self) -> String {
        truncate_chars(self.source.trim(), 64)
    }
    fn clean_project(&self) -> String {
        truncate_chars(self.project.trim(), 64)
    }
    fn clean_provider(&self) -> String {
        truncate_chars(self.provider.trim(), 32)
    }
    fn clean_agent(&self) -> String {
        truncate_chars(self.agent.trim(), 64)
    }
}

/// Builds a fully sanitized, size-bounded [`ShadowEvent`].
///
/// Summary is redacted and truncated to 240 chars; metadata is checked against
/// 2 KiB (falling back to minimal fields if needed); the full serialized event
/// is checked against 4 KiB.
#[allow(clippy::too_many_arguments)]
pub fn build_event(
    ctx: &EventContext<'_>,
    raw_session_id: &str,
    model: &str,
    event_type: &str,
    state: &str,
    logical_key: &str,
    ts_ms: i64,
    summary_template: &str,
    extra_metadata: &[(&str, Value)],
) -> Result<ShadowEvent, ShadowSourceError> {
    let alias = pseudonymize_session_id(ctx.salt, raw_session_id);
    let safe_model = sanitize_model(Some(model));
    let project = ctx.clean_project();
    let source = ctx.clean_source();
    let provider = ctx.clean_provider();
    let agent = ctx.clean_agent();
    let safe_event_type = truncate_chars(event_type.trim(), 48);

    let redacted = redact_sensitive_snippet(summary_template);
    let summary = truncate_chars(&redacted, MAX_SUMMARY_CHARS);

    let event_id = deterministic_event_id(
        EVENT_SCHEMA_VERSION,
        &project,
        ctx.generation,
        &alias,
        &safe_event_type,
        logical_key,
    );

    let base_metadata = |minimal: bool, event_id: &str| -> Value {
        let mut obj = Map::new();
        obj.insert("schema_version".into(), Value::from(EVENT_SCHEMA_VERSION));
        obj.insert("event_id".into(), Value::from(event_id.to_string()));
        if !minimal {
            obj.insert("transport".into(), Value::from("sqlite"));
            obj.insert("kind".into(), Value::from("execution"));
            obj.insert("source".into(), Value::from(source.clone()));
            obj.insert("provider".into(), Value::from(provider.clone()));
            obj.insert("model".into(), Value::from(safe_model.clone()));
            for (key, value) in extra_metadata {
                obj.insert((*key).to_string(), value.clone());
            }
        }
        obj.insert("session_alias".into(), Value::from(alias.clone()));
        Value::Object(obj)
    };

    let mut metadata = base_metadata(false, &event_id);
    if serialized_len(&metadata)? > MAX_METADATA_BYTES {
        metadata = base_metadata(true, &event_id);
    }
    if serialized_len(&metadata)? > MAX_METADATA_BYTES {
        return Err(ShadowSourceError::Privacy(
            "metadata exceeds size limit after fallback".to_string(),
        ));
    }

    let event = ShadowEvent {
        event_id,
        agent,
        event_type: safe_event_type,
        project,
        state: truncate_chars(state.trim(), 32),
        summary,
        metadata,
        ts: rfc3339_utc(ts_ms),
    };

    if serialized_len_event(&event)? > MAX_EVENT_BYTES {
        // Retry once with a minimal metadata object and a short alias-only summary.
        let minimal = base_metadata(true, &event.event_id);
        let fallback_summary = truncate_chars(
            &redact_sensitive_snippet(&format!("session {alias} {event_type} model={safe_model}")),
            MAX_SUMMARY_CHARS,
        );
        let fallback = ShadowEvent {
            summary: fallback_summary,
            metadata: minimal,
            ..event
        };
        if serialized_len_event(&fallback)? > MAX_EVENT_BYTES {
            return Err(ShadowSourceError::Privacy(
                "event exceeds size limit after fallback".to_string(),
            ));
        }
        return Ok(fallback);
    }
    Ok(event)
}

fn serialized_len(value: &Value) -> Result<usize, ShadowSourceError> {
    serde_json::to_string(value)
        .map(|s| s.len())
        .map_err(|e| ShadowSourceError::Privacy(format!("metadata serialization failed: {e}")))
}

fn serialized_len_event(event: &ShadowEvent) -> Result<usize, ShadowSourceError> {
    serde_json::to_string(event)
        .map(|s| s.len())
        .map_err(|e| ShadowSourceError::Privacy(format!("event serialization failed: {e}")))
}
