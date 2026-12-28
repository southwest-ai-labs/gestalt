//! Xavier HTTP Client
//!
//! Lightweight client for Xavier v0.12.0 Memory API.

use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct XavierClient {
    pub endpoint: String,
    pub token: String,
    client: Client,
}

#[derive(Debug, Serialize)]
pub struct SearchRequest {
    pub query: String,
    pub limit: usize,
    pub mode: String,
}

#[derive(Debug, Deserialize)]
pub struct SearchResponse {
    #[serde(default)]
    pub count: usize,
    pub results: Vec<MemoryResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryResult {
    pub id: String,
    /// Path in Xavier (may be absent in some response shapes).
    #[serde(default)]
    pub path: String,
    /// Full memory content — Xavier v1 API calls it `memory`.
    #[serde(default, alias = "memory")]
    pub content: String,
    /// Search snippet (may be absent).
    #[serde(default)]
    pub snippet: String,
    /// Relevance score (may be absent).
    #[serde(default)]
    pub score: f64,
    /// Extra metadata carried by the result.
    #[serde(default)]
    pub metadata: serde_json::Value,
}

impl MemoryResult {
    /// Best available text: `content` when present (v0.12 add-side shape),
    /// otherwise the `snippet` returned by v1 search.
    pub fn text(&self) -> String {
        if !self.content.trim().is_empty() {
            self.content.clone()
        } else {
            self.snippet.clone()
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AddMemoryRequest {
    pub content: String,
    pub path: String,
    pub kind: String,
    pub metadata: serde_json::Value,
}

#[derive(Debug, Deserialize)]
pub struct AddMemoryResponse {
    pub id: String,
    #[serde(default)]
    pub status: String,
}

/// Memory record nested under `GET /v1/memories/{id}` (Xavier 0.2.30 shape).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XavierMemoryRecord {
    #[serde(default)]
    pub id: String,
    /// Exact stored memory content.
    #[serde(default, alias = "content")]
    pub memory: String,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub metadata: serde_json::Value,
    #[serde(default)]
    pub embedding_status: String,
}

/// The `memory` field of a `GET /v1/memories/{id}` response.
///
/// Xavier 0.2.30 nests the record as `{ "memory": { "memory": "<content>" } }`.
/// A plain content string (`{ "memory": "<content>" }`) is also accepted so
/// simpler mocks and future API revisions keep working.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum XavierMemory {
    Record(XavierMemoryRecord),
    Content(String),
}

impl XavierMemory {
    /// Exact stored memory content.
    pub fn content(&self) -> &str {
        match self {
            Self::Record(record) => &record.memory,
            Self::Content(content) => content,
        }
    }

    /// Remote memory id, when the nested record includes a non-empty one.
    pub fn id(&self) -> Option<&str> {
        match self {
            Self::Record(record) if !record.id.is_empty() => Some(&record.id),
            _ => None,
        }
    }
}

/// Response from `GET /v1/memories/{id}`: `{ "memory": ..., "status": "ok" }`.
///
/// Unknown extra fields are ignored by serde.
#[derive(Debug, Clone, Deserialize)]
pub struct XavierMemoryResponse {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub memory: Option<XavierMemory>,
}

impl XavierMemoryResponse {
    /// Exact stored memory content, when present.
    pub fn content(&self) -> Option<&str> {
        self.memory.as_ref().map(|memory| memory.content())
    }

    /// Remote memory id, when the response nests one.
    pub fn id(&self) -> Option<&str> {
        self.memory.as_ref().and_then(|memory| memory.id())
    }
}

#[derive(Debug, Deserialize)]
pub struct StatsResponse {
    #[serde(default)]
    pub total_pages: usize,
    #[serde(default)]
    pub total_memories: usize,
    #[serde(default)]
    pub storage_bytes: usize,
    #[serde(default)]
    pub version: String,
}

/// True when an HTTP status represents an authentication or authorization failure (401/403).
pub fn is_auth_status(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN
}

/// Classify a non-2xx HTTP response into a clear, token-free error string.
///
/// Auth failures (401/403) are labeled `AUTH_FAILED` and kept distinct from 5xx server errors.
pub fn classify_http_error(op: &str, status: reqwest::StatusCode, body: &str) -> String {
    if is_auth_status(status) {
        return format!("Xavier {op} auth failed (AUTH_FAILED, HTTP {status}): token rejected");
    }
    let snippet: String = body.trim().chars().take(200).collect();
    if status.is_server_error() {
        if snippet.is_empty() {
            format!("Xavier {op} server error (HTTP {status})")
        } else {
            format!("Xavier {op} server error (HTTP {status}): {snippet}")
        }
    } else if snippet.is_empty() {
        format!("Xavier {op} failed (HTTP {status})")
    } else {
        format!("Xavier {op} failed (HTTP {status}): {snippet}")
    }
}

/// Resolve the Xavier base URL using Xavier's canonical precedence:
/// 1. `XAVIER_URL`
/// 2. `XAVIER_HOST` + `XAVIER_PORT` (defaults: `127.0.0.1` and `8006`)
/// 3. Default `http://127.0.0.1:8006`
pub fn resolve_xavier_url_from<F>(get_env: F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(url) = get_env("XAVIER_URL") {
        let trimmed = url.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }

    let host_env = get_env("XAVIER_HOST")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let port_env = get_env("XAVIER_PORT")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());

    if host_env.is_some() || port_env.is_some() {
        let host = host_env.unwrap_or_else(|| "127.0.0.1".to_string());
        let port = port_env.and_then(|v| v.parse::<u16>().ok()).unwrap_or(8006);
        let host_trimmed = host.trim_end_matches('/');
        if host_trimmed.starts_with("http://") || host_trimmed.starts_with("https://") {
            return format!("{host_trimmed}:{port}");
        }
        return format!("http://{host_trimmed}:{port}");
    }

    "http://127.0.0.1:8006".to_string()
}

#[derive(Debug, Deserialize)]
pub struct HealthResponse {
    pub status: String,
}

impl XavierClient {
    /// Create new Xavier client
    pub fn new(endpoint: String, token: String) -> Result<Self, String> {
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| format!("Failed to create HTTP client: {}", e))?;

        Ok(Self {
            endpoint,
            token,
            client,
        })
    }

    /// Resolve the Xavier server endpoint from process environment variables.
    pub fn resolve_endpoint_from_env() -> String {
        resolve_xavier_url_from(|k| std::env::var(k).ok())
    }

    /// Create from environment variables
    pub fn from_env() -> Self {
        Self::new(
            Self::resolve_endpoint_from_env(),
            std::env::var("XAVIER_TOKEN").unwrap_or_default(),
        )
        .expect("XavierClient::from_env() failed — check TLS/network configuration")
    }

    /// Search memory
    pub async fn search(
        &self,
        query: &str,
        limit: usize,
        mode: &str,
    ) -> anyhow::Result<SearchResponse> {
        let req = SearchRequest {
            query: query.into(),
            limit,
            mode: mode.into(),
        };

        let resp = self
            .client
            .post(format!("{}/v1/memories/search", self.endpoint))
            .header("X-Xavier-Token", &self.token)
            .json(&req)
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("{}", classify_http_error("search", status, &body));
        }

        Ok(resp.json().await?)
    }

    /// Add memory
    pub async fn add(
        &self,
        content: &str,
        path: &str,
        kind: &str,
        metadata: serde_json::Value,
    ) -> anyhow::Result<AddMemoryResponse> {
        let req = AddMemoryRequest {
            content: content.into(),
            path: path.into(),
            kind: kind.into(),
            metadata,
        };

        let resp = self
            .client
            .post(format!("{}/v1/memories", self.endpoint))
            .header("X-Xavier-Token", &self.token)
            .json(&req)
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let err_body = resp.text().await.unwrap_or_default();
            if let Some(reason) = extract_blocked_reason(&err_body) {
                anyhow::bail!("Xavier add blocked (HTTP {status}): {reason}");
            }
            anyhow::bail!("{}", classify_http_error("add", status, &err_body));
        }

        let data: serde_json::Value = resp.json().await?;
        check_json_envelope("add", status, &data).map_err(|msg| anyhow::anyhow!(msg))?;
        Ok(serde_json::from_value(data)?)
    }

    /// Fetch one memory by id (`GET /v1/memories/{id}`).
    ///
    /// Uses the same `X-Xavier-Token` header as the other endpoints, a
    /// bounded request timeout, and returns a clear error on non-2xx HTTP
    /// responses, non-ok JSON envelopes, or invalid JSON. Never panics.
    pub async fn get_memory(&self, id: &str) -> anyhow::Result<XavierMemoryResponse> {
        let id = id.trim();
        if id.is_empty() {
            anyhow::bail!("Xavier get_memory failed: memory id must not be empty");
        }

        let url = format!("{}/v1/memories/{}", self.endpoint.trim_end_matches('/'), id);
        let resp = self
            .client
            .get(&url)
            .header("X-Xavier-Token", &self.token)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Xavier get_memory request failed for id {id}: {e}"))?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("{}", format_get_memory_error(id, status, &body));
        }

        let data: serde_json::Value = resp.json().await.map_err(|e| {
            anyhow::anyhow!("Xavier get_memory response parse failed for id {id}: {e}")
        })?;
        if let Err(msg) = check_json_envelope(&format!("get_memory({id})"), status, &data) {
            anyhow::bail!("{msg}");
        }

        let parsed = serde_json::from_value::<XavierMemoryResponse>(data).map_err(|e| {
            anyhow::anyhow!("Xavier get_memory response parse failed for id {id}: {e}")
        })?;
        Ok(parsed)
    }

    /// Get stats
    pub async fn stats(&self) -> anyhow::Result<StatsResponse> {
        let resp = self
            .client
            .get(format!("{}/v1/stats", self.endpoint))
            .header("X-Xavier-Token", &self.token)
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("{}", classify_http_error("stats", status, &body));
        }

        Ok(resp.json().await?)
    }

    /// Health check
    pub async fn health(&self) -> anyhow::Result<HealthResponse> {
        let resp = self
            .client
            .get(format!("{}/health", self.endpoint))
            .send()
            .await?;

        if !resp.status().is_success() {
            anyhow::bail!("Xavier health failed: {}", resp.status());
        }

        Ok(resp.json().await?)
    }

    /// Check if Xavier is available
    pub async fn is_available(&self) -> bool {
        self.health().await.is_ok()
    }

    /// Search context — convenience wrapper around `search` that returns
    /// a flat `Vec<String>` of the top-N snippet results.
    ///
    /// Uses hybrid search mode by default. Returns an empty vec on failure
    /// (non-fatal; Xavier may be unavailable).
    pub async fn search_context(&self, query: &str, limit: usize) -> Vec<String> {
        match self.search(query, limit, "hybrid").await {
            Ok(resp) => resp
                .results
                .into_iter()
                .map(|r| {
                    if r.snippet.is_empty() {
                        r.content
                    } else {
                        r.snippet
                    }
                })
                .collect(),
            Err(e) => {
                tracing::warn!("Xavier search_context failed (non-fatal): {e}");
                Vec::new()
            },
        }
    }

    /// Archive a completed run result as a Xavier memory.
    ///
    /// Stores the serialized content at `gestalt/run/{run_id}` with
    /// kind=`run_result`. Returns the assigned memory ID on success.
    pub async fn archive_run(
        &self,
        content: &str,
        run_id: &str,
        metadata: serde_json::Value,
    ) -> anyhow::Result<String> {
        let path = format!("gestalt/run/{run_id}");
        let resp = self.add(content, &path, "run_result", metadata).await?;
        Ok(resp.id)
    }

    /// Archive an architectural decision record in Xavier.
    ///
    /// Stores the serialized content with kind=`decision`.
    pub async fn archive_decision(
        &self,
        decision_text: &str,
        metadata: serde_json::Value,
    ) -> anyhow::Result<String> {
        let decision_id = uuid::Uuid::new_v4().to_string();
        let path = format!("gestalt/decision/{decision_id}");
        let resp = self.add(decision_text, &path, "decision", metadata).await?;
        Ok(resp.id)
    }

    /// Index a plan document in Xavier as kind=plan
    pub async fn save_plan(&self, content: &str, path: &str) -> Result<String, String> {
        self.add_memory(content, path, "plan").await
    }

    /// Index an execution result as kind=execution
    pub async fn save_execution(&self, content: &str, path: &str) -> Result<String, String> {
        self.add_memory(content, path, "execution").await
    }

    /// Index a config document as kind=config
    pub async fn save_config(&self, content: &str, path: &str) -> Result<String, String> {
        self.add_memory(content, path, "config").await
    }

    /// Generic memory add with kind
    pub async fn add_memory(
        &self,
        content: &str,
        path: &str,
        kind: &str,
    ) -> Result<String, String> {
        let url = format!("{}/v1/memories", self.endpoint);
        let body = serde_json::json!({
            "content": content,
            "path": path,
            "kind": kind,
        });
        let resp = self
            .client
            .post(&url)
            .header("X-Xavier-Token", &self.token)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("Xavier request failed: {}", e))?;
        let status = resp.status();
        if !status.is_success() {
            let err_body = resp.text().await.unwrap_or_default();
            if let Some(reason) = extract_blocked_reason(&err_body) {
                return Err(format!(
                    "Xavier add_memory blocked (HTTP {status}): {reason}"
                ));
            }
            return Err(classify_http_error("add_memory", status, &err_body));
        }
        let data: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Xavier response parse failed: {}", e))?;
        check_json_envelope("add_memory", status, &data)?;
        if let Some(id) = data["id"].as_str().filter(|s| !s.trim().is_empty()) {
            Ok(id.to_string())
        } else if data["status"].as_str() == Some("ok") {
            Ok("ok".to_string())
        } else {
            Err("Xavier add_memory response missing id and ok status".to_string())
        }
    }

    /// Health check: returns status string
    pub async fn health_check(&self) -> Result<String, String> {
        let url = format!("{}/health", self.endpoint);
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("Health check failed: {}", e))?;
        let status = resp.status();
        if !status.is_success() {
            let err_body = resp.text().await.unwrap_or_default();
            return Err(classify_http_error("health_check", status, &err_body));
        }
        let data: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Health response parse failed: {}", e))?;
        Ok(data["status"].as_str().unwrap_or("unknown").to_string())
    }

    /// Check if embeddings are functional
    pub async fn embedding_status(&self) -> Result<String, String> {
        let url = format!("{}/health", self.endpoint);
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("Health check failed: {}", e))?;
        let status = resp.status();
        if !status.is_success() {
            let err_body = resp.text().await.unwrap_or_default();
            return Err(classify_http_error("embedding_status", status, &err_body));
        }
        let data: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Health response parse failed: {}", e))?;
        let mode = data["mode"].as_str().unwrap_or("unknown");
        Ok(mode.to_string())
    }
}

/// Extract a security-block reason from a JSON response body, if present.
fn extract_blocked_reason(body: &str) -> Option<String> {
    let parsed = serde_json::from_str::<serde_json::Value>(body).ok()?;
    let is_blocked = parsed.get("status").and_then(|v| v.as_str()) == Some("blocked")
        || parsed.get("blocked").and_then(|v| v.as_bool()) == Some(true);
    if !is_blocked {
        return None;
    }
    let reason = parsed
        .get("reason")
        .or_else(|| parsed.get("message"))
        .or_else(|| parsed.get("error"))
        .and_then(|v| v.as_str())
        .unwrap_or("security_policy_violation");
    Some(reason.to_string())
}

/// Reject non-ok JSON envelopes (`status: "error"`, `status: "blocked"`, or `blocked: true`).
fn check_json_envelope(
    op: &str,
    status: reqwest::StatusCode,
    data: &serde_json::Value,
) -> Result<(), String> {
    let json_status = data.get("status").and_then(|v| v.as_str());
    let is_blocked = json_status == Some("blocked")
        || data.get("blocked").and_then(|v| v.as_bool()) == Some(true);
    let code = data.get("code").and_then(|v| v.as_str());
    let detail = data
        .get("reason")
        .or_else(|| data.get("message"))
        .or_else(|| data.get("error"))
        .and_then(|v| v.as_str());

    if is_blocked {
        let reason = detail.unwrap_or("security_policy_violation");
        return Err(format!("Xavier {op} blocked (HTTP {status}): {reason}"));
    }

    if let Some(st) = json_status {
        if !st.is_empty() && !st.eq_ignore_ascii_case("ok") {
            return match (code, detail) {
                (Some(c), Some(d)) => Err(format!("Xavier {op} failed ({c}, HTTP {status}): {d}")),
                (Some(c), None) => Err(format!("Xavier {op} failed ({c}, HTTP {status})")),
                (None, Some(d)) => Err(format!(
                    "Xavier {op} failed (status={st}, HTTP {status}): {d}"
                )),
                (None, None) => Err(format!("Xavier {op} failed (status={st}, HTTP {status})")),
            };
        }
    }

    Ok(())
}

/// Format a clear, token-free error for a non-2xx `get_memory` response.
fn format_get_memory_error(id: &str, status: reqwest::StatusCode, body: &str) -> String {
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(body) {
        let code = parsed.get("code").and_then(|v| v.as_str());
        let detail = parsed
            .get("message")
            .or_else(|| parsed.get("reason"))
            .or_else(|| parsed.get("error"))
            .and_then(|v| v.as_str());
        match (code, detail) {
            (Some(c), Some(d)) => {
                return format!("Xavier get_memory failed for id {id} ({c}, HTTP {status}): {d}");
            },
            (Some(c), None) => {
                return format!("Xavier get_memory failed for id {id} ({c}, HTTP {status})");
            },
            (None, Some(d)) => {
                return format!("Xavier get_memory failed for id {id} (HTTP {status}): {d}");
            },
            (None, None) => {},
        }
    }
    format!("Xavier get_memory failed for id {id}: HTTP {status}")
}

/// Pure helper to build a decision payload matching Xavier's AddMemoryPayload schema.
pub fn build_decision_payload(
    text: &str,
    metadata: serde_json::Value,
    user_id: &str,
) -> Result<serde_json::Value, String> {
    if text.trim().is_empty() {
        return Err("text is required".to_string());
    }
    if user_id.trim().is_empty() {
        return Err("user_id is required".to_string());
    }
    Ok(serde_json::json!({
        "text": text,
        "user_id": user_id,
        "kind": "decision",
        "metadata": metadata,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_client_creation() {
        let client =
            XavierClient::new("http://localhost:8006".into(), "test-token".into()).unwrap();

        assert_eq!(client.endpoint, "http://localhost:8006");
        assert_eq!(client.token, "test-token");
    }

    #[test]
    fn test_search_request_serialization() {
        let req = SearchRequest {
            query: "test query".into(),
            limit: 5,
            mode: "hybrid".into(),
        };

        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("test query"));
        assert!(json.contains("5"));
        assert!(json.contains("hybrid"));
    }

    async fn spawn_single_json(status: u16, body: String) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let mut read_total = 0;
                loop {
                    match socket.read(&mut buf[read_total..]).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            read_total += n;
                            if String::from_utf8_lossy(&buf[..read_total]).contains("\r\n\r\n") {
                                break;
                            }
                            if read_total == buf.len() {
                                break;
                            }
                        },
                    }
                }
                let reason = match status {
                    200 => "OK",
                    400 => "Bad Request",
                    401 => "Unauthorized",
                    403 => "Forbidden",
                    404 => "Not Found",
                    422 => "Unprocessable Entity",
                    500 => "Internal Server Error",
                    _ => "Unknown",
                };
                let wire = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status,
                    reason,
                    body.len(),
                    body
                );
                let _ = socket.write_all(wire.as_bytes()).await;
                let _ = socket.flush().await;
            }
        });
        (format!("http://{}", addr), handle)
    }

    #[tokio::test]
    async fn test_get_memory_parses_nested_response_and_ignores_extras() {
        let body = r#"{"status":"ok","memory":{"id":"mem-9","memory":"hello\nworld","user_id":"gestalt/path","embedding_status":"indexed","metadata":{"a":1},"unknown":true},"extra":"ignored"}"#;
        let (url, handle) = spawn_single_json(200, body.to_string()).await;
        let client = XavierClient::new(url, "test-token".into()).unwrap();

        let resp = client.get_memory("mem-9").await.unwrap();
        assert_eq!(resp.status, "ok");
        assert_eq!(resp.content(), Some("hello\nworld"));
        assert_eq!(resp.id(), Some("mem-9"));
        handle.abort();
    }

    #[tokio::test]
    async fn test_get_memory_parses_flat_string_memory() {
        let body = r#"{"status":"ok","memory":"exact content","extra":1}"#;
        let (url, handle) = spawn_single_json(200, body.to_string()).await;
        let client = XavierClient::new(url, "test-token".into()).unwrap();

        let resp = client.get_memory("mem-1").await.unwrap();
        assert_eq!(resp.status, "ok");
        assert_eq!(resp.content(), Some("exact content"));
        assert_eq!(resp.id(), None);
        handle.abort();
    }

    #[tokio::test]
    async fn test_get_memory_non_2xx_returns_clear_error() {
        for (status, expected) in [(404u16, "404"), (500u16, "500")] {
            let body = r#"{"status":"error","message":"Memory not found"}"#;
            let (url, handle) = spawn_single_json(status, body.to_string()).await;
            let client = XavierClient::new(url, "test-token".into()).unwrap();

            let err = client.get_memory("mem-404").await.unwrap_err().to_string();
            assert!(err.contains("get_memory"), "unexpected error: {err}");
            assert!(err.contains(expected), "unexpected error: {err}");
            handle.abort();
        }
    }

    #[tokio::test]
    async fn test_get_memory_invalid_json_and_empty_id_are_errors() {
        let (url, handle) = spawn_single_json(200, "not json".to_string()).await;
        let client = XavierClient::new(url, "test-token".into()).unwrap();

        let err = client.get_memory("mem-bad").await.unwrap_err().to_string();
        assert!(err.contains("get_memory"), "unexpected error: {err}");

        let empty_err = client.get_memory("  ").await.unwrap_err().to_string();
        assert!(empty_err.contains("must not be empty"));
        handle.abort();
    }

    #[test]
    fn test_resolve_xavier_url_precedence() {
        // 1. XAVIER_URL wins over XAVIER_HOST and XAVIER_PORT
        let url = resolve_xavier_url_from(|k| match k {
            "XAVIER_URL" => Some("http://xavier.internal:9000/".to_string()),
            "XAVIER_HOST" => Some("10.0.0.5".to_string()),
            "XAVIER_PORT" => Some("7777".to_string()),
            _ => None,
        });
        assert_eq!(url, "http://xavier.internal:9000");

        // 2. XAVIER_HOST + XAVIER_PORT assembled when XAVIER_URL is unset
        let url = resolve_xavier_url_from(|k| match k {
            "XAVIER_HOST" => Some("10.0.0.5".to_string()),
            "XAVIER_PORT" => Some("9123".to_string()),
            _ => None,
        });
        assert_eq!(url, "http://10.0.0.5:9123");

        // 3. Only XAVIER_PORT set uses 127.0.0.1 default host
        let url = resolve_xavier_url_from(|k| match k {
            "XAVIER_PORT" => Some("9123".to_string()),
            _ => None,
        });
        assert_eq!(url, "http://127.0.0.1:9123");

        // 4. Only XAVIER_HOST set uses 8006 default port
        let url = resolve_xavier_url_from(|k| match k {
            "XAVIER_HOST" => Some("xavier.local".to_string()),
            _ => None,
        });
        assert_eq!(url, "http://xavier.local:8006");

        // 5. Neither set defaults to http://127.0.0.1:8006
        let url = resolve_xavier_url_from(|_| None);
        assert_eq!(url, "http://127.0.0.1:8006");
    }

    #[tokio::test]
    async fn test_add_memory_rejects_401_403_and_500_json_error_bodies() {
        let secret = "super-secret-token-should-never-leak";
        for (status, expected_code, expect_auth) in [
            (401u16, "401", true),
            (403u16, "403", true),
            (500u16, "500", false),
        ] {
            let body = r#"{"error":"request rejected"}"#;
            let (url, handle) = spawn_single_json(status, body.to_string()).await;
            let client = XavierClient::new(url, secret.into()).unwrap();

            let err = client
                .add_memory("decision text", "gestalt/decision/1", "decision")
                .await
                .unwrap_err();
            assert!(err.contains(expected_code), "missing status in: {err}");
            assert!(!err.contains(secret), "secret token leaked in: {err}");
            if expect_auth {
                assert!(err.contains("AUTH_FAILED"), "missing AUTH_FAILED in: {err}");
            } else {
                assert!(
                    err.contains("server error"),
                    "missing server error in: {err}"
                );
            }
            handle.abort();
        }
    }

    #[tokio::test]
    async fn test_health_check_and_embedding_status_reject_non_2xx() {
        for status in [401u16, 403u16, 500u16] {
            let body = r#"{"status":"error"}"#;
            let (url, handle) = spawn_single_json(status, body.to_string()).await;
            let client = XavierClient::new(url, "tok".into()).unwrap();
            let err = client.health_check().await.unwrap_err();
            assert!(err.contains(&status.to_string()), "unexpected err: {err}");
            handle.abort();

            let (url, handle) = spawn_single_json(status, body.to_string()).await;
            let client = XavierClient::new(url, "tok".into()).unwrap();
            let err = client.embedding_status().await.unwrap_err();
            assert!(err.contains(&status.to_string()), "unexpected err: {err}");
            handle.abort();
        }
    }

    #[tokio::test]
    async fn test_stats_deserializes_xavier_payload_without_total_pages() {
        let body = r#"{"status":"ok","version":"0.2.30","workspace_id":"default","total_memories":12,"storage_bytes":4096}"#;
        let (url, handle) = spawn_single_json(200, body.to_string()).await;
        let client = XavierClient::new(url, "tok".into()).unwrap();
        let stats = client.stats().await.unwrap();
        assert_eq!(stats.total_memories, 12);
        assert_eq!(stats.total_pages, 0);
        assert_eq!(stats.version, "0.2.30");
        handle.abort();
    }

    #[tokio::test]
    async fn test_get_memory_surfaces_forbidden_and_bad_request_codes() {
        for (status, code, msg) in [
            (
                403u16,
                "FORBIDDEN",
                "Access denied by classification clearance",
            ),
            (400u16, "BAD_REQUEST", "Invalid memory ID"),
        ] {
            let body = serde_json::json!({
                "status": "error",
                "code": code,
                "message": msg,
            })
            .to_string();
            let (url, handle) = spawn_single_json(status, body).await;
            let client = XavierClient::new(url, "tok".into()).unwrap();

            let err = client.get_memory("mem-1").await.unwrap_err().to_string();
            assert!(err.contains(code), "missing code {code} in: {err}");
            assert!(
                err.contains(&status.to_string()),
                "missing status {status} in: {err}"
            );
            assert!(err.contains(msg), "missing message in: {err}");
            handle.abort();
        }
    }

    #[tokio::test]
    async fn test_get_memory_rejects_http_200_error_and_blocked_envelopes() {
        for body in [
            r#"{"status":"error","code":"FORBIDDEN","message":"Access denied"}"#,
            r#"{"status":"blocked","reason":"security_policy_violation"}"#,
        ] {
            let (url, handle) = spawn_single_json(200, body.to_string()).await;
            let client = XavierClient::new(url, "tok".into()).unwrap();

            let err = client.get_memory("mem-1").await.unwrap_err().to_string();
            assert!(err.contains("get_memory"), "unexpected error: {err}");
            handle.abort();
        }
    }

    #[tokio::test]
    async fn test_add_memory_rejects_blocked_200_and_403_responses() {
        let blocked_body = r#"{"status":"blocked","reason":"security_policy_violation","detection":{"is_injection":true}}"#;
        for status in [200u16, 403u16] {
            let (url, handle) = spawn_single_json(status, blocked_body.to_string()).await;
            let client = XavierClient::new(url, "tok".into()).unwrap();

            let err = client
                .add_memory("blocked payload", "gestalt/decision/1", "decision")
                .await
                .unwrap_err();
            assert!(
                err.contains("blocked"),
                "expected blocked error, got: {err}"
            );
            assert!(
                err.contains("security_policy_violation"),
                "expected reason in error, got: {err}"
            );
            handle.abort();
        }
    }

    #[tokio::test]
    async fn test_search_deserializes_full_mode_without_count() {
        let body = r#"{"results":[{"id":"mem-1","memory":"first line\nsecond line","metadata":{"kind":"execution"}}]}"#;
        let (url, handle) = spawn_single_json(200, body.to_string()).await;
        let client = XavierClient::new(url, "tok".into()).unwrap();
        let resp = client.search("first", 5, "full").await.unwrap();
        assert_eq!(resp.count, 0);
        assert_eq!(resp.results.len(), 1);
        assert_eq!(resp.results[0].id, "mem-1");
        assert_eq!(resp.results[0].text(), "first line\nsecond line");
        assert_eq!(resp.results[0].metadata["kind"].as_str(), Some("execution"));
        handle.abort();
    }

    #[tokio::test]
    async fn test_search_and_add_classify_auth_and_server_errors_without_leaking_token() {
        let secret = "super-secret-token-should-never-leak";
        for (status, expected_code, expect_auth) in [
            (401u16, "401", true),
            (403u16, "403", true),
            (500u16, "500", false),
        ] {
            let body = r#"{"error":"request rejected"}"#;
            let (url, handle) = spawn_single_json(status, body.to_string()).await;
            let client = XavierClient::new(url, secret.into()).unwrap();
            let err = client.search("q", 5, "full").await.unwrap_err().to_string();
            assert!(err.contains(expected_code), "missing status in: {err}");
            assert!(!err.contains(secret), "secret token leaked in: {err}");
            if expect_auth {
                assert!(err.contains("AUTH_FAILED"), "missing AUTH_FAILED in: {err}");
            } else {
                assert!(
                    err.contains("server error"),
                    "missing server error in: {err}"
                );
            }
            handle.abort();

            let (url, handle) = spawn_single_json(status, body.to_string()).await;
            let client = XavierClient::new(url, secret.into()).unwrap();
            let err = client
                .add(
                    "content",
                    "gestalt/test/1",
                    "execution",
                    serde_json::json!({}),
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(expected_code), "missing status in: {err}");
            assert!(!err.contains(secret), "secret token leaked in: {err}");
            if expect_auth {
                assert!(err.contains("AUTH_FAILED"), "missing AUTH_FAILED in: {err}");
            } else {
                assert!(
                    err.contains("server error"),
                    "missing server error in: {err}"
                );
            }
            handle.abort();
        }
    }
}
