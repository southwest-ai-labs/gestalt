//! Hardened HTTP transport for the Gestalt MCP server.
//!
//! Enforces:
//! - Bearer token authentication (`Authorization: Bearer <token>` or `x-gestalt-token`)
//!   with constant-time comparison against `GESTALT_MCP_TOKEN` / `GESTALT_API_TOKEN`.
//! - Fail-closed startup validation requiring a strong token (>= 32 chars) for
//!   non-loopback bind addresses (e.g. `0.0.0.0:8080`).
//! - Strict `Origin` header validation (rejecting untrusted cross-origin requests
//!   with HTTP 403 and never emitting wildcard `Access-Control-Allow-Origin: *`).

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    AUTHORIZATION, ORIGIN, VARY,
};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use mcp_protocol_sdk::protocol::types::{
    JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
};
use mcp_protocol_sdk::server::McpServer;
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;
use tracing::{error, info, warn};

/// Minimum token length required when binding to a non-loopback interface.
pub const MIN_NON_LOOPBACK_TOKEN_LEN: usize = 32;

/// Maximum JSON request body size accepted by the MCP HTTP server (2 MiB).
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

/// Configuration for the hardened MCP HTTP server.
#[derive(Debug, Clone)]
pub struct McpHttpConfig {
    /// Expected bearer token for authenticating `/mcp*` endpoints.
    /// When `None`, `/mcp*` endpoints fail closed with HTTP 401.
    pub auth_token: Option<String>,
    /// Explicit list of allowed `Origin` header values (from `GESTALT_MCP_ALLOWED_ORIGINS`).
    /// When `None`, only strict loopback origins (`localhost`, `127.0.0.0/8`, `[::1]`) are allowed.
    pub allowed_origins: Option<Vec<String>>,
}

impl McpHttpConfig {
    /// Load HTTP security configuration from process environment variables:
    /// - `GESTALT_MCP_TOKEN` (falls back to `GESTALT_API_TOKEN`)
    /// - `GESTALT_MCP_ALLOWED_ORIGINS` (optional comma-separated list of exact origins)
    pub fn from_env() -> Self {
        Self {
            auth_token: configured_mcp_token(),
            allowed_origins: configured_allowed_origins(),
        }
    }
}

#[derive(Clone)]
struct McpHttpState {
    server: Arc<Mutex<McpServer>>,
    config: Arc<McpHttpConfig>,
}

/// Reads the MCP bearer token from `GESTALT_MCP_TOKEN`, falling back to `GESTALT_API_TOKEN`.
pub fn configured_mcp_token() -> Option<String> {
    ["GESTALT_MCP_TOKEN", "GESTALT_API_TOKEN"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|t| t.trim().to_string())
        .find(|t| !t.is_empty())
}

/// Reads optional explicit allowed origins from `GESTALT_MCP_ALLOWED_ORIGINS`.
pub fn configured_allowed_origins() -> Option<Vec<String>> {
    std::env::var("GESTALT_MCP_ALLOWED_ORIGINS")
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty() && s != "*")
                .collect()
        })
}

/// Returns true if a bind address (such as `127.0.0.1:3000`, `[::1]:3000`, or `localhost:3000`)
/// resolves strictly to a loopback host.
pub fn is_loopback_bind(bind: &str) -> bool {
    let trimmed = bind.trim();
    if let Ok(sock_addr) = trimmed.parse::<SocketAddr>() {
        return sock_addr.ip().is_loopback();
    }

    let host = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else if let Some((h, _port)) = trimmed.rsplit_once(':') {
        h
    } else {
        trimmed
    };

    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }

    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Enforces that non-loopback bindings have a strong configured token (>= 32 chars).
pub fn validate_bind_and_token(bind: &str, token: Option<&str>) -> anyhow::Result<()> {
    if !is_loopback_bind(bind) {
        let len = token.map(|t| t.trim().len()).unwrap_or(0);
        if len < MIN_NON_LOOPBACK_TOKEN_LEN {
            anyhow::bail!(
                "Refusing to bind gestalt_mcp to non-loopback address '{}' without a strong \
                 GESTALT_MCP_TOKEN or GESTALT_API_TOKEN (must be at least {} characters, got {})",
                bind,
                MIN_NON_LOOPBACK_TOKEN_LEN,
                len
            );
        }
    }
    Ok(())
}

/// Constant-time string comparison using `subtle::ConstantTimeEq`.
pub fn constant_time_eq_str(a: &str, b: &str) -> bool {
    let a_bytes = a.as_bytes();
    let b_bytes = b.as_bytes();
    if a_bytes.len() != b_bytes.len() {
        return false;
    }
    a_bytes.ct_eq(b_bytes).into()
}

/// Extracts a bearer token from an `Authorization: Bearer <token>` header value.
pub fn extract_bearer_token(header_value: &str) -> Option<&str> {
    let trimmed = header_value.trim();
    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
        let tok = trimmed[7..].trim();
        if !tok.is_empty() {
            return Some(tok);
        }
    }
    None
}

/// Validates whether an `Origin` header value is permitted.
///
/// - When `allowed_origins` is `Some(list)`, requires an exact match in `list` (wildcard `*` is never accepted).
/// - When `allowed_origins` is `None`, permits only strict loopback origins (`http://` or `https://`
///   with host `localhost`, loopback IPv4, or `[::1]` and an optional valid port, with no path/query/userinfo).
pub fn is_allowed_origin(origin: &str, allowed_origins: Option<&[String]>) -> bool {
    let origin = origin.trim();
    if origin.is_empty() || origin == "*" || origin.eq_ignore_ascii_case("null") {
        return false;
    }

    if let Some(list) = allowed_origins {
        return list
            .iter()
            .any(|allowed| allowed != "*" && allowed == origin);
    }

    is_loopback_origin(origin)
}

fn is_loopback_origin(origin: &str) -> bool {
    let rest = if let Some(r) = origin.strip_prefix("http://") {
        r
    } else if let Some(r) = origin.strip_prefix("https://") {
        r
    } else {
        return false;
    };

    // Disallow path, query, fragment, userinfo, or whitespace
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('@')
        || rest.chars().any(char::is_whitespace)
    {
        return false;
    }

    let (host, port_opt) = if let Some(after_open) = rest.strip_prefix('[') {
        let Some((ipv6, remainder)) = after_open.split_once(']') else {
            return false;
        };
        if remainder.is_empty() {
            (ipv6, None)
        } else if let Some(port_str) = remainder.strip_prefix(':') {
            (ipv6, Some(port_str))
        } else {
            return false;
        }
    } else if let Some((h, port_str)) = rest.split_once(':') {
        (h, Some(port_str))
    } else {
        (rest, None)
    };

    if let Some(port_str) = port_opt {
        if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if port_str.parse::<u16>().ok().filter(|&p| p > 0).is_none() {
            return false;
        }
    }

    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }

    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Middleware enforcing strict `Origin` validation and restrictive CORS (no wildcard `*`).
async fn origin_middleware(
    State(state): State<McpHttpState>,
    req: Request,
    next: Next,
) -> Response {
    let origin_header = req.headers().get(ORIGIN);
    let validated_origin: Option<HeaderValue> = match origin_header {
        None => None,
        Some(raw) => match raw.to_str() {
            Ok(origin_str)
                if is_allowed_origin(origin_str, state.config.allowed_origins.as_deref()) =>
            {
                HeaderValue::from_str(origin_str.trim()).ok()
            },
            _ => {
                warn!("Rejected HTTP request with disallowed Origin header");
                return (
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({
                        "error": "Forbidden",
                        "message": "Origin not allowed"
                    })),
                )
                    .into_response();
            },
        },
    };

    // Handle CORS preflight without forwarding to route handlers
    if req.method() == Method::OPTIONS {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        if let Some(origin_val) = validated_origin {
            let headers = resp.headers_mut();
            headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin_val);
            headers.insert(VARY, HeaderValue::from_static("Origin"));
            headers.insert(
                ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, POST, OPTIONS"),
            );
            headers.insert(
                ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("Authorization, Content-Type, X-Gestalt-Token"),
            );
        }
        return resp;
    }

    let mut resp = next.run(req).await;
    if let Some(origin_val) = validated_origin {
        let headers = resp.headers_mut();
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin_val);
        headers.insert(VARY, HeaderValue::from_static("Origin"));
    }
    resp
}

/// Middleware enforcing constant-time Bearer token authentication on `/mcp*` endpoints.
async fn auth_middleware(State(state): State<McpHttpState>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let is_protected = path == "/mcp" || path.starts_with("/mcp/");

    if is_protected {
        let expected = state
            .config
            .auth_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let Some(expected_token) = expected else {
            return (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({
                    "error": "Unauthorized",
                    "message": "MCP authentication token is not configured; set GESTALT_MCP_TOKEN or GESTALT_API_TOKEN"
                })),
            )
                .into_response();
        };

        let headers = req.headers();
        let presented = headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(extract_bearer_token)
            .or_else(|| {
                headers
                    .get("x-gestalt-token")
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });

        match presented {
            Some(candidate) if constant_time_eq_str(expected_token, candidate) => {},
            _ => {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(serde_json::json!({
                        "error": "Unauthorized",
                        "message": "Invalid or missing Bearer token"
                    })),
                )
                    .into_response();
            },
        }
    }

    next.run(req).await
}

/// Build the hardened Axum router for the MCP HTTP transport.
pub fn build_http_router(server: Arc<Mutex<McpServer>>, config: McpHttpConfig) -> Router {
    let state = McpHttpState {
        server,
        config: Arc::new(config),
    };

    Router::new()
        .route("/mcp", post(handle_mcp_request))
        .route("/mcp/notify", post(handle_mcp_notification))
        .route("/mcp/events", get(handle_sse_events))
        .route("/health", get(handle_health_check))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            origin_middleware,
        ))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

/// Start the hardened MCP HTTP server on `bind` until Ctrl+C.
pub async fn serve_http(
    bind: &str,
    server: Arc<Mutex<McpServer>>,
    config: McpHttpConfig,
) -> anyhow::Result<()> {
    validate_bind_and_token(bind, config.auth_token.as_deref())?;

    if config.auth_token.is_none() {
        warn!(
            "GESTALT_MCP_TOKEN / GESTALT_API_TOKEN is not set; all /mcp requests will return 401 Unauthorized"
        );
    }

    let app = build_http_router(server, config);
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to bind HTTP server to '{}': {}", bind, e))?;

    info!("Server started, listening on http://{}", bind);
    println!("   Listening on: http://{}", bind);

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
            info!("Shutting down on Ctrl+C");
            println!("\nShutting down...");
        })
        .await?;

    Ok(())
}

async fn handle_mcp_request(
    State(state): State<McpHttpState>,
    Json(request): Json<JsonRpcRequest>,
) -> Json<JsonRpcMessage> {
    let request_id = request.id.clone();
    let server_guard = state.server.lock().await;
    let response = server_guard
        .handle_request(request)
        .await
        .unwrap_or_else(|e| {
            error!("Error handling HTTP MCP request: {}", e);
            JsonRpcResponse {
                jsonrpc: "2.0".to_string(),
                id: request_id,
                result: Some(serde_json::json!({
                    "error": {
                        "code": -32603,
                        "message": e.to_string()
                    }
                })),
            }
        });

    Json(JsonRpcMessage::Response(response))
}

async fn handle_mcp_notification(Json(_notification): Json<JsonRpcNotification>) -> StatusCode {
    StatusCode::OK
}

async fn handle_sse_events() -> StatusCode {
    StatusCode::NOT_IMPLEMENTED
}

async fn handle_health_check() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "status": "healthy",
        "transport": "http"
    }))
}
