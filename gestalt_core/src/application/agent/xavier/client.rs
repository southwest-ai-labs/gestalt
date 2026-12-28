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

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SearchFilters {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_activity: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct SearchRequest {
    pub query: String,
    pub limit: usize,
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filters: Option<SearchFilters>,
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
    pub metadata: serde_json::Value,
}

/// Map a Gestalt memory kind onto Xavier's canonical `(kind, evidence_kind)` pair.
///
/// Canonical values match Xavier's `MemoryKind::parse` and `EvidenceKind::parse`.
pub fn map_gestalt_kind(kind: &str) -> (&'static str, Option<&'static str>) {
    match kind.trim().to_ascii_lowercase().as_str() {
        "decision" => ("decision", None),
        "insight" => ("semantic", Some("summary_fact")),
        "execution" | "run_result" => ("event", Some("execution_trace")),
        "plan" => ("task", None),
        "config" => ("document", None),
        // Already-canonical Xavier MemoryKind values
        "episodic" => ("episodic", None),
        "semantic" => ("semantic", None),
        "procedural" => ("procedural", None),
        "belief" => ("belief", None),
        "org" | "organization" => ("org", None),
        "workspace" => ("workspace", None),
        "user" => ("user", None),
        "agent" => ("agent", None),
        "session" => ("session", None),
        "event" => ("event", None),
        "fact" => ("fact", None),
        "repo" | "repository" => ("repo", None),
        "branch" => ("branch", None),
        "file" => ("file", None),
        "symbol" => ("symbol", None),
        "url" => ("url", None),
        "task" => ("task", None),
        "contact" => ("contact", None),
        "meeting" => ("meeting", None),
        "content_project" | "content-project" | "content project" => ("content_project", None),
        "video_asset" | "video-asset" | "video asset" => ("video_asset", None),
        "document" | "memory" | "note" => ("document", None),
        "harness" => ("harness", None),
        _ => ("document", None),
    }
}

/// Inject Xavier canonical `kind`, optional `evidence_kind`, and `gestalt_kind`
/// into `metadata` without overwriting any caller-supplied keys.
pub fn enrich_metadata(metadata: serde_json::Value, gestalt_kind: &str) -> serde_json::Value {
    let mut map = match metadata {
        serde_json::Value::Object(map) => map,
        serde_json::Value::Null => serde_json::Map::new(),
        other => {
            let mut map = serde_json::Map::new();
            map.insert("value".to_string(), other);
            map
        },
    };

    let (canonical_kind, evidence_kind) = map_gestalt_kind(gestalt_kind);
    map.entry("kind".to_string())
        .or_insert_with(|| serde_json::Value::String(canonical_kind.to_string()));

    if let Some(evidence) = evidence_kind {
        map.entry("evidence_kind".to_string())
            .or_insert_with(|| serde_json::Value::String(evidence.to_string()));
    }

    let trimmed_kind = gestalt_kind.trim();
    if !trimmed_kind.is_empty() {
        map.entry("gestalt_kind".to_string())
            .or_insert_with(|| serde_json::Value::String(trimmed_kind.to_string()));
    }

    serde_json::Value::Object(map)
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

    /// Search memory via `POST /v1/memories/search` with optional query filters.
    ///
    /// Pass an explicit Xavier `mode` rather than `"hybrid"` (unknown modes fall
    /// through to `"full"` and yield zero scores):
    /// - `"full"`: `memory` -> `content`, `user_id` -> `path`, `metadata`; omits `score` and `count`.
    /// - `"snippet"`: `path`, `snippet`, `score`, `count`; omits `memory` and `metadata`.
    /// - `"ids"`: `id`, `path`, `score`; omits `memory`, `snippet`, `metadata`, and `count`.
    pub async fn search_with_filters(
        &self,
        query: &str,
        limit: usize,
        mode: &str,
        filters: Option<SearchFilters>,
    ) -> anyhow::Result<SearchResponse> {
        let req = SearchRequest {
            query: query.into(),
            limit,
            mode: mode.into(),
            filters,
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

    /// Search memory (excludes telemetry/activity namespaces by default).
    pub async fn search(
        &self,
        query: &str,
        limit: usize,
        mode: &str,
    ) -> anyhow::Result<SearchResponse> {
        self.search_with_filters(query, limit, mode, None).await
    }

    /// Search memory including telemetry/activity namespaces (e.g. `gestalt/thinking/`).
    pub async fn search_including_activity(
        &self,
        query: &str,
        limit: usize,
        mode: &str,
    ) -> anyhow::Result<SearchResponse> {
        self.search_with_filters(
            query,
            limit,
            mode,
            Some(SearchFilters {
                include_activity: Some(true),
            }),
        )
        .await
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
            metadata: enrich_metadata(metadata, kind),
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
        let body = AddMemoryRequest {
            content: content.into(),
            path: path.into(),
            metadata: enrich_metadata(serde_json::json!({}), kind),
        };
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

/// Pure helper to build a decision payload matching Xavier's `AddPayload` schema.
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
    let mut enriched = enrich_metadata(metadata, "decision");
    if let Some(map) = enriched.as_object_mut() {
        map.entry("user_id".to_string())
            .or_insert_with(|| serde_json::Value::String(user_id.to_string()));
    }
    let decision_id = uuid::Uuid::new_v4();
    let path = format!("gestalt/decision/{decision_id}");
    Ok(serde_json::json!({
        "content": text,
        "path": path,
        "metadata": enriched,
    }))
}

#[cfg(test)]
pub(super) mod tests {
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
            filters: None,
        };

        let val: serde_json::Value = serde_json::to_value(&req).unwrap();
        assert_eq!(val["query"], "test query");
        assert_eq!(val["limit"], 5);
        assert_eq!(val["mode"], "hybrid");
        assert!(val.get("filters").is_none());

        let req_with_activity = SearchRequest {
            query: "gestalt/thinking/".into(),
            limit: 10,
            mode: "snippet".into(),
            filters: Some(SearchFilters {
                include_activity: Some(true),
            }),
        };
        let val_with_activity: serde_json::Value =
            serde_json::to_value(&req_with_activity).unwrap();
        assert_eq!(val_with_activity["filters"]["include_activity"], true);
    }

    pub(crate) async fn spawn_capturing_json(
        status: u16,
        body: String,
    ) -> (
        String,
        tokio::sync::oneshot::Receiver<serde_json::Value>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let (tx, rx) = tokio::sync::oneshot::channel();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                let mut header_end = None;
                let mut content_length = 0usize;

                loop {
                    match socket.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if header_end.is_none() {
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    header_end = Some(pos + 4);
                                    let headers = String::from_utf8_lossy(&buf[..pos]);
                                    for line in headers.lines() {
                                        if let Some((k, v)) = line.split_once(':') {
                                            if k.eq_ignore_ascii_case("content-length") {
                                                content_length = v.trim().parse().unwrap_or(0);
                                            }
                                        }
                                    }
                                }
                            }
                            if let Some(end) = header_end {
                                if buf.len() >= end + content_length {
                                    break;
                                }
                            }
                        },
                    }
                }

                if let Some(end) = header_end {
                    let body_bytes = &buf[end..buf.len().min(end + content_length)];
                    if let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(body_bytes) {
                        let _ = tx.send(parsed);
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
        (format!("http://{}", addr), rx, handle)
    }

    #[tokio::test]
    async fn test_search_omits_filters_and_search_including_activity_sets_filter() {
        let empty_resp = r#"{"count":0,"results":[]}"#;

        let (url, rx, handle) = spawn_capturing_json(200, empty_resp.to_string()).await;
        let client = XavierClient::new(url, "tok".into()).unwrap();
        let _ = client
            .search("architecture decisions", 5, "hybrid")
            .await
            .unwrap();
        let req_body = rx.await.unwrap();
        assert_eq!(req_body["query"], "architecture decisions");
        assert!(req_body.get("filters").is_none());
        handle.abort();

        let (url, rx, handle) = spawn_capturing_json(200, empty_resp.to_string()).await;
        let client = XavierClient::new(url, "tok".into()).unwrap();
        let _ = client.search_context("architecture decisions", 5).await;
        let req_body = rx.await.unwrap();
        assert!(req_body.get("filters").is_none());
        handle.abort();

        let (url, rx, handle) = spawn_capturing_json(200, empty_resp.to_string()).await;
        let client = XavierClient::new(url, "tok".into()).unwrap();
        let _ = client
            .search_including_activity("gestalt/thinking/", 10, "snippet")
            .await
            .unwrap();
        let req_body = rx.await.unwrap();
        assert_eq!(req_body["filters"]["include_activity"], true);
        handle.abort();
    }

    #[tokio::test]
    async fn test_write_helpers_send_canonical_metadata_without_top_level_kind() {
        let ok_resp = r#"{"id":"mem-1","status":"ok"}"#;

        // archive_run -> kind=event, evidence_kind=execution_trace, gestalt_kind=run_result
        let (url, rx, handle) = spawn_capturing_json(200, ok_resp.to_string()).await;
        let client = XavierClient::new(url, "tok".into()).unwrap();
        client
            .archive_run(
                "run output",
                "run-42",
                serde_json::json!({"agent": "codex"}),
            )
            .await
            .unwrap();
        let body = rx.await.unwrap();
        assert!(body.get("kind").is_none());
        assert_eq!(body["path"], "gestalt/run/run-42");
        assert_eq!(body["metadata"]["kind"], "event");
        assert_eq!(body["metadata"]["evidence_kind"], "execution_trace");
        assert_eq!(body["metadata"]["gestalt_kind"], "run_result");
        assert_eq!(body["metadata"]["agent"], "codex");
        handle.abort();

        // archive_decision -> kind=decision, gestalt_kind=decision
        let (url, rx, handle) = spawn_capturing_json(200, ok_resp.to_string()).await;
        let client = XavierClient::new(url, "tok".into()).unwrap();
        client
            .archive_decision("use rust", serde_json::json!({"source": "adr"}))
            .await
            .unwrap();
        let body = rx.await.unwrap();
        assert!(body.get("kind").is_none());
        assert!(body["path"]
            .as_str()
            .unwrap()
            .starts_with("gestalt/decision/"));
        assert_eq!(body["metadata"]["kind"], "decision");
        assert!(body["metadata"].get("evidence_kind").is_none());
        assert_eq!(body["metadata"]["gestalt_kind"], "decision");
        assert_eq!(body["metadata"]["source"], "adr");
        handle.abort();

        // save_plan -> kind=task, gestalt_kind=plan
        let (url, rx, handle) = spawn_capturing_json(200, ok_resp.to_string()).await;
        let client = XavierClient::new(url, "tok".into()).unwrap();
        client
            .save_plan("plan body", "gestalt/plan/1")
            .await
            .unwrap();
        let body = rx.await.unwrap();
        assert!(body.get("kind").is_none());
        assert_eq!(body["metadata"]["kind"], "task");
        assert!(body["metadata"].get("evidence_kind").is_none());
        assert_eq!(body["metadata"]["gestalt_kind"], "plan");
        handle.abort();

        // save_execution -> kind=event, evidence_kind=execution_trace, gestalt_kind=execution
        let (url, rx, handle) = spawn_capturing_json(200, ok_resp.to_string()).await;
        let client = XavierClient::new(url, "tok".into()).unwrap();
        client
            .save_execution("exec trace", "gestalt/exec/1")
            .await
            .unwrap();
        let body = rx.await.unwrap();
        assert!(body.get("kind").is_none());
        assert_eq!(body["metadata"]["kind"], "event");
        assert_eq!(body["metadata"]["evidence_kind"], "execution_trace");
        assert_eq!(body["metadata"]["gestalt_kind"], "execution");
        handle.abort();

        // save_config -> kind=document, gestalt_kind=config
        let (url, rx, handle) = spawn_capturing_json(200, ok_resp.to_string()).await;
        let client = XavierClient::new(url, "tok".into()).unwrap();
        client
            .save_config("cfg body", "gestalt/config/1")
            .await
            .unwrap();
        let body = rx.await.unwrap();
        assert!(body.get("kind").is_none());
        assert_eq!(body["metadata"]["kind"], "document");
        assert!(body["metadata"].get("evidence_kind").is_none());
        assert_eq!(body["metadata"]["gestalt_kind"], "config");
        handle.abort();

        // add with insight -> kind=semantic, evidence_kind=summary_fact, gestalt_kind=insight
        let (url, rx, handle) = spawn_capturing_json(200, ok_resp.to_string()).await;
        let client = XavierClient::new(url, "tok".into()).unwrap();
        client
            .add(
                "daily synthesis",
                "gestalt/thinking/2026-12-27",
                "insight",
                serde_json::json!({"source": "thinking-loop"}),
            )
            .await
            .unwrap();
        let body = rx.await.unwrap();
        assert!(body.get("kind").is_none());
        assert_eq!(body["metadata"]["kind"], "semantic");
        assert_eq!(body["metadata"]["evidence_kind"], "summary_fact");
        assert_eq!(body["metadata"]["gestalt_kind"], "insight");
        assert_eq!(body["metadata"]["source"], "thinking-loop");
        handle.abort();
    }

    #[test]
    fn test_enrich_metadata_does_not_overwrite_caller_keys() {
        let caller = serde_json::json!({
            "kind": "fact",
            "evidence_kind": "fact_atom",
            "gestalt_kind": "custom_label",
            "extra": 42
        });
        let enriched = enrich_metadata(caller, "insight");
        assert_eq!(enriched["kind"], "fact");
        assert_eq!(enriched["evidence_kind"], "fact_atom");
        assert_eq!(enriched["gestalt_kind"], "custom_label");
        assert_eq!(enriched["extra"], 42);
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

    #[test]
    fn test_search_response_deserializes_xavier_full_snippet_and_ids_fixtures() {
        // full mode: omits `count`, `score`, `snippet`; path comes from `user_id` (nullable).
        let full_json = r#"{"status":"ok","degraded":false,"results":[
            {"id":"f1","memory":"Use Tantivy","user_id":"gestalt/decision/dec-1","metadata":{"title":"BM25"},"embedding_status":"indexed"},
            {"id":"f2","memory":"Unpathed","user_id":null,"metadata":{},"embedding_status":"pending"}
        ]}"#;
        let full: SearchResponse = serde_json::from_str(full_json).unwrap();
        assert_eq!(
            (full.count, full.effective_count(), full.results.len()),
            (0, 2, 2)
        );
        assert_eq!(full.results[0].path, "gestalt/decision/dec-1");
        assert_eq!(full.results[0].text(), "Use Tantivy");
        assert_eq!(full.results[0].score, 0.0);
        assert_eq!(full.results[0].metadata["title"], "BM25");
        assert_eq!(full.results[1].path, "");

        // snippet mode: includes `count`, `path`, `snippet`, `score`; omits `memory` and `metadata`.
        let snippet_json = r#"{"count":1,"workspace_id":"default","mode":"snippet","degraded":false,"results":[
            {"id":"s1","snippet":"Hybrid excerpt","score":0.875,"path":"gestalt/run/run-42","kind":"run_result"}
        ]}"#;
        let snip: SearchResponse = serde_json::from_str(snippet_json).unwrap();
        assert_eq!((snip.count, snip.effective_count()), (1, 1));
        assert_eq!(snip.results[0].path, "gestalt/run/run-42");
        assert_eq!(snip.results[0].content, "");
        assert_eq!(snip.results[0].text(), "Hybrid excerpt");
        assert!((snip.results[0].score - 0.875).abs() < 1e-6);
        assert!(snip.results[0].metadata.is_null());

        // ids mode: omits `count`, `memory`, `snippet`, `metadata`.
        let ids_json = r#"{"status":"ok","degraded":false,"results":[{"id":"i1","score":0.64,"path":"gestalt/plan/p7"}]}"#;
        let ids: SearchResponse = serde_json::from_str(ids_json).unwrap();
        assert_eq!((ids.count, ids.effective_count()), (0, 1));
        assert_eq!(ids.results[0].path, "gestalt/plan/p7");
        assert!((ids.results[0].score - 0.64).abs() < 1e-6);
        assert_eq!(
            (
                ids.results[0].content.as_str(),
                ids.results[0].snippet.as_str()
            ),
            ("", "")
        );
    }

    #[tokio::test]
    async fn test_search_effective_count_errors_and_search_context_snippet_mode() {
        let full_body = r#"{"status":"ok","results":[{"id":"m1","memory":"hello","user_id":"gestalt/decision/1","metadata":{}}]}"#;
        let (url, rx, handle) = spawn_capturing_json(200, full_body.to_string()).await;
        let client = XavierClient::new(url, "tok".into()).unwrap();
        let resp = client.search("hello", 5, "full").await.unwrap();
        assert_eq!((resp.count, resp.effective_count()), (1, 1));
        assert_eq!(resp.results[0].path, "gestalt/decision/1");
        assert_eq!(rx.await.unwrap()["mode"], "full");
        handle.abort();

        // Malformed JSON and non-2xx HTTP status must remain errors.
        let (url, handle) = spawn_single_json(200, "{not valid json".to_string()).await;
        assert!(XavierClient::new(url, "tok".into())
            .unwrap()
            .search("hello", 5, "full")
            .await
            .is_err());
        handle.abort();

        let (url, handle) = spawn_single_json(500, r#"{"error":"boom"}"#.to_string()).await;
        assert!(XavierClient::new(url, "tok".into())
            .unwrap()
            .search("hello", 5, "snippet")
            .await
            .is_err());
        handle.abort();

        // search_context requests `snippet` mode and falls back to `content` when `snippet` is empty.
        let snippet_body = r#"{"count":2,"mode":"snippet","results":[
            {"id":"s1","snippet":"Snippet one","score":0.91,"path":"gestalt/run/1"},
            {"id":"s2","memory":"Fallback full content","user_id":"gestalt/run/2","metadata":{}}
        ]}"#;
        let (url, rx, handle) = spawn_capturing_json(200, snippet_body.to_string()).await;
        let texts = XavierClient::new(url, "tok".into())
            .unwrap()
            .search_context("ranking", 5)
            .await;
        assert_eq!(texts, vec!["Snippet one", "Fallback full content"]);
        assert_eq!(rx.await.unwrap()["mode"], "snippet");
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
