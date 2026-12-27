//! F04 Xavier cognitive-loop CLI surfaces (Zero-MCP):
//! - `gestalt decide` (`FEAT-GT-026`): structured `kind=decision` memory → Event Bus
//!   (and optionally `xavier add --kind decision`).
//! - `gestalt insights list|approve|reject` (`FEAT-GT-028`): local approval queue
//!   in `.gestalt/pending-insights.json`; approval promotes the insight to the bus.

use gestalt_router::event_bus::BusEvent;
use gestalt_router::xavier_cognitive::{
    output_with_timeout, CognitiveConfig, DecisionMemory, InsightApprovalQueue, InsightStatus,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub fn insights_path(repo_root: &Path) -> PathBuf {
    repo_root.join(".gestalt").join("pending-insights.json")
}

fn project_id() -> String {
    gestalt_router::project_scope::current_project_label()
}

/// Outcome of posting an event to the Gestalt Event Bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusPostOutcome {
    Ok,
    Unauthorized(u16),
    HttpError(u16),
    Unreachable,
}

fn bus_auth_token() -> Option<String> {
    ["GESTALT_BUS_TOKEN", "GESTALT_API_TOKEN"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|t| t.trim().to_string())
        .find(|t| !t.is_empty())
}

/// Posts one event to the bus using an optional bearer token; fail-open with structured status.
pub async fn post_bus_with_token(
    bus_url: &str,
    ev: &BusEvent,
    token: Option<&str>,
) -> BusPostOutcome {
    let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(2));
    if let Some(tok) = token.map(str::trim).filter(|t| !t.is_empty()) {
        if let Ok(value) = reqwest::header::HeaderValue::from_str(&format!("Bearer {tok}")) {
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(reqwest::header::AUTHORIZATION, value);
            builder = builder.default_headers(headers);
        }
    }
    let client = builder.build().unwrap_or_else(|_| reqwest::Client::new());
    let url = format!("{}/api/event", bus_url.trim_end_matches('/'));
    match client.post(url).json(ev).send().await {
        Ok(r) if r.status().is_success() => BusPostOutcome::Ok,
        Ok(r)
            if r.status() == reqwest::StatusCode::UNAUTHORIZED
                || r.status() == reqwest::StatusCode::FORBIDDEN =>
        {
            BusPostOutcome::Unauthorized(r.status().as_u16())
        },
        Ok(r) => BusPostOutcome::HttpError(r.status().as_u16()),
        Err(_) => BusPostOutcome::Unreachable,
    }
}

/// Posts one event to the bus; fail-open, returns structured outcome.
async fn post_bus(bus_url: &str, ev: &BusEvent) -> BusPostOutcome {
    post_bus_with_token(bus_url, ev, bus_auth_token().as_deref()).await
}

fn format_bus_outcome(outcome: &BusPostOutcome, local_suffix: &str) -> String {
    match outcome {
        BusPostOutcome::Ok => "ok".to_string(),
        BusPostOutcome::Unauthorized(code) => format!(
            "authentication failed (HTTP {code}; set GESTALT_BUS_TOKEN or GESTALT_API_TOKEN to match the bus server; {local_suffix})"
        ),
        BusPostOutcome::HttpError(code) => format!("HTTP error {code} ({local_suffix})"),
        BusPostOutcome::Unreachable => format!("unreachable ({local_suffix})"),
    }
}

fn build_xavier_add_decision_command(xavier_cli: &str, text: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new(xavier_cli.trim());
    cmd.arg("add").arg("--kind").arg("decision").arg(text);
    cmd
}

fn format_xavier_add_result(res: Result<std::process::Output, String>) -> String {
    match res {
        Ok(o) if o.status.success() => "xavier add: ok".to_string(),
        Ok(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr).trim().to_string();
            if stderr.is_empty() {
                format!("xavier add: exit {} (fail-open)", o.status)
            } else {
                format!("xavier add: exit {} — {} (fail-open)", o.status, stderr)
            }
        },
        Err(e) => format!("xavier add: {e} (fail-open)"),
    }
}

pub async fn decide(
    repo_root: &Path,
    title: &str,
    decision: &str,
    rationale: &str,
    run_id: Option<String>,
    bus_url: &str,
    remember: bool,
) -> anyhow::Result<()> {
    let mem = DecisionMemory::new(&project_id(), title, decision, rationale, run_id.clone());
    let mut ev = BusEvent::new(
        "gestalt",
        "decision",
        format!("{}: {}", mem.title, mem.decision),
    )
    .with_project(mem.project_id.clone())
    .with_metadata(serde_json::to_value(&mem)?);
    if let Some(r) = run_id {
        ev = ev.with_run_id(r);
    }
    let outcome = post_bus(bus_url, &ev).await;
    println!(
        "decision {} → bus {}",
        mem.dedup_key,
        format_bus_outcome(&outcome, "not stored")
    );

    if remember {
        let cfg = CognitiveConfig::load_from_repo(repo_root).map_err(anyhow::Error::msg)?;
        let text = format!(
            "{}\nDecision: {}\nRationale: {}",
            mem.title, mem.decision, mem.rationale
        );
        let cmd = build_xavier_add_decision_command(&cfg.xavier_cli, &text);
        let res =
            tokio::task::spawn_blocking(move || output_with_timeout(cmd, Duration::from_secs(10)))
                .await?;
        println!("{}", format_xavier_add_result(res));
    }
    Ok(())
}

pub fn insights_list(repo_root: &Path, json: bool, all: bool) -> anyhow::Result<()> {
    let q = InsightApprovalQueue::load_or_default(&insights_path(repo_root))
        .map_err(anyhow::Error::msg)?;
    let items: Vec<_> = if all {
        q.insights.iter().collect()
    } else {
        q.pending()
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&items)?);
        return Ok(());
    }
    if items.is_empty() {
        println!("no {}insights", if all { "" } else { "pending " });
    }
    for i in items {
        let preview: String = i.content.chars().take(100).collect();
        println!("{}  {:?}  [{}] {}", i.id, i.status, i.category, preview);
    }
    Ok(())
}

/// Approves or rejects an insight. Approval promotes it to the bus (fail-open).
pub async fn insights_set(
    repo_root: &Path,
    id: &str,
    approve: bool,
    note: Option<String>,
    bus_url: &str,
) -> anyhow::Result<()> {
    let path = insights_path(repo_root);
    let mut q = InsightApprovalQueue::load_or_default(&path).map_err(anyhow::Error::msg)?;
    let status = if approve {
        InsightStatus::Approved
    } else {
        InsightStatus::Rejected
    };
    let item = q
        .set_status(id, status, note)
        .map_err(anyhow::Error::msg)?
        .clone();
    q.save(&path).map_err(anyhow::Error::msg)?;
    println!("{} → {:?}", item.id, item.status);

    if approve {
        let ev = BusEvent::new("gestalt", "insight_approved", item.content.clone())
            .with_project(item.project_id.clone())
            .with_metadata(serde_json::to_value(&item)?);
        let outcome = post_bus(bus_url, &ev).await;
        println!(
            "promoted to bus: {}",
            format_bus_outcome(&outcome, "kept approved locally")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        http::{HeaderMap, StatusCode},
        routing::post,
        Router,
    };

    #[tokio::test]
    async fn reject_persists_status_without_bus() {
        let dir = std::env::temp_dir().join(format!("gestalt_insights_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut q = InsightApprovalQueue::default();
        let id = q.enqueue("p", "pattern", "x");
        q.save(&insights_path(&dir)).unwrap();

        insights_set(&dir, &id, false, Some("nope".into()), "http://127.0.0.1:9")
            .await
            .unwrap();
        let q = InsightApprovalQueue::load_or_default(&insights_path(&dir)).unwrap();
        assert_eq!(q.insights[0].status, InsightStatus::Rejected);
        assert!(
            insights_set(&dir, "missing", true, None, "http://127.0.0.1:9")
                .await
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn post_bus_classifies_auth_success_http_error_and_unreachable() {
        let expected_token = "super-secret-bus-token-for-test";
        let app = Router::new()
            .route(
                "/api/event",
                post(move |headers: HeaderMap| async move {
                    let auth = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok());
                    if auth == Some(&format!("Bearer {expected_token}")) {
                        StatusCode::OK
                    } else {
                        StatusCode::UNAUTHORIZED
                    }
                }),
            )
            .route(
                "/fail/api/event",
                post(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let ev = BusEvent::new("gestalt", "decision", "test decision");
        let base_url = format!("http://{addr}");

        // Missing token -> Unauthorized(401)
        let missing = post_bus_with_token(&base_url, &ev, None).await;
        assert_eq!(missing, BusPostOutcome::Unauthorized(401));
        let msg = format_bus_outcome(&missing, "not stored");
        assert!(msg.contains("authentication failed"));
        assert!(msg.contains("GESTALT_BUS_TOKEN"));
        assert!(!msg.contains(expected_token));

        // Wrong token -> Unauthorized(401)
        let wrong = post_bus_with_token(&base_url, &ev, Some("wrong-token")).await;
        assert_eq!(wrong, BusPostOutcome::Unauthorized(401));

        // Valid token -> Ok
        let ok = post_bus_with_token(&base_url, &ev, Some(expected_token)).await;
        assert_eq!(ok, BusPostOutcome::Ok);

        // Non-auth HTTP error -> HttpError(500)
        let err = post_bus_with_token(&format!("{base_url}/fail"), &ev, None).await;
        assert_eq!(err, BusPostOutcome::HttpError(500));

        // Unreachable port -> Unreachable
        let unreachable = post_bus_with_token("http://127.0.0.1:9", &ev, None).await;
        assert_eq!(unreachable, BusPostOutcome::Unreachable);
    }

    #[test]
    fn xavier_add_decision_command_uses_add_subcommand() {
        let cmd = build_xavier_add_decision_command("xavier", "Title\nDecision: D\nRationale: R");
        assert_eq!(cmd.get_program(), "xavier");
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "add",
                "--kind",
                "decision",
                "Title\nDecision: D\nRationale: R"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn xavier_add_result_reports_success_and_surfaces_stderr_on_failure() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("gestalt_xavier_add_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let ok_script = dir.join("mock-xavier-ok");
        std::fs::write(
            &ok_script,
            "#!/bin/sh\nif [ \"$1\" = \"add\" ] && [ \"$2\" = \"--kind\" ] && [ \"$3\" = \"decision\" ]; then exit 0; else echo 'bad args' >&2; exit 2; fi\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&ok_script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&ok_script, perms).unwrap();

        let cmd = build_xavier_add_decision_command(ok_script.to_str().unwrap(), "Use Event Bus");
        let out = output_with_timeout(cmd, Duration::from_secs(5));
        assert_eq!(format_xavier_add_result(out), "xavier add: ok");

        let fail_script = dir.join("mock-xavier-fail");
        std::fs::write(
            &fail_script,
            "#!/bin/sh\necho 'AUTH_FAILED: token rejected' >&2\nexit 1\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&fail_script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fail_script, perms).unwrap();

        let cmd = build_xavier_add_decision_command(fail_script.to_str().unwrap(), "Use Event Bus");
        let out = output_with_timeout(cmd, Duration::from_secs(5));
        let msg = format_xavier_add_result(out);
        assert!(msg.contains("xavier add: exit"), "unexpected msg: {msg}");
        assert!(
            msg.contains("AUTH_FAILED: token rejected"),
            "stderr not surfaced: {msg}"
        );
        assert!(msg.contains("fail-open"), "unexpected msg: {msg}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
