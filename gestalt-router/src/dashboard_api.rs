//! Observability Dashboard API payloads (`FEAT-GT-031`, `FEAT-GT-032`).
//!
//! Pure data/filter helpers for serving Bus Events, Thinking Insights, and Quota
//! telemetry from Gestalt's local HTTP Bus (`:8081`) without external runtime deps.

use crate::git_review::{
    effective_base_ref, effective_integration_branch, parse_run_report, parse_run_spec,
    preserved_agent_branches,
};
use crate::quota_tracker::{QuotaConfig, QuotaState};
use crate::run::ConflictInfo;
use crate::shadow_collector::NormalizedShadowEvent;
use crate::xavier_cognitive::{InsightApprovalQueue, InsightStatus, PendingInsight};
use gestalt_state::RunRecord;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EventsQuery {
    pub project: Option<String>,
    pub source: Option<String>,
    pub event_type: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DashboardEventsResponse {
    pub total_matched: usize,
    pub events: Vec<NormalizedShadowEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DashboardThinkingResponse {
    pub pending_count: usize,
    pub approved_count: usize,
    pub rejected_count: usize,
    pub insights: Vec<PendingInsight>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderQuotaRow {
    pub provider: String,
    pub tokens_used: u64,
    pub requests: u64,
    pub daily_token_limit: u64,
    pub usage_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DashboardQuotaResponse {
    pub window_date: String,
    pub fallback_provider: String,
    pub providers: Vec<ProviderQuotaRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DashboardRunSummary {
    pub run_id: String,
    pub short_id: String,
    pub task: String,
    pub status: String,
    pub base_ref: String,
    pub integration_branch: Option<String>,
    pub merged_commit_sha: Option<String>,
    pub pr_url: Option<String>,
    pub created_at: String,
    pub completed_at: Option<String>,
    pub duration_ms: Option<u64>,
    pub changed_files_count: usize,
    pub conflict_count: usize,
    pub conflicts: Vec<ConflictInfo>,
    pub preserved_branches: Vec<String>,
    pub agents_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DashboardRunsResponse {
    pub runs: Vec<DashboardRunSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: String,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiffHunk {
    pub header: String,
    pub old_start: u32,
    pub old_count: u32,
    pub new_start: u32,
    pub new_count: u32,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiffFileEntry {
    pub path: String,
    pub old_path: Option<String>,
    pub status: String,
    pub additions: usize,
    pub deletions: usize,
    pub is_binary: bool,
    pub truncated: bool,
    pub truncation_notice: Option<String>,
    pub hunks: Vec<DiffHunk>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DashboardRunDiffResponse {
    pub run_id: String,
    pub base_ref: String,
    pub integration_branch: Option<String>,
    pub merged_commit_sha: Option<String>,
    pub total_files: usize,
    pub total_additions: usize,
    pub total_deletions: usize,
    pub truncated: bool,
    pub truncation_notice: Option<String>,
    pub files: Vec<DiffFileEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CreatePrRequest {
    pub title: Option<String>,
    pub base_branch: Option<String>,
    #[serde(default)]
    pub draft: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CreatePrResponse {
    pub pr_url: String,
    pub head_branch: String,
    pub base_branch: String,
    pub title: String,
    pub draft: bool,
}

/// Maps a persisted `RunRecord` into a `DashboardRunSummary` for `GET /api/dashboard/runs`.
pub fn run_record_to_summary(run: &RunRecord) -> DashboardRunSummary {
    let report = parse_run_report(run);
    let spec = parse_run_spec(run);

    let short_id = run.run_id.chars().take(6).collect::<String>();
    let task = report
        .as_ref()
        .map(|r| r.task.clone())
        .or_else(|| spec.as_ref().map(|s| s.task.clone()))
        .unwrap_or_default();

    let mut changed_files: Vec<String> = report
        .as_ref()
        .map(|r| {
            r.agents
                .iter()
                .flat_map(|a| a.changed_files.iter().cloned())
                .collect()
        })
        .unwrap_or_default();
    changed_files.sort();
    changed_files.dedup();

    let conflicts = report
        .as_ref()
        .map(|r| r.conflicts.clone())
        .unwrap_or_default();
    let preserved_branches = preserved_agent_branches(run, report.as_ref());
    let duration_ms = report.as_ref().map(|r| r.duration_ms).or_else(|| {
        run.completed_at
            .map(|done| (done - run.created_at).num_milliseconds().max(0) as u64)
    });
    let agents_count = report
        .as_ref()
        .map(|r| r.agents.len())
        .or_else(|| spec.as_ref().map(|s| s.agents.len()))
        .unwrap_or(0);

    DashboardRunSummary {
        run_id: run.run_id.clone(),
        short_id,
        task,
        status: run.status.clone(),
        base_ref: effective_base_ref(run),
        integration_branch: effective_integration_branch(run),
        merged_commit_sha: run.merged_commit_sha.clone(),
        pr_url: run.pr_url.clone(),
        created_at: run.created_at.to_rfc3339(),
        completed_at: run.completed_at.map(|t| t.to_rfc3339()),
        duration_ms,
        changed_files_count: changed_files.len(),
        conflict_count: conflicts.len(),
        conflicts,
        preserved_branches,
        agents_count,
    }
}

/// Filters and slices shadow/bus events for `/api/dashboard/events` (`FEAT-GT-031`).
pub fn filter_dashboard_events(
    all_events: &[NormalizedShadowEvent],
    query: &EventsQuery,
) -> DashboardEventsResponse {
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let matched: Vec<NormalizedShadowEvent> = all_events
        .iter()
        .filter(|ev| {
            if let Some(proj) = &query.project {
                if !ev.project_id.eq_ignore_ascii_case(proj.trim()) {
                    return false;
                }
            }
            if let Some(src) = &query.source {
                if !ev.source.eq_ignore_ascii_case(src.trim()) {
                    return false;
                }
            }
            if let Some(et) = &query.event_type {
                if !ev.event_type.eq_ignore_ascii_case(et.trim()) {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect();

    let total_matched = matched.len();
    let events = matched.into_iter().rev().take(limit).collect();
    DashboardEventsResponse {
        total_matched,
        events,
    }
}

/// Summarizes `InsightApprovalQueue` for `/api/dashboard/thinking` (`FEAT-GT-032`).
pub fn build_thinking_dashboard(queue: &InsightApprovalQueue) -> DashboardThinkingResponse {
    let mut pending_count = 0;
    let mut approved_count = 0;
    let mut rejected_count = 0;

    for item in &queue.insights {
        match item.status {
            InsightStatus::Pending => pending_count += 1,
            InsightStatus::Approved => approved_count += 1,
            InsightStatus::Rejected => rejected_count += 1,
        }
    }

    DashboardThinkingResponse {
        pending_count,
        approved_count,
        rejected_count,
        insights: queue.insights.clone(),
    }
}

/// Summarizes provider quotas for `/api/dashboard/quota`.
pub fn build_quota_dashboard(state: &QuotaState, cfg: &QuotaConfig) -> DashboardQuotaResponse {
    let mut keys: Vec<&String> = cfg.budgets.keys().collect();
    keys.sort();

    let providers = keys
        .into_iter()
        .map(|k| {
            let budget = &cfg.budgets[k];
            let usage = state.usage.get(k);
            ProviderQuotaRow {
                provider: k.clone(),
                tokens_used: usage.map(|u| u.tokens_used).unwrap_or(0),
                requests: usage.map(|u| u.requests).unwrap_or(0),
                daily_token_limit: budget.daily_token_limit,
                usage_pct: state.usage_pct(k, cfg),
            }
        })
        .collect();

    DashboardQuotaResponse {
        window_date: state.window_date.clone(),
        fallback_provider: cfg.fallback_provider.clone(),
        providers,
    }
}

/// Maps a persisted bus timeline row (payload = serialized `BusEvent`) into the
/// dashboard event shape. Missing fields degrade to empty strings.
pub fn timeline_row_to_event(
    agent_id: Option<&str>,
    event_type: &str,
    project: Option<&str>,
    payload: &str,
    dedup_hash: Option<&str>,
) -> NormalizedShadowEvent {
    let v: serde_json::Value = serde_json::from_str(payload).unwrap_or_default();
    let s = |key: &str| {
        v.get(key)
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string()
    };
    let m = |key: &str| {
        v.get("metadata")
            .and_then(|md| md.get(key))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string()
    };
    let origin = m("origin_file");
    NormalizedShadowEvent {
        source: agent_id.map(str::to_string).unwrap_or_else(|| s("agent")),
        transport: m("transport"),
        kind: m("kind"),
        project_id: project.map(str::to_string).unwrap_or_else(|| s("project")),
        session_id: m("session_id"),
        event_type: event_type.to_string(),
        model: m("model"),
        status: s("state"),
        summary: s("summary"),
        origin_file: (!origin.is_empty()).then_some(origin),
        dedup_key: dedup_hash.unwrap_or("").to_string(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn maps_timeline_payload_to_dashboard_event() {
        let payload = r#"{"agent":"codex","summary":"ran tests","state":"Success","metadata":{"model":"gpt-5","origin_file":"/x.jsonl"}}"#;
        let ev = timeline_row_to_event(
            None,
            "tool_use",
            Some("app/g/instance/local"),
            payload,
            Some("h1"),
        );
        assert_eq!(ev.source, "codex");
        assert_eq!(ev.summary, "ran tests");
        assert_eq!(ev.model, "gpt-5");
        assert_eq!(ev.origin_file.as_deref(), Some("/x.jsonl"));
        assert_eq!(ev.project_id, "app/g/instance/local");
        let junk = timeline_row_to_event(Some("a"), "t", None, "not json", None);
        assert_eq!(junk.summary, "");
    }

    use super::*;
    use crate::shadow_collector::stable_dedup_key;

    #[test]
    fn filters_events_by_project_and_source() {
        let e1 = NormalizedShadowEvent {
            source: "claude_code".to_string(),
            transport: "log_tail".to_string(),
            kind: "execution".to_string(),
            project_id: "gestalt".to_string(),
            session_id: "s1".to_string(),
            event_type: "run_finished".to_string(),
            model: "claude".to_string(),
            status: "ok".to_string(),
            summary: "tests passed".to_string(),
            origin_file: None,
            dedup_key: stable_dedup_key("t", &["1"]),
        };
        let e2 = NormalizedShadowEvent {
            source: "codex".to_string(),
            project_id: "xavier".to_string(),
            dedup_key: stable_dedup_key("t", &["2"]),
            ..e1.clone()
        };

        let res = filter_dashboard_events(
            &[e1, e2],
            &EventsQuery {
                project: Some("gestalt".to_string()),
                source: Some("claude_code".to_string()),
                event_type: None,
                limit: Some(10),
            },
        );
        assert_eq!(res.total_matched, 1);
        assert_eq!(res.events[0].source, "claude_code");
    }

    #[test]
    fn summarizes_thinking_counts() {
        let mut q = InsightApprovalQueue::default();
        let id = q.enqueue("gestalt", "pattern", "Use CLI over MCP");
        let _ = q.enqueue("gestalt", "blocker", "Check WSL lock");
        q.set_status(&id, InsightStatus::Approved, None).unwrap();

        let dash = build_thinking_dashboard(&q);
        assert_eq!(dash.approved_count, 1);
        assert_eq!(dash.pending_count, 1);
        assert_eq!(dash.rejected_count, 0);
    }
}
