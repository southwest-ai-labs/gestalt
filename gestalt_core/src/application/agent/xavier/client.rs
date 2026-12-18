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
    pub total_pages: usize,
    pub total_memories: usize,
    pub storage_bytes: usize,
    pub version: String,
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

    /// Create from environment variables
    pub fn from_env() -> Self {
        Self::new(
            std::env::var("XAVIER_URL").unwrap_or_else(|_| "http://localhost:8006".into()),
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

        if !resp.status().is_success() {
            anyhow::bail!("Xavier search failed: {}", resp.status());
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

        if !resp.status().is_success() {
            anyhow::bail!("Xavier add failed: {}", resp.status());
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

        if !resp.status().is_success() {
            anyhow::bail!("Xavier stats failed: {}", resp.status());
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
}
