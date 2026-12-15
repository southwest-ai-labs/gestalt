//! ATLAS ADR-003 Telemetry JSON Contract (PR #646) & Live Conflict Hardening (`FEAT-GT-008`).

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const TELEMETRY_SCHEMA_VERSION: &str = "atlas-adr003-v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TelemetryRunRecord {
    pub schema_version: String,
    pub run_id: String,
    pub project_namespace: String,
    pub started_at: String,
    pub duration_ms: u64,
    pub agents_total: usize,
    pub agents_succeeded: usize,
    pub agents_failed: usize,
    #[serde(default)]
    pub review_blocked_branches: Vec<String>,
    pub conflicts_detected: usize,
    pub tokens_estimated: u64,
}

impl TelemetryRunRecord {
    pub fn to_compact_json(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|e| format!("Telemetry serialization failed: {e}"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WriteSetConflict {
    pub agent_a: String,
    pub agent_b: String,
    pub normalized_path: String,
    pub reason: String,
}

/// Normalizes a repo-relative path across Windows/Linux (`\` -> `/`, trims leading `./`).
pub fn normalize_write_path(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    while s.contains("//") {
        s = s.replace("//", "/");
    }
    s.trim_end_matches('/').to_string()
}

/// Hardened live conflict detector (`FEAT-GT-008`):
/// Detects both exact-file overlaps and directory-prefix containment overlaps
/// across concurrent agents' write sets.
pub fn detect_write_set_conflicts(
    agent_writes: &BTreeMap<String, Vec<String>>,
) -> Vec<WriteSetConflict> {
    let normalized: Vec<(String, BTreeSet<String>)> = agent_writes
        .iter()
        .map(|(agent, paths)| {
            let set = paths
                .iter()
                .map(|p| normalize_write_path(p))
                .filter(|p| !p.is_empty())
                .collect();
            (agent.clone(), set)
        })
        .collect();

    let mut conflicts = Vec::new();
    for i in 0..normalized.len() {
        for j in (i + 1)..normalized.len() {
            let (agent_a, set_a) = &normalized[i];
            let (agent_b, set_b) = &normalized[j];
            for pa in set_a {
                for pb in set_b {
                    if pa == pb {
                        conflicts.push(WriteSetConflict {
                            agent_a: agent_a.clone(),
                            agent_b: agent_b.clone(),
                            normalized_path: pa.clone(),
                            reason: "exact_path_overlap".to_string(),
                        });
                    } else if is_dir_prefix(pa, pb) || is_dir_prefix(pb, pa) {
                        let shorter = if pa.len() <= pb.len() { pa } else { pb };
                        conflicts.push(WriteSetConflict {
                            agent_a: agent_a.clone(),
                            agent_b: agent_b.clone(),
                            normalized_path: shorter.clone(),
                            reason: "directory_prefix_overlap".to_string(),
                        });
                    }
                }
            }
        }
    }
    conflicts
}

fn is_dir_prefix(parent: &str, child: &str) -> bool {
    child
        .strip_prefix(parent)
        .is_some_and(|rest| rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_cross_os_exact_and_prefix_conflicts() {
        let mut writes = BTreeMap::new();
        writes.insert(
            "agent-1".to_string(),
            vec!["./src\\router.rs".to_string(), "src/auth".to_string()],
        );
        writes.insert(
            "agent-2".to_string(),
            vec!["src/router.rs".to_string(), "src/auth/oauth.rs".to_string()],
        );

        let conflicts = detect_write_set_conflicts(&writes);
        assert_eq!(conflicts.len(), 2);
        assert!(conflicts.iter().any(|c| c.reason == "exact_path_overlap"));
        assert!(conflicts
            .iter()
            .any(|c| c.reason == "directory_prefix_overlap"));
    }

    #[test]
    fn serializes_adr003_telemetry_json() {
        let rec = TelemetryRunRecord {
            schema_version: TELEMETRY_SCHEMA_VERSION.to_string(),
            run_id: "run-1".to_string(),
            project_namespace: "app/gestalt/instance/local".to_string(),
            started_at: "2026-12-15T15:55:00Z".to_string(),
            duration_ms: 420,
            agents_total: 2,
            agents_succeeded: 2,
            agents_failed: 0,
            review_blocked_branches: vec![],
            conflicts_detected: 0,
            tokens_estimated: 1200,
        };
        let json = rec.to_compact_json().unwrap();
        assert!(json.contains("atlas-adr003-v1"));
        assert!(json.contains("app/gestalt/instance/local"));
    }
}
