//! ACP (Agent Client Protocol) Passive Tap.
//!
//! Observes newline-delimited JSON-RPC 2.0 streams between editors/clients and
//! ACP-compatible coding agents (Claude Code, OpenCode, Codex, Antigravity, etc.)
//! WITHOUT modifying or delaying the protocol stream. Extracted lifecycle & tool
//! events are normalized into `NormalizedShadowEvent` for Gestalt's Event Bus.

use crate::shadow_collector::{stable_dedup_key, NormalizedShadowEvent};
use serde_json::Value;

/// Inspects a single ACP JSON-RPC 2.0 frame line and extracts a shadow event if relevant.
/// Always read-only: returns `None` for heartbeats, pings, or irrelevant notifications.
pub fn inspect_acp_frame(
    agent_name: &str,
    project_id: &str,
    frame_line: &str,
) -> Option<NormalizedShadowEvent> {
    let trimmed = frame_line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let method = val.get("method").and_then(|m| m.as_str())?;

    let event_type = match method {
        "session/new" | "initialize" => "run_started",
        "session/prompt" => "prompt_dispatched",
        "session/update" => "agent_progress",
        "session/cancel" => "run_cancelled",
        "fs/write_text_file" | "fs/read_text_file" | "terminal/create" | "terminal/output" => {
            "tool_executed"
        },
        _ => return None,
    };

    let params = val.get("params").unwrap_or(&Value::Null);
    let session_id = params
        .get("sessionId")
        .or_else(|| params.get("session_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("acp-session")
        .to_string();

    let summary = build_acp_summary(method, params);
    if !crate::perf_tuning::SignalFilterConfig::default().should_keep(event_type, &summary) {
        return None;
    }
    let rpc_id = val
        .get("id")
        .map(|v| v.to_string())
        .unwrap_or_else(|| "notif".to_string());

    let dedup_key = stable_dedup_key(
        "acp",
        &[
            agent_name,
            project_id,
            &session_id,
            method,
            &rpc_id,
            &summary,
        ],
    );

    Some(NormalizedShadowEvent {
        source: agent_name.to_string(),
        transport: "acp_tap".to_string(),
        kind: "execution".to_string(),
        project_id: project_id.to_string(),
        session_id,
        event_type: event_type.to_string(),
        model: "acp-managed".to_string(),
        status: "observed".to_string(),
        summary,
        origin_file: None,
        dedup_key,
    })
}

fn build_acp_summary(method: &str, params: &Value) -> String {
    if let Some(path) = params.get("path").and_then(|v| v.as_str()) {
        return format!("{method}: {path}").chars().take(240).collect();
    }
    if let Some(cmd) = params.get("command").and_then(|v| v.as_str()) {
        return format!("{method}: {cmd}").chars().take(240).collect();
    }
    if let Some(kind) = params
        .pointer("/update/sessionUpdate")
        .and_then(|v| v.as_str())
    {
        return format!("{method}: {kind}").chars().take(240).collect();
    }
    method.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_acp_write_and_session_events() {
        let frame = r#"{"jsonrpc":"2.0","id":7,"method":"fs/write_text_file","params":{"sessionId":"acp-1","path":"src/main.rs"}}"#;
        let ev = inspect_acp_frame("opencode", "gestalt", frame).expect("should capture write");
        assert_eq!(ev.transport, "acp_tap");
        assert_eq!(ev.event_type, "tool_executed");
        assert_eq!(ev.session_id, "acp-1");
        assert_eq!(ev.summary, "fs/write_text_file: src/main.rs");
    }

    #[test]
    fn ignores_non_relevant_acp_frames() {
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"$/ping","params":{}}"#;
        assert!(inspect_acp_frame("claude_code", "gestalt", ping).is_none());
    }
}
