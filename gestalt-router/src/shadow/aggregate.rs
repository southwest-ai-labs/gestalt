//! Logical-window aggregation of per-session activity counters.
//!
//! Messages and tool parts are never emitted individually. Counters are kept
//! per session and per logical activity window (fixed `activity_window_secs`
//! buckets over event timestamps) and flushed as a single consolidated
//! `session_activity` event per non-empty window.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Consolidated counters for one session inside one logical window bucket.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActivityCounts {
    pub user_messages: u32,
    pub assistant_messages: u32,
    pub tool_calls: u32,
    pub tool_failures: u32,
    /// Last observed event timestamp in this bucket, used for event `ts`.
    pub last_ts_ms: i64,
}

impl ActivityCounts {
    /// Records one user message at `ts_ms`.
    pub fn record_user(&mut self, ts_ms: i64) {
        self.user_messages = self.user_messages.saturating_add(1);
        self.last_ts_ms = self.last_ts_ms.max(ts_ms);
    }

    /// Records one assistant message at `ts_ms`.
    pub fn record_assistant(&mut self, ts_ms: i64) {
        self.assistant_messages = self.assistant_messages.saturating_add(1);
        self.last_ts_ms = self.last_ts_ms.max(ts_ms);
    }

    /// Records one terminal tool execution at `ts_ms`.
    pub fn record_tool_terminal(&mut self, failed: bool, ts_ms: i64) {
        self.tool_calls = self.tool_calls.saturating_add(1);
        if failed {
            self.tool_failures = self.tool_failures.saturating_add(1);
        }
        self.last_ts_ms = self.last_ts_ms.max(ts_ms);
    }

    /// True if the bucket has any count that should be emitted.
    pub fn is_empty(&self) -> bool {
        self.user_messages == 0
            && self.assistant_messages == 0
            && self.tool_calls == 0
            && self.tool_failures == 0
    }
}

/// Computes the logical window bucket start for `ts_ms`.
///
/// A zero window is treated as one second to keep bucket math deterministic.
pub fn window_start_ms(ts_ms: i64, window_secs: u64) -> i64 {
    let secs = window_secs.max(1);
    let window_ms = i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX);
    let bucket = ts_ms.div_euclid(window_ms);
    bucket.saturating_mul(window_ms)
}

/// Pending per-session buckets: session id -> (bucket_start_ms -> counts).
pub type PendingActivityMap = BTreeMap<String, BTreeMap<i64, ActivityCounts>>;

/// Adds counts into the pending map's session/bucket.
pub fn record_pending(
    pending: &mut PendingActivityMap,
    session_id: &str,
    bucket_start_ms: i64,
    update: impl FnOnce(&mut ActivityCounts),
) {
    let session_buckets = pending.entry(session_id.to_string()).or_default();
    let counts = session_buckets.entry(bucket_start_ms).or_default();
    update(counts);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_bucket_math_is_deterministic() {
        assert_eq!(window_start_ms(0, 60), 0);
        assert_eq!(window_start_ms(59_999, 60), 0);
        assert_eq!(window_start_ms(60_000, 60), 60_000);
        assert_eq!(window_start_ms(125_999, 60), 120_000);
        assert_eq!(window_start_ms(1000, 0), 1000);
    }

    #[test]
    fn counts_accumulate_and_track_failures() {
        let mut c = ActivityCounts::default();
        assert!(c.is_empty());
        c.record_user(10);
        c.record_assistant(20);
        c.record_tool_terminal(false, 30);
        c.record_tool_terminal(true, 40);
        assert_eq!(c.user_messages, 1);
        assert_eq!(c.assistant_messages, 1);
        assert_eq!(c.tool_calls, 2);
        assert_eq!(c.tool_failures, 1);
        assert_eq!(c.last_ts_ms, 40);
        assert!(!c.is_empty());
    }
}
