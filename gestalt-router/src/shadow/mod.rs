//! Shadow SQLite sources for F08-02 + F08-04.
//!
//! Provides a read-only SQLite reader for coding-agent state databases
//! (OpenCode first), a privacy-preserving event builder, deterministic cursor
//! pagination, and per-session activity aggregation.
//!
//! Privacy is structurally enforced: SQL never selects prompts, answers,
//! reasoning, titles, directories, commands, arguments, results, raw errors,
//! URLs or tokens. Only explicit control columns and the tool state fields
//! `$.state.status` / `$.name` are read. Before emission, native session ids
//! are pseudonymized with HMAC-SHA256 and all free-form summary text passes
//! through [`bus_security::redact_sensitive_snippet`].

pub mod aggregate;
pub mod correlator;
pub mod opencode;
pub mod privacy;
pub mod sqlite_reader;
pub mod t3;

pub use aggregate::{window_start_ms, ActivityCounts};
pub use correlator::{resolve_opencode_native_session_id, try_resolve_opencode_native_session_id};
pub use opencode::{OpenCodeCursor, OpenCodeSource, PollLimits, PollPage};
pub use privacy::{
    deterministic_event_id, pseudonymize_session_id, rfc3339_utc, sanitize_model, sanitize_outcome,
    truncate_chars, EventContext, MAX_EVENT_BYTES, MAX_METADATA_BYTES, MAX_SUMMARY_CHARS,
};
pub use sqlite_reader::{ShadowSourceError, SqliteReader};
pub use t3::{T3Cursor, T3PollPage, T3Source};

use serde::{Deserialize, Serialize};

/// Default environment variable used as HMAC salt for pseudonymization.
pub const DEFAULT_PSEUDONYM_SALT_ENV: &str = "GESTALT_SHADOW_PSEUDONYM_SALT";

/// Fallback salt used when the configured environment variable is unset.
///
/// This is a fixed domain-separation key, not a secret: it guarantees stable
/// aliases across restarts while still preventing raw native ids from being
/// stored in emitted events. Operators can set `GESTALT_SHADOW_PSEUDONYM_SALT`
/// to rotate aliases per deployment (documented decision; env optional).
pub const FALLBACK_PSEUDONYM_SALT: &str = "gestalt-shadow-sqlite-v1";

fn default_true() -> bool {
    true
}

fn default_profile() -> String {
    "default".to_string()
}

fn default_bootstrap() -> String {
    "active_only".to_string()
}

fn default_active_within_secs() -> u64 {
    900
}

fn default_overlap_secs() -> u64 {
    120
}

fn default_max_rows_per_poll() -> usize {
    500
}

fn default_busy_timeout_ms() -> u64 {
    150
}

fn default_pseudonym_salt_env() -> String {
    DEFAULT_PSEUDONYM_SALT_ENV.to_string()
}

fn default_batch_size() -> usize {
    32
}

fn default_activity_window_secs() -> u64 {
    60
}

fn default_xavier_summary_interval_secs() -> u64 {
    300
}

fn default_xavier_budget_per_hour() -> u64 {
    120
}

/// Privacy flags kept for config compatibility. Content capture is never
/// implemented by the SQLite shadow source regardless of these flags.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PrivacyConfig {
    pub capture_content: bool,
    pub capture_titles: bool,
    pub capture_paths: bool,
    pub capture_tool_args: bool,
    pub capture_tool_results: bool,
    pub capture_errors: bool,
    pub capture_reasoning: bool,
    /// Environment variable holding the optional pseudonymization salt.
    #[serde(default = "default_pseudonym_salt_env")]
    pub pseudonym_salt_env: String,
}

impl Default for PrivacyConfig {
    fn default() -> Self {
        Self {
            capture_content: false,
            capture_titles: false,
            capture_paths: false,
            capture_tool_args: false,
            capture_tool_results: false,
            capture_errors: false,
            capture_reasoning: false,
            pseudonym_salt_env: default_pseudonym_salt_env(),
        }
    }
}

impl PrivacyConfig {
    /// True when any capture flag is enabled. The SQLite source still refuses
    /// to capture content; this is used only for a configuration warning.
    pub fn requests_content_capture(&self) -> bool {
        self.capture_content
            || self.capture_titles
            || self.capture_paths
            || self.capture_tool_args
            || self.capture_tool_results
            || self.capture_errors
            || self.capture_reasoning
    }
}

/// Delivery/aggregation pacing shared with the collector plan.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DeliveryConfig {
    #[serde(default = "default_batch_size")]
    pub batch_size: usize,
    #[serde(default = "default_activity_window_secs")]
    pub activity_window_secs: u64,
    #[serde(default = "default_xavier_summary_interval_secs")]
    pub xavier_summary_interval_secs: u64,
    #[serde(default = "default_xavier_budget_per_hour")]
    pub xavier_budget_per_hour: u64,
}

impl Default for DeliveryConfig {
    fn default() -> Self {
        Self {
            batch_size: default_batch_size(),
            activity_window_secs: default_activity_window_secs(),
            xavier_summary_interval_secs: default_xavier_summary_interval_secs(),
            xavier_budget_per_hour: default_xavier_budget_per_hour(),
        }
    }
}

/// One SQLite shadow source entry (`[[sqlite.sources]]`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SqliteSourceConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_adapter")]
    pub adapter: String,
    #[serde(default)]
    pub path: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_adapter() -> String {
    "opencode".to_string()
}

impl Default for SqliteSourceConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            adapter: default_adapter(),
            path: String::new(),
            enabled: true,
        }
    }
}

/// `[sqlite]` section configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SqliteShadowConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_profile")]
    pub profile: String,
    #[serde(default = "default_bootstrap")]
    pub bootstrap: String,
    #[serde(default = "default_active_within_secs")]
    pub active_within_secs: u64,
    #[serde(default = "default_overlap_secs")]
    pub overlap_secs: u64,
    #[serde(default = "default_max_rows_per_poll")]
    pub max_rows_per_poll: usize,
    #[serde(default = "default_busy_timeout_ms")]
    pub busy_timeout_ms: u64,
    #[serde(default)]
    pub privacy: PrivacyConfig,
    #[serde(default)]
    pub delivery: DeliveryConfig,
    #[serde(default)]
    pub sources: Vec<SqliteSourceConfig>,
}

impl Default for SqliteShadowConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            profile: default_profile(),
            bootstrap: default_bootstrap(),
            active_within_secs: default_active_within_secs(),
            overlap_secs: default_overlap_secs(),
            max_rows_per_poll: default_max_rows_per_poll(),
            busy_timeout_ms: default_busy_timeout_ms(),
            privacy: PrivacyConfig::default(),
            delivery: DeliveryConfig::default(),
            sources: Vec::new(),
        }
    }
}

/// Top-level TOML wrapper supporting `[sqlite]` and `[[sqlite.sources]]`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ShadowSqliteFileConfig {
    pub sqlite: SqliteShadowConfig,
}

/// Public shadow event emitted to the Gestalt Event Bus.
///
/// This intentionally does not reuse or modify `NormalizedShadowEvent`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShadowEvent {
    pub event_id: String,
    pub agent: String,
    pub event_type: String,
    pub project: String,
    pub state: String,
    pub summary: String,
    pub metadata: serde_json::Value,
    pub ts: String,
}

impl ShadowEvent {
    /// Converts this event into a canonical bus event without inventing `run_id`.
    ///
    /// The deterministic `event_id` is always mirrored into
    /// `metadata.event_id` so the bus can enforce durable idempotency.
    pub fn to_bus_event(&self) -> gestalt_ws::BusEvent {
        let mut ev = gestalt_ws::BusEvent::new(
            self.agent.clone(),
            self.event_type.clone(),
            self.summary.clone(),
        );
        ev.run_id = None;
        ev.project = Some(self.project.clone());
        ev.state = Some(self.state.clone());
        let mut metadata = self.metadata.clone();
        match &mut metadata {
            serde_json::Value::Object(map) => {
                map.insert(
                    "event_id".to_string(),
                    serde_json::Value::String(self.event_id.clone()),
                );
            },
            _ => {
                metadata = serde_json::json!({ "event_id": self.event_id.clone() });
            },
        }
        ev.metadata = metadata;
        ev.ts = self.ts.clone();
        ev
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_bus_event_mirrors_event_id_into_metadata() {
        let event = ShadowEvent {
            event_id: "evt_test_123".to_string(),
            agent: "shadow-opencode".to_string(),
            event_type: "session_started".to_string(),
            project: "default".to_string(),
            state: "Running".to_string(),
            summary: "session started".to_string(),
            metadata: serde_json::json!({"schema_version": 2, "session_alias": "oc_abc"}),
            ts: "2026-01-01T00:00:00.000Z".to_string(),
        };
        let bus = event.to_bus_event();
        assert_eq!(
            bus.metadata.get("event_id").and_then(|v| v.as_str()),
            Some("evt_test_123")
        );
        assert_eq!(
            bus.metadata.get("session_alias"),
            Some(&serde_json::json!("oc_abc"))
        );
        assert_eq!(bus.run_id, None);
    }
}
