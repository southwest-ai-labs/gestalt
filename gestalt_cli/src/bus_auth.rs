//! Shared Event Bus HTTP client helper with Bearer authentication.

use gestalt_router::bus_security::format_bearer_header;
use std::time::Duration;

/// Builds a `reqwest::Client` with the given timeout and an optional
/// `Authorization: Bearer <token>` default header (blank/whitespace tokens are omitted).
/// Falls back to `reqwest::Client::new()` if client construction fails.
pub fn build_bus_client(timeout: Duration, token: Option<&str>) -> reqwest::Client {
    let mut builder = reqwest::Client::builder().timeout(timeout);
    if let Some(header) = format_bearer_header(token) {
        if let Ok(value) = reqwest::header::HeaderValue::from_str(&header) {
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(reqwest::header::AUTHORIZATION, value);
            builder = builder.default_headers(headers);
        }
    }
    builder.build().unwrap_or_else(|_| reqwest::Client::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn capture_request(token: Option<&str>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = r#"{"status":"ok"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            req
        });

        let client = build_bus_client(Duration::from_secs(2), token);
        let resp = client
            .post(format!("http://{addr}/api/event"))
            .json(&serde_json::json!({"probe": true}))
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success());
        server.await.unwrap()
    }

    #[tokio::test]
    async fn attaches_trimmed_bearer_header_for_valid_token() {
        let raw = capture_request(Some("  shared-bus-token  ")).await;
        assert!(
            raw.to_ascii_lowercase()
                .contains("authorization: bearer shared-bus-token\r\n"),
            "expected trimmed Bearer header, got: {raw}"
        );
    }

    #[tokio::test]
    async fn omits_authorization_header_when_token_is_none() {
        let raw = capture_request(None).await;
        assert!(
            !raw.to_ascii_lowercase().contains("authorization:"),
            "unexpected Authorization header for None token: {raw}"
        );
    }

    #[tokio::test]
    async fn omits_authorization_header_when_token_is_empty_or_whitespace() {
        let raw_empty = capture_request(Some("")).await;
        assert!(
            !raw_empty.to_ascii_lowercase().contains("authorization:"),
            "unexpected Authorization header for empty token: {raw_empty}"
        );

        let raw_blank = capture_request(Some("   \t\n  ")).await;
        assert!(
            !raw_blank.to_ascii_lowercase().contains("authorization:"),
            "unexpected Authorization header for whitespace token: {raw_blank}"
        );
    }
}
