#[path = "../src/commands/bus_subscribe.rs"]
mod bus_subscribe;

use bus_subscribe::{build_ws_request, format_event, format_event_json, matches_filter, BusEvent};
use futures_util::{SinkExt, StreamExt};
use std::sync::{Arc, Mutex};
use tokio_tungstenite::{
    accept_hdr_async, connect_async,
    tungstenite::{
        handshake::server::{Request as ServerRequest, Response as ServerResponse},
        http::header::AUTHORIZATION,
        protocol::Message,
    },
};

#[test]
fn test_matches_filter() {
    let event1 = BusEvent {
        agent: "test_agent".to_string(),
        event_type: "run_started".to_string(),
        summary: "Run started".to_string(),
        project: None,
        run_id: None,
        ts: None,
    };

    let event2 = BusEvent {
        agent: "other_agent".to_string(),
        event_type: "run_finished".to_string(),
        summary: "Run finished".to_string(),
        project: None,
        run_id: None,
        ts: None,
    };

    // No filters
    assert!(matches_filter(&event1, None, None));
    assert!(matches_filter(&event2, None, None));

    // Agent filter
    assert!(matches_filter(&event1, Some("test_agent"), None));
    assert!(!matches_filter(&event2, Some("test_agent"), None));

    // Type filter
    assert!(matches_filter(&event1, None, Some("run_started")));
    assert!(!matches_filter(&event1, None, Some("run_finished")));
    assert!(matches_filter(&event2, None, Some("run_finished")));

    // Both filters
    assert!(matches_filter(
        &event1,
        Some("test_agent"),
        Some("run_started")
    ));
    assert!(!matches_filter(
        &event1,
        Some("test_agent"),
        Some("run_finished")
    ));
}

#[test]
fn test_format_event() {
    let event = BusEvent {
        agent: "agent1".to_string(),
        event_type: "event_t".to_string(),
        summary: "Test summary".to_string(),
        project: None,
        run_id: None,
        ts: Some("2024-01-01T00:00:00Z".to_string()),
    };

    let formatted = format_event(&event);

    // Test that the correct substrings are present in the formatted string.
    assert!(formatted.contains("2024-01-01T00:00:00Z"));
    assert!(formatted.contains("agent1"));
    assert!(formatted.contains("event_t"));
    assert!(formatted.contains("Test summary"));
}

#[test]
fn test_format_event_json_emits_single_line_json() {
    let event = BusEvent {
        agent: "agent1".to_string(),
        event_type: "run_started".to_string(),
        summary: "Line 1\nLine 2".to_string(),
        project: Some("gestalt".to_string()),
        run_id: Some("run-123".to_string()),
        ts: Some("2026-01-01T00:00:00Z".to_string()),
    };

    let line = format_event_json(&event).expect("json formatting should succeed");
    assert!(!line.contains('\n'), "JSON output must be a single line");
    let parsed: BusEvent = serde_json::from_str(&line).expect("must be valid BusEvent JSON");
    assert_eq!(parsed.agent, "agent1");
    assert_eq!(parsed.event_type, "run_started");
    assert_eq!(parsed.summary, "Line 1\nLine 2");
    assert_eq!(parsed.project.as_deref(), Some("gestalt"));
    assert_eq!(parsed.run_id.as_deref(), Some("run-123"));
}

#[test]
fn test_build_ws_request_attaches_bearer_token() {
    let req_with = build_ws_request("ws://127.0.0.1:8081/ws", Some("secret-token"))
        .expect("request with token should build");
    assert_eq!(
        req_with
            .headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
        Some("Bearer secret-token")
    );

    let req_without =
        build_ws_request("ws://127.0.0.1:8081/ws", None).expect("request without token");
    assert!(req_without.headers().get(AUTHORIZATION).is_none());

    let req_blank =
        build_ws_request("ws://127.0.0.1:8081/ws", Some("   ")).expect("request with blank token");
    assert!(req_blank.headers().get(AUTHORIZATION).is_none());
}

#[tokio::test]
#[allow(clippy::result_large_err)]
async fn test_ws_handshake_sends_bearer_header() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_auth: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let seen_auth_server = seen_auth.clone();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = accept_hdr_async(stream, move |req: &ServerRequest, resp: ServerResponse| {
            let hdr = req
                .headers()
                .get(AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            *seen_auth_server.lock().unwrap() = hdr;
            Ok(resp)
        })
        .await
        .unwrap();
        let (mut write, _) = ws.split();
        let ev = BusEvent {
            agent: "codex".to_string(),
            event_type: "checkpoint".to_string(),
            summary: "ok".to_string(),
            project: None,
            run_id: None,
            ts: None,
        };
        write
            .send(Message::Text(serde_json::to_string(&ev).unwrap().into()))
            .await
            .unwrap();
        let _ = write.send(Message::Close(None)).await;
    });

    let ws_url = format!("ws://{addr}/ws");
    let req = build_ws_request(&ws_url, Some("ws-test-token")).unwrap();
    let (mut client_ws, _) = connect_async(req).await.unwrap();
    let msg = client_ws.next().await.unwrap().unwrap();
    if let Message::Text(text) = msg {
        let parsed: BusEvent = serde_json::from_str(&text).unwrap();
        let json_line = format_event_json(&parsed).unwrap();
        assert!(json_line.contains("\"agent\":\"codex\""));
    } else {
        panic!("expected text frame");
    }

    server.await.unwrap();
    assert_eq!(
        seen_auth.lock().unwrap().as_deref(),
        Some("Bearer ws-test-token")
    );
}
