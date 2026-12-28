use crate::bus::BusState;
use axum::{extract::State, response::IntoResponse, Json};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryStats {
    pub process_rss_bytes: u64,
    #[serde(default)]
    pub process_rss_available: bool,
    pub active_state_entries: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ThroughputStats {
    pub write_count: u64,
    pub write_latency_ms: u64,
    pub conflict_count: u64,
    pub retry_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AdminStatusResponse {
    pub service: String,
    pub status: String,
    pub version: String,
    pub memory: MemoryStats,
    pub active_worktrees: usize,
    pub connected_ws_clients: usize,
    pub throughput: ThroughputStats,
}

pub async fn handle_admin_status(State(state): State<BusState>) -> impl IntoResponse {
    let metrics = state.db.metrics();
    let throughput = ThroughputStats {
        write_count: metrics
            .write_count
            .load(std::sync::atomic::Ordering::Relaxed),
        write_latency_ms: metrics
            .write_latency_ms
            .load(std::sync::atomic::Ordering::Relaxed),
        conflict_count: metrics
            .conflict_count
            .load(std::sync::atomic::Ordering::Relaxed),
        retry_count: metrics
            .retry_count
            .load(std::sync::atomic::Ordering::Relaxed),
    };

    let active_worktrees = crate::task_api::active_runs_count();
    let connected_ws_clients = 0;

    let memory = memory_stats_from_rss(get_process_rss(), 0);

    Json(AdminStatusResponse {
        service: "gestalt".to_string(),
        status: "healthy".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        memory,
        active_worktrees,
        connected_ws_clients,
        throughput,
    })
}

const LINUX_PAGE_SIZE_BYTES: u64 = 4096;

fn memory_stats_from_rss(rss: Option<u64>, active_state_entries: usize) -> MemoryStats {
    match rss {
        Some(process_rss_bytes) => MemoryStats {
            process_rss_bytes,
            process_rss_available: true,
            active_state_entries,
        },
        None => {
            tracing::debug!(
                "Process RSS telemetry unavailable on this host (requires Linux /proc/self/statm); reporting 0 bytes"
            );
            MemoryStats {
                process_rss_bytes: 0,
                process_rss_available: false,
                active_state_entries,
            }
        },
    }
}

/// Parses resident set size (in bytes) from a Linux-style `statm` file.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn read_process_rss_from(path: &std::path::Path) -> Option<u64> {
    let statm = std::fs::read_to_string(path).ok()?;
    let rss_pages = statm.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    rss_pages.checked_mul(LINUX_PAGE_SIZE_BYTES)
}

fn get_process_rss() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        read_process_rss_from(std::path::Path::new("/proc/self/statm"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_process_rss_from_valid_statm() {
        let temp_dir = tempfile::tempdir().unwrap();
        let statm_path = temp_dir.path().join("statm");
        std::fs::write(&statm_path, "1000 250 100 10 0 500 0\n").unwrap();

        assert_eq!(read_process_rss_from(&statm_path), Some(250 * 4096));
    }

    #[test]
    fn test_read_process_rss_from_missing_or_malformed() {
        let temp_dir = tempfile::tempdir().unwrap();
        let missing_path = temp_dir.path().join("missing-statm");
        assert_eq!(read_process_rss_from(&missing_path), None);

        let short_path = temp_dir.path().join("short-statm");
        std::fs::write(&short_path, "1000\n").unwrap();
        assert_eq!(read_process_rss_from(&short_path), None);

        let bad_num_path = temp_dir.path().join("bad-num-statm");
        std::fs::write(&bad_num_path, "1000 notanumber 100\n").unwrap();
        assert_eq!(read_process_rss_from(&bad_num_path), None);

        let overflow_path = temp_dir.path().join("overflow-statm");
        std::fs::write(&overflow_path, format!("1000 {}\n", u64::MAX)).unwrap();
        assert_eq!(read_process_rss_from(&overflow_path), None);
    }

    #[test]
    fn test_memory_stats_distinguishes_unavailable_from_zero() {
        let unavailable = memory_stats_from_rss(None, 3);
        assert_eq!(unavailable.process_rss_bytes, 0);
        assert!(!unavailable.process_rss_available);
        assert_eq!(unavailable.active_state_entries, 3);

        let zero = memory_stats_from_rss(Some(0), 3);
        assert_eq!(zero.process_rss_bytes, 0);
        assert!(zero.process_rss_available);
        assert_eq!(zero.active_state_entries, 3);
    }
}
