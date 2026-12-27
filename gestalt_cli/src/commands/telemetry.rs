//! F05 CLI surfaces:
//! - `gestalt run --telemetry-json [--telemetry-out <path>]` (ATLAS ADR-003, PR #646)
//! - `gestalt bus events --project <app> [--instance <inst>]` (`FEAT-GT-019`)

use gestalt_router::project_scope::{current_project_label, label_matches, ProjectScope};
use gestalt_router::run::RunReport;
use gestalt_router::run_state::AgentState;
use gestalt_router::telemetry_contract::{TelemetryRunRecord, TELEMETRY_SCHEMA_VERSION};
use gestalt_router::xavier_cognitive::estimate_tokens;
use std::path::{Path, PathBuf};

/// Builds the compact telemetry record for a finished run.
pub fn record_from_report(
    report: &RunReport,
    started_at: chrono::DateTime<chrono::Utc>,
) -> TelemetryRunRecord {
    let succeeded = report
        .agents
        .iter()
        .filter(|a| matches!(a.state, AgentState::Success | AgentState::NoChanges))
        .count();
    // Namespace form when GESTALT_PROJECT is a plain name; keep it if already namespaced.
    let label = current_project_label();
    let project_namespace = ProjectScope::parse_namespace(&label)
        .map(|s| s.namespace())
        .or_else(|_| ProjectScope::new(&label, "local").map(|s| s.namespace()))
        .unwrap_or(label);
    TelemetryRunRecord {
        schema_version: TELEMETRY_SCHEMA_VERSION.to_string(),
        run_id: report.run_id.to_string(),
        project_namespace,
        started_at: started_at.to_rfc3339(),
        duration_ms: report.duration_ms,
        agents_total: report.agents.len(),
        agents_succeeded: succeeded,
        agents_failed: report.agents.len() - succeeded,
        review_blocked_branches: report.review_blocked_branches.clone(),
        conflicts_detected: report.conflicts.len(),
        tokens_estimated: report
            .agents
            .iter()
            .map(|a| estimate_tokens(a.output.as_deref().unwrap_or("")))
            .sum(),
    }
}

/// Prints the record to stdout, or writes it (plus newline) to `out`.
pub fn emit(rec: &TelemetryRunRecord, out: Option<&Path>) -> anyhow::Result<()> {
    let json = rec.to_compact_json().map_err(anyhow::Error::msg)?;
    match out {
        Some(path) => {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, format!("{json}\n"))?;
        },
        None => println!("{json}"),
    }
    Ok(())
}

fn default_db_path() -> PathBuf {
    home::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".gestalt")
        .join("state.db")
}

/// Lists recent bus events filtered by project scope (client-side, so both
/// namespaced and legacy project labels are honoured).
pub fn bus_events(
    db: Option<&str>,
    app: Option<&str>,
    instance: Option<&str>,
    agent: Option<&str>,
    event_type: Option<&str>,
    limit: usize,
    json: bool,
) -> anyhow::Result<()> {
    let path = db.map(PathBuf::from).unwrap_or_else(default_db_path);
    let db = gestalt_state::StateDb::open(&path)?;
    // Over-fetch so scope filtering still yields up to `limit` rows.
    let fetch = if app.is_some() || instance.is_some() {
        (limit * 10).min(5_000)
    } else {
        limit
    };
    let rows: Vec<_> = db
        .query_timeline(agent, event_type, None, None, fetch as i64)?
        .into_iter()
        .filter(|e| label_matches(e.project.as_deref(), app, instance))
        .take(limit)
        .collect();
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    let mut buf = String::new();
    for e in &rows {
        use std::fmt::Write;
        let _ = writeln!(
            buf,
            "{:>6} {} {:<12} {:<18} {}",
            e.seq.unwrap_or_default(),
            e.created_at.format("%Y-%m-%d %H:%M:%S"),
            e.agent_id.as_deref().unwrap_or("-"),
            e.event_type,
            e.project.as_deref().unwrap_or("-"),
        );
    }
    let _ = std::fmt::Write::write_fmt(&mut buf, format_args!("{} event(s)", rows.len()));
    println!(
        "{}",
        gestalt_router::perf_tuning::compact_cli_output(&buf, 8_000)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_record_counts_and_writes_file() {
        let report = RunReport {
            run_id: uuid::Uuid::nil(),
            task: "t".into(),
            agents: vec![],
            duration_ms: 7,
            merged_branches: vec![],
            conflicts: vec![],
            events_path: String::new(),
            success: true,
            review_blocked_branches: vec!["gestalt/x/a".into()],
            preserved_worktree_path: None,
        };
        let rec = record_from_report(&report, chrono::Utc::now());
        assert_eq!(rec.schema_version, TELEMETRY_SCHEMA_VERSION);
        assert!(rec.project_namespace.starts_with("app/"));
        assert_eq!(rec.review_blocked_branches.len(), 1);

        let out = std::env::temp_dir().join(format!("gestalt_tel_{}.json", std::process::id()));
        emit(&rec, Some(&out)).unwrap();
        let back: TelemetryRunRecord =
            serde_json::from_str(std::fs::read_to_string(&out).unwrap().trim()).unwrap();
        assert_eq!(back, rec);
        let _ = std::fs::remove_file(out);
    }
}
