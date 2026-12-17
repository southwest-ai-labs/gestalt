//! High-ROI Performance & Efficiency Primitives for Gestalt (`F07`).
//!
//! Zero external crates, zero new daemons — solves the top bottlenecks of local
//! agent buses & log tailers without increasing codebase complexity:
//! 1. `SignalFilter`: Drops noisy streaming/heartbeat lines at collector edge.
//! 2. `BoundedEventBatcher`: Micro-batches events with bounded O(1) ring-buffer dedup
//!    to eliminate per-line HTTP & SQLite WAL write amplification.
//! 3. `AdaptivePoller` + `FileFingerprint`: O(1) `(len, mtime)` fast-skip + adaptive
//!    idle backoff (500ms active -> 10s idle), safe across Linux, macOS, Windows & WSL2.
//! 4. `SqliteTuningPreset`: Proven SQLite WAL pragmas + passive checkpoint + retention SQL.
//! 5. `compact_cli_output`: Head+tail smart trimmer so CLI tools never flood agent context.

use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};

/// High-signal event filter executed at the collector edge BEFORE HTTP/SQLite.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SignalFilterConfig {
    /// Drop noisy streaming/progress events by default
    #[serde(default = "default_true")]
    pub drop_progress_noise: bool,
    /// Minimum summary length to accept for generic `log_line` events
    #[serde(default = "default_min_log_len")]
    pub min_generic_log_chars: usize,
    /// Explicit event_types always allowed through
    #[serde(default = "default_high_signal_types")]
    pub high_signal_types: Vec<String>,
}

fn default_true() -> bool {
    true
}
fn default_min_log_len() -> usize {
    12
}
fn default_high_signal_types() -> Vec<String> {
    vec![
        "run_started".to_string(),
        "run_finished".to_string(),
        "run_failed".to_string(),
        "run_cancelled".to_string(),
        "tool_executed".to_string(),
        "review_approved".to_string(),
        "review_blocked".to_string(),
        "decision".to_string(),
        "insight".to_string(),
    ]
}

impl Default for SignalFilterConfig {
    fn default() -> Self {
        Self {
            drop_progress_noise: true,
            min_generic_log_chars: default_min_log_len(),
            high_signal_types: default_high_signal_types(),
        }
    }
}

impl SignalFilterConfig {
    /// Returns `true` if the event carries enough signal to enter the Bus & Xavier.
    pub fn should_keep(&self, event_type: &str, summary: &str) -> bool {
        let et = event_type.trim().to_ascii_lowercase();
        if self.high_signal_types.iter().any(|h| h == &et) {
            return true;
        }
        if self.drop_progress_noise
            && matches!(
                et.as_str(),
                "agent_progress" | "heartbeat" | "ping" | "stream_delta" | "token_chunk"
            )
        {
            return false;
        }
        if et == "log_line" || et == "agent_log_entry" {
            return summary.trim().chars().count() >= self.min_generic_log_chars;
        }
        true
    }
}

/// Bounded micro-batcher with O(1) fixed-memory ring deduplication.
/// Prevents per-line HTTP chatter and SQLite WAL write amplification.
#[derive(Debug, Clone)]
pub struct BoundedEventBatcher<T> {
    max_batch_size: usize,
    max_dedup_capacity: usize,
    pending: Vec<T>,
    seen_set: HashSet<String>,
    seen_order: VecDeque<String>,
    dropped_duplicates: u64,
}

impl<T> BoundedEventBatcher<T> {
    pub fn new(max_batch_size: usize, max_dedup_capacity: usize) -> Self {
        Self {
            max_batch_size: max_batch_size.max(1),
            max_dedup_capacity: max_dedup_capacity.max(16),
            pending: Vec::with_capacity(max_batch_size.max(1)),
            seen_set: HashSet::new(),
            seen_order: VecDeque::new(),
            dropped_duplicates: 0,
        }
    }

    /// Pushes an event if its `dedup_key` was not recently seen.
    /// Returns `Some(batch)` immediately when `max_batch_size` is reached.
    pub fn push(&mut self, dedup_key: String, item: T) -> Option<Vec<T>> {
        if self.seen_set.contains(&dedup_key) {
            self.dropped_duplicates = self.dropped_duplicates.saturating_add(1);
            return None;
        }

        if self.seen_order.len() >= self.max_dedup_capacity {
            if let Some(evicted) = self.seen_order.pop_front() {
                self.seen_set.remove(&evicted);
            }
        }
        self.seen_set.insert(dedup_key.clone());
        self.seen_order.push_back(dedup_key);
        self.pending.push(item);

        if self.pending.len() >= self.max_batch_size {
            Some(self.flush())
        } else {
            None
        }
    }

    /// Flushes all currently buffered items (e.g. on flush timer or shutdown).
    pub fn flush(&mut self) -> Vec<T> {
        std::mem::take(&mut self.pending)
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn dropped_duplicates(&self) -> u64 {
        self.dropped_duplicates
    }
}

/// Fast O(1) file metadata fingerprint to skip unchanged log files before `File::open`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileFingerprint {
    pub len: u64,
    pub modified_secs: u64,
}

impl FileFingerprint {
    pub fn is_unchanged(&self, current: Self) -> bool {
        self.len == current.len && self.modified_secs == current.modified_secs
    }
}

/// Adaptive polling interval controller: snappy when agents are writing, ultra-low CPU when idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdaptivePoller {
    pub min_ms: u64,
    pub max_ms: u64,
    pub current_ms: u64,
}

impl AdaptivePoller {
    pub fn new(min_ms: u64, max_ms: u64) -> Self {
        let lo = min_ms.max(100);
        let hi = max_ms.max(lo);
        Self {
            min_ms: lo,
            max_ms: hi,
            current_ms: lo,
        }
    }

    /// Call after each scan cycle with the number of new events observed.
    pub fn next_interval_ms(&mut self, events_found: usize) -> u64 {
        if events_found > 0 {
            self.current_ms = self.min_ms;
        } else {
            self.current_ms = (self.current_ms.saturating_mul(2)).min(self.max_ms);
        }
        self.current_ms
    }
}

/// Recommended SQLite WAL pragmas & retention SQL for `StateDb` single-writer batching.
pub struct SqliteTuningPreset;

impl SqliteTuningPreset {
    pub const INIT_PRAGMAS: &'static [&'static str] = &[
        "PRAGMA journal_mode = WAL;",
        "PRAGMA synchronous = NORMAL;",
        "PRAGMA busy_timeout = 5000;",
        "PRAGMA temp_store = MEMORY;",
        "PRAGMA cache_size = -16000;",
        "PRAGMA foreign_keys = ON;",
    ];

    pub const PASSIVE_CHECKPOINT_SQL: &'static str = "PRAGMA wal_checkpoint(PASSIVE);";

    /// Returns a safe parameterized retention SQL keeping only the newest `max_rows` rows.
    pub fn bounded_retention_sql(table_name: &str, max_rows: usize) -> Option<String> {
        if !table_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
            || table_name.is_empty()
        {
            return None;
        }
        Some(format!(
            "DELETE FROM {table_name} WHERE rowid NOT IN (SELECT rowid FROM {table_name} ORDER BY rowid DESC LIMIT {max_rows});"
        ))
    }
}

/// Smart head+tail CLI output compactor so agent Skills never ingest giant stdout walls.
/// Keeps 40% head (headers/context) + 60% tail (latest errors/summary).
pub fn compact_cli_output(raw: &str, max_chars: usize) -> String {
    let total = raw.chars().count();
    if total <= max_chars || max_chars < 64 {
        return raw.chars().take(max_chars).collect();
    }
    let marker = format!(
        "\n... [{} chars omitted for token budget] ...\n",
        total - max_chars
    );
    let budget = max_chars.saturating_sub(marker.chars().count());
    let head_len = (budget * 40) / 100;
    let tail_len = budget.saturating_sub(head_len);

    let head: String = raw.chars().take(head_len).collect();
    let tail: String = raw.chars().skip(total.saturating_sub(tail_len)).collect();
    format!("{head}{marker}{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_streaming_noise_and_keeps_high_signal() {
        let f = SignalFilterConfig::default();
        assert!(!f.should_keep("agent_progress", "thinking..."));
        assert!(!f.should_keep("log_line", "ok"));
        assert!(f.should_keep("run_finished", "ok"));
        assert!(f.should_keep("tool_executed", "cargo test"));
    }

    #[test]
    fn batches_and_deduplicates_with_bounded_ring() {
        let mut b = BoundedEventBatcher::new(2, 16);
        assert!(b.push("k1".to_string(), 1).is_none());
        // Duplicate ignored
        assert!(b.push("k1".to_string(), 99).is_none());
        assert_eq!(b.dropped_duplicates(), 1);
        // Second unique triggers batch flush
        let batch = b.push("k2".to_string(), 2).expect("batch should flush");
        assert_eq!(batch, vec![1, 2]);
        assert_eq!(b.pending_len(), 0);
    }

    #[test]
    fn backs_off_when_idle_and_resets_on_activity() {
        let mut p = AdaptivePoller::new(500, 8000);
        assert_eq!(p.next_interval_ms(0), 1000);
        assert_eq!(p.next_interval_ms(0), 2000);
        assert_eq!(p.next_interval_ms(0), 4000);
        assert_eq!(p.next_interval_ms(0), 8000);
        assert_eq!(p.next_interval_ms(0), 8000);
        assert_eq!(p.next_interval_ms(3), 500);
    }

    #[test]
    fn compacts_large_cli_output_preserving_head_and_tail() {
        let big = format!("HEADER_START\n{}\nERROR_TAIL_END", "x".repeat(500));
        let compact = compact_cli_output(&big, 140);
        assert!(compact.contains("HEADER_START"));
        assert!(compact.contains("ERROR_TAIL_END"));
        assert!(compact.contains("omitted for token budget"));
    }
}
