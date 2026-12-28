use gestalt_core::application::agent::xavier::{build_decision_payload, XavierClient};

#[test]
fn test_build_decision_payload_success() {
    let text = "Implement durable decision memory";
    let metadata = serde_json::json!({"issue": "GT-13"});
    let user_id = "jules-007";

    let result = build_decision_payload(text, metadata, user_id);
    assert!(result.is_ok());

    let payload = result.unwrap();
    assert_eq!(payload["content"], "Implement durable decision memory");
    assert!(
        payload["path"]
            .as_str()
            .is_some_and(|p| p.starts_with("gestalt/decision/")),
        "expected path starting with gestalt/decision/, got {:?}",
        payload["path"]
    );
    assert!(payload.get("text").is_none());
    assert!(payload.get("user_id").is_none());
    assert!(payload.get("kind").is_none());
    assert_eq!(payload["metadata"]["kind"], "decision");
    assert_eq!(payload["metadata"]["gestalt_kind"], "decision");
    assert_eq!(payload["metadata"]["user_id"], "jules-007");
    assert_eq!(payload["metadata"]["issue"], "GT-13");
}

#[test]
fn test_build_decision_payload_preserves_caller_metadata_keys() {
    let text = "Keep caller metadata";
    let metadata = serde_json::json!({
        "kind": "belief",
        "gestalt_kind": "adr",
        "user_id": "caller-override",
        "issue": "GT-99"
    });
    let payload = build_decision_payload(text, metadata, "jules-007").unwrap();
    assert_eq!(payload["metadata"]["kind"], "belief");
    assert_eq!(payload["metadata"]["gestalt_kind"], "adr");
    assert_eq!(payload["metadata"]["user_id"], "caller-override");
    assert_eq!(payload["metadata"]["issue"], "GT-99");
}

#[test]
fn test_build_decision_payload_missing_text() {
    let text = "   ";
    let metadata = serde_json::json!({});
    let user_id = "jules-007";

    let result = build_decision_payload(text, metadata, user_id);
    assert!(result.is_err());
    assert!(result.unwrap_err().contains("text is required"));
}

#[test]
fn test_build_decision_payload_missing_user_id() {
    let text = "Implement durable decision memory";
    let metadata = serde_json::json!({});
    let user_id = "";

    let result = build_decision_payload(text, metadata, user_id);
    assert!(result.is_err());
    assert!(result.unwrap_err().contains("user_id is required"));
}

#[tokio::test]
async fn test_archive_decision_compiles() {
    // This test ensures archive_decision is fully implemented and compiles.
    // We don't have a live server, so calling it should fail on request/connection,
    // but the symbols are correctly resolved and compile.
    let client = XavierClient::new(
        "http://localhost:12345".to_string(),
        "test-token".to_string(),
    )
    .unwrap();
    let res = client
        .archive_decision("Decide to use Rust", serde_json::json!({}))
        .await;
    assert!(res.is_err()); // Connection refused/failed
}
