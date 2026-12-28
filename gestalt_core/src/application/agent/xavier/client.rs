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

fn deserialize_null_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Deserialize)]
pub struct SearchResponse {
    /// Total result count reported by Xavier.
    ///
    /// Xavier includes `count` in `snippet` mode (`V1MemorySearchSnippetResponse`),
    /// but omits it in `full` (`V1MemorySearchResponse`) and `ids`
    /// (`V1MemorySearchIdsResponse`) modes. Use [`SearchResponse::effective_count`]
    /// to get the count even when the wire payload omitted `count`.
    #[serde(default)]
    pub count: usize,
    pub results: Vec<MemoryResult>,
}

impl SearchResponse {
    /// Returns the result count, falling back to `self.results.len()` when
    /// `count` is zero (e.g. omitted by Xavier in `full` or `ids` mode) and
    /// `results` is non-empty.
    pub fn effective_count(&self) -> usize {
        if self.count == 0 && !self.results.is_empty() {
            self.results.len()
        } else {
            self.count
        }
    }
}

/// A single search hit returned by Xavier `POST /v1/memories/search`.
///
/// # Xavier search mode contract
///
/// Xavier's `/v1/memories/search` endpoint returns different fields depending on
/// the requested `mode`:
///
/// - **`"full"`** (also Xavier's fallback for unknown modes such as `"hybrid"`):
///   populates `id`, `content` (wire key `memory`), `path` (wire key `user_id`),
///   and `metadata`, but omits `score` (defaults to `0.0`), `snippet`, and
///   response-level `count`.
/// - **`"snippet"`**: populates `id`, `path`, `snippet`, `score`, and
///   response-level `count`, but omits `content`/`memory` and `metadata`.
/// - **`"ids"`**: populates `id`, `path`, and `score`, omitting `content`,
///   `snippet`, `metadata`, and response-level `count`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryResult {
    pub id: String,
    /// Document path in Xavier.
    ///
    /// Populated from `path` in `snippet` and `ids` modes, and from `user_id`
    /// in `full` mode (may be absent or `null` in some response shapes).
    #[serde(
        default,
        alias = "user_id",
        deserialize_with = "deserialize_null_string"
    )]
    pub path: String,
    /// Full memory content — Xavier v1 `full` mode calls it `memory`
    /// (absent in `snippet` and `ids` modes).
    #[serde(default, alias = "memory")]
    pub content: String,
    /// Search snippet — populated in `snippet` mode (absent in `full` and `ids` modes).
    #[serde(default)]
    pub snippet: String,
    /// Relevance score — populated in `snippet` and `ids` modes (absent in `full` mode,
    /// where it defaults to `0.0`).
    #[serde(default)]
    pub score: f64,
    /// Extra metadata carried by the result — populated in `full` mode
    /// (absent in `snippet` and `ids` modes).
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

    /// Search memory via `POST /v1/memories/search`.
    ///
    /// # Xavier search mode contract
    ///
    /// Callers should pass an explicit Xavier mode rather than `"hybrid"`:
    ///
    /// - **`"full"`**: returns `memory` (mapped to [`MemoryResult::content`]),
    ///   `user_id` (mapped to [`MemoryResult::path`]), and `metadata`, **without**
    ///   `score` (defaults to `0.0`) or response-level `count`. Use this when full
    ///   content or structured `metadata` is required and relevance scores are not
    ///   needed (e.g. decision record listing).
    /// - **`"snippet"`**: returns `path`, `snippet`, `score`, and `count`,
    ///   **without** `memory` or `metadata`. Use this when relevance scores and
    ///   compact excerpts are needed (e.g. hybrid ranking or prompt context).
    /// - **`"ids"`**: returns `id`, `path`, and `score`, **without** `memory`,
    ///   `snippet`, `metadata`, or `count`.
    ///
    /// Note: Xavier's `/v1/memories/search` does not implement a separate `"hybrid"`
    /// response shape — unknown modes fall through to `"full"`, so passing `"hybrid"`
    /// yields zero scores.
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

        let mut parsed: SearchResponse = resp.json().await?;
        parsed.count = parsed.effective_count();
        Ok(parsed)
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
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("{}", classify_http_error("add", status, &body));
        }

        Ok(resp.json().await?)
    }

    /// Fetch one memory by id (`GET /v1/memories/{id}`).
    ///
    /// Uses the same `X-Xavier-Token` header as the other endpoints, a
    /// bounded request timeout, and returns a clear error on non-2xx HTTP
    /// responses or invalid JSON. Never panics.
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
            anyhow::bail!("Xavier get_memory failed for id {id}: HTTP {status}");
        }

        let parsed = resp.json::<XavierMemoryResponse>().await.map_err(|e| {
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
    /// Requests Xavier `snippet` mode (falling back to `content` when `snippet`
    /// is empty). Returns an empty vec on failure (non-fatal; Xavier may be
    /// unavailable).
    pub async fn search_context(&self, query: &str, limit: usize) -> Vec<String> {
        match self.search(query, limit, "snippet").await {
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
            return Err(classify_http_error("add_memory", status, &err_body));
        }
        let data: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Xavier response parse failed: {}", e))?;
        Ok(data["id"].as_str().unwrap_or("ok").to_string())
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
                    401 => "Unauthorized",
                    403 => "Forbidden",
                    404 => "Not Found",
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

    async fn spawn_capture_single_json(
        status: u16,
        body: String,
    ) -> (
        String,
        tokio::sync::oneshot::Receiver<String>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 1024];
                let mut expected_total: Option<usize> = None;
                loop {
                    match socket.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            req_buf.extend_from_slice(&tmp[..n]);
                            if expected_total.is_none() {
                                if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                                {
                                    let headers = String::from_utf8_lossy(&req_buf[..pos]);
                                    let content_len = headers
                                        .lines()
                                        .find_map(|line| {
                                            let (k, v) = line.split_once(':')?;
                                            if k.eq_ignore_ascii_case("content-length") {
                                                v.trim().parse::<usize>().ok()
                                            } else {
                                                None
                                            }
                                        })
                                        .unwrap_or(0);
                                    expected_total = Some(pos + 4 + content_len);
                                }
                            }
                            if let Some(total) = expected_total {
                                if req_buf.len() >= total {
                                    break;
                                }
                            }
                        },
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&req_buf).into_owned());
                let reason = match status {
                    200 => "OK",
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
        (format!("http://{}", addr), rx, handle)
    }

    #[test]
    fn test_search_response_deserializes_xavier_full_mode_fixture() {
        // Realistic Xavier V1MemorySearchResponse (mode="full"): omits `count`,
        // omits `score` and `snippet`, places document path in `user_id`.
        let json = r#"{
            "status": "ok",
            "results": [
                {
                    "id": "mem-full-1",
                    "memory": "Use Tantivy for offline BM25 indexing",
                    "user_id": "gestalt/decision/dec-1",
                    "metadata": {
                        "title": "Offline BM25",
                        "status": "Accepted"
                    },
                    "embedding_status": "indexed"
                },
                {
                    "id": "mem-full-2",
                    "memory": "Unpathed memory",
                    "user_id": null,
                    "metadata": {},
                    "embedding_status": "pending"
                }
            ],
            "degraded": false
        }"#;

        let resp: SearchResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.count, 0);
        assert_eq!(resp.effective_count(), 2);
        assert_eq!(resp.results.len(), 2);

        let first = &resp.results[0];
        assert_eq!(first.id, "mem-full-1");
        assert_eq!(first.path, "gestalt/decision/dec-1");
        assert_eq!(first.content, "Use Tantivy for offline BM25 indexing");
        assert_eq!(first.text(), "Use Tantivy for offline BM25 indexing");
        assert_eq!(first.snippet, "");
        assert_eq!(first.score, 0.0);
        assert_eq!(first.metadata["title"], "Offline BM25");

        let second = &resp.results[1];
        assert_eq!(second.id, "mem-full-2");
        assert_eq!(second.path, "");
    }

    #[test]
    fn test_search_response_deserializes_xavier_snippet_mode_fixture() {
        // Realistic Xavier V1MemorySearchSnippetResponse (mode="snippet"): includes
        // `count`, `path`, `snippet`, and `score`, omits `memory` and `metadata`.
        let json = r#"{
            "count": 1,
            "results": [
                {
                    "id": "mem-snip-1",
                    "snippet": "Matched excerpt about hybrid ranking",
                    "score": 0.875,
                    "path": "gestalt/run/run-42",
                    "kind": "run_result",
                    "title": "Run 42"
                }
            ],
            "workspace_id": "default",
            "mode": "snippet",
            "degraded": false
        }"#;

        let resp: SearchResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.count, 1);
        assert_eq!(resp.effective_count(), 1);
        assert_eq!(resp.results.len(), 1);

        let hit = &resp.results[0];
        assert_eq!(hit.id, "mem-snip-1");
        assert_eq!(hit.path, "gestalt/run/run-42");
        assert_eq!(hit.content, "");
        assert_eq!(hit.snippet, "Matched excerpt about hybrid ranking");
        assert_eq!(hit.text(), "Matched excerpt about hybrid ranking");
        assert!((hit.score - 0.875).abs() < 1e-6);
        assert!(hit.metadata.is_null());
    }

    #[test]
    fn test_search_response_deserializes_xavier_ids_mode_fixture() {
        // Realistic Xavier V1MemorySearchIdsResponse (mode="ids"): omits `count`,
        // `memory`, `snippet`, and `metadata`.
        let json = r#"{
            "status": "ok",
            "results": [
                {
                    "id": "mem-id-1",
                    "score": 0.64,
                    "path": "gestalt/plan/plan-7"
                }
            ],
            "degraded": false
        }"#;

        let resp: SearchResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.count, 0);
        assert_eq!(resp.effective_count(), 1);
        assert_eq!(resp.results.len(), 1);
        assert_eq!(resp.results[0].id, "mem-id-1");
        assert_eq!(resp.results[0].path, "gestalt/plan/plan-7");
        assert!((resp.results[0].score - 0.64).abs() < 1e-6);
        assert_eq!(resp.results[0].content, "");
        assert_eq!(resp.results[0].snippet, "");
    }

    #[tokio::test]
    async fn test_search_populates_effective_count_and_rejects_malformed_or_non_2xx() {
        let full_body = r#"{"status":"ok","results":[{"id":"m1","memory":"hello","user_id":"gestalt/decision/1","metadata":{},"embedding_status":"indexed"}]}"#;
        let (url, rx, handle) = spawn_capture_single_json(200, full_body.to_string()).await;
        let client = XavierClient::new(url, "tok".into()).unwrap();

        let resp = client.search("hello", 5, "full").await.unwrap();
        assert_eq!(resp.count, 1);
        assert_eq!(resp.effective_count(), 1);
        assert_eq!(resp.results[0].path, "gestalt/decision/1");
        let raw_req = rx.await.unwrap();
        assert!(
            raw_req.contains(r#""mode":"full""#),
            "expected full mode in request: {raw_req}"
        );
        handle.abort();

        // Malformed JSON must still fail
        let (url, handle) = spawn_single_json(200, "{not valid json".to_string()).await;
        let client = XavierClient::new(url, "tok".into()).unwrap();
        assert!(client.search("hello", 5, "full").await.is_err());
        handle.abort();

        // Non-2xx HTTP status must still fail
        let (url, handle) = spawn_single_json(500, r#"{"error":"boom"}"#.to_string()).await;
        let client = XavierClient::new(url, "tok".into()).unwrap();
        assert!(client.search("hello", 5, "snippet").await.is_err());
        handle.abort();
    }

    #[tokio::test]
    async fn test_search_context_requests_snippet_mode_and_returns_text() {
        let snippet_body = r#"{
            "count": 2,
            "results": [
                {
                    "id": "s1",
                    "snippet": "Snippet one",
                    "score": 0.91,
                    "path": "gestalt/run/1",
                    "kind": "run_result"
                },
                {
                    "id": "s2",
                    "memory": "Fallback full content",
                    "user_id": "gestalt/run/2",
                    "metadata": {}
                }
            ],
            "workspace_id": "default",
            "mode": "snippet"
        }"#;
        let (url, rx, handle) = spawn_capture_single_json(200, snippet_body.to_string()).await;
        let client = XavierClient::new(url, "tok".into()).unwrap();

        let texts = client.search_context("ranking", 5).await;
        assert_eq!(texts, vec!["Snippet one", "Fallback full content"]);
        let raw_req = rx.await.unwrap();
        assert!(
            raw_req.contains(r#""mode":"snippet""#),
            "expected snippet mode in search_context request: {raw_req}"
        );
        handle.abort();
    }

    #[tokio::test]
    async fn test_search_deserializes_full_mode_without_count() {
        let body = r#"{"results":[{"id":"mem-1","memory":"first line\nsecond line","metadata":{"kind":"execution"}}]}"#;
        let (url, handle) = spawn_single_json(200, body.to_string()).await;
        let client = XavierClient::new(url, "tok".into()).unwrap();
        let resp = client.search("first", 5, "full").await.unwrap();
        assert_eq!(resp.count, 1);
        assert_eq!(resp.effective_count(), 1);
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
