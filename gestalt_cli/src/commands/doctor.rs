use crate::commands::doctor_nix::check_nixos_environment;
use gestalt_core::application::agent::presets::{
    format_preset_availability, probe_presets, PresetAvailability,
};
use gestalt_core::application::agent::registry::AgentRegistry;
use gestalt_core::application::agent::xavier::XavierClient;
use gestalt_router::run_state::StateDb;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

const DEFAULT_BUS_ENDPOINT: &str = "http://127.0.0.1:8081";

/// Resolves the bus endpoint from `GESTALT_BUS_URL`, `GESTALT_BUS_ADDR`,
/// `.gestalt/collectors.toml`, or falls back to `http://127.0.0.1:8081`.
pub fn resolve_bus_endpoint(cwd: &Path) -> String {
    let env_url = std::env::var("GESTALT_BUS_URL").ok();
    let env_addr = std::env::var("GESTALT_BUS_ADDR").ok();
    resolve_bus_endpoint_from(env_url.as_deref(), env_addr.as_deref(), cwd)
}

pub fn resolve_bus_endpoint_from(
    env_bus_url: Option<&str>,
    env_bus_addr: Option<&str>,
    cwd: &Path,
) -> String {
    if let Some(url) = env_bus_url.map(str::trim).filter(|s| !s.is_empty()) {
        return url.to_string();
    }
    if let Some(addr) = env_bus_addr.map(str::trim).filter(|s| !s.is_empty()) {
        return addr.to_string();
    }
    let collectors_path = cwd.join(".gestalt").join("collectors.toml");
    if let Ok(raw) = std::fs::read_to_string(&collectors_path) {
        if let Ok(table) = toml::from_str::<toml::Value>(&raw) {
            if let Some(url) = table
                .get("bus_url")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return url.to_string();
            }
        }
    }
    DEFAULT_BUS_ENDPOINT.to_string()
}

/// Extracts `host:port` suitable for `ToSocketAddrs` from a URL or bare address.
pub fn extract_bus_host_port(endpoint: &str) -> String {
    let trimmed = endpoint.trim();
    let (default_port, without_scheme) = if let Some(rest) = trimmed.strip_prefix("https://") {
        (443, rest)
    } else if let Some(rest) = trimmed.strip_prefix("wss://") {
        (443, rest)
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        (8081, rest)
    } else if let Some(rest) = trimmed.strip_prefix("ws://") {
        (8081, rest)
    } else {
        (8081, trimmed)
    };

    let authority = without_scheme.split('/').next().unwrap_or(without_scheme);
    if authority.starts_with('[') {
        if authority.contains("]:") {
            authority.to_string()
        } else {
            format!("{authority}:{default_port}")
        }
    } else if authority.contains(':') {
        authority.to_string()
    } else {
        format!("{authority}:{default_port}")
    }
}

pub fn xavier_failure_hint(endpoint: &str) -> String {
    format!(
        "   Hint: Start Xavier with `xavier http` or set `XAVIER_URL` (or `XAVIER_HOST`/`XAVIER_PORT`) to a reachable endpoint (current: {endpoint})."
    )
}

pub fn statedb_failure_hint(db_path: &Path) -> String {
    let parent = db_path
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| ".".to_string());
    format!(
        "   Hint: Ensure '{parent}' exists and is writable, or repair/remove a corrupted state.db at '{}'.",
        db_path.display()
    )
}

pub fn registry_failure_hint(registry_path: &Path) -> String {
    format!(
        "   Hint: Create or fix '{}' (see agent-registry.toml in the repository root for valid TOML syntax).",
        registry_path.display()
    )
}

pub fn bus_failure_hint(endpoint: &str) -> String {
    format!(
        "   Hint: Start the event bus with `gestalt bus serve` or set GESTALT_BUS_URL to your running bus endpoint (current: {endpoint})."
    )
}

pub fn format_doctor_preset_lines(statuses: &[PresetAvailability]) -> Vec<String> {
    let ready_count = statuses.iter().filter(|s| s.is_ready()).count();
    let header = if ready_count > 0 {
        format!(
            "✅ Coding agent presets: {}/{} ready (run `gestalt agent list` for details)",
            ready_count,
            statuses.len()
        )
    } else {
        format!(
            "⚠️ Coding agent presets: 0/{} ready (install a CLI or set its API key; run `gestalt agent list`)",
            statuses.len()
        )
    };
    let mut lines = vec![header];
    for line in format_preset_availability(statuses).lines().skip(1) {
        lines.push(line.to_string());
    }
    lines
}

fn check_bus_tcp(endpoint: &str) -> Result<(), String> {
    let host_port = extract_bus_host_port(endpoint);
    let mut addrs = host_port
        .to_socket_addrs()
        .map_err(|e| format!("failed to resolve '{host_port}': {e}"))?;
    let Some(sock_addr) = addrs.next() else {
        return Err(format!("no socket addresses resolved for '{host_port}'"));
    };
    TcpStream::connect_timeout(&sock_addr, Duration::from_secs(2)).map_err(|e| e.to_string())?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct XavierDoctorCheck {
    healthy: bool,
    lines: Vec<String>,
}

async fn check_xavier_health(xavier_client: &XavierClient) -> XavierDoctorCheck {
    let endpoint = &xavier_client.endpoint;
    if let Err(e) = xavier_client.health().await {
        return XavierDoctorCheck {
            healthy: false,
            lines: vec![
                format!(
                    "❌ Xavier reachability: Unreachable (endpoint: {}): {}",
                    endpoint, e
                ),
                xavier_failure_hint(endpoint),
            ],
        };
    }

    match xavier_client.stats().await {
        Ok(stats) => XavierDoctorCheck {
            healthy: true,
            lines: vec![
                format!("✅ Xavier reachability: Healthy (endpoint: {})", endpoint),
                format!(
                    "✅ Xavier authentication: Authenticated (GET /v1/stats ok, {} memories)",
                    stats.total_memories
                ),
            ],
        },
        Err(e) => {
            let err_text = e.to_string();
            let is_auth = err_text.contains("AUTH_FAILED")
                || err_text.contains("401")
                || err_text.contains("403");
            if is_auth {
                XavierDoctorCheck {
                    healthy: false,
                    lines: vec![
                        format!("✅ Xavier reachability: Reachable (endpoint: {})", endpoint),
                        format!(
                            "❌ Xavier authentication: AUTH_FAILED (endpoint: {}): {}",
                            endpoint, err_text
                        ),
                        "   Hint: Export a matching `XAVIER_TOKEN` (e.g. `source .env && export XAVIER_TOKEN`) or restart `xavier http` with the same token configured for Gestalt.".to_string(),
                    ],
                }
            } else {
                XavierDoctorCheck {
                    healthy: false,
                    lines: vec![
                        format!("✅ Xavier reachability: Reachable (endpoint: {})", endpoint),
                        format!(
                            "❌ Xavier authentication: Failed (endpoint: {}): {}",
                            endpoint, err_text
                        ),
                        format!(
                            "   Hint: Check `xavier http` logs and verify `GET /v1/stats` is healthy on {}.",
                            endpoint
                        ),
                    ],
                }
            }
        },
    }
}

pub async fn run_doctor() {
    println!("🔍 Running Gestalt Doctor Environment Check...");
    println!("=============================================");
    let mut all_healthy = true;

    // 1. Xavier Reachability & Authentication Check
    let xavier_client = XavierClient::from_env();
    let xavier_check = check_xavier_health(&xavier_client).await;
    for line in &xavier_check.lines {
        println!("{}", line);
    }
    if !xavier_check.healthy {
        all_healthy = false;
    }

    // 2. StateDb Open Check
    let db_path = home::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".gestalt")
        .join("state.db");
    match StateDb::open(&db_path) {
        Ok(_) => {
            println!("✅ StateDb open: Success (path: {})", db_path.display());
        },
        Err(e) => {
            println!(
                "❌ StateDb open: Failed (path: {}): {}",
                db_path.display(),
                e
            );
            println!("{}", statedb_failure_hint(&db_path));
            all_healthy = false;
        },
    }

    // 3. Agent Registry Check
    let registry_path = AgentRegistry::resolve_path("agent-registry.toml");
    let loaded_registry = match AgentRegistry::load(&registry_path) {
        Ok(reg) => {
            println!(
                "✅ Agent registry parse: Success ({} agents loaded from {})",
                reg.agents.len(),
                registry_path.display()
            );
            Some(reg)
        },
        Err(e) => {
            println!(
                "❌ Agent registry parse: Failed to load (path: {}): {}",
                registry_path.display(),
                e
            );
            println!("{}", registry_failure_hint(&registry_path));
            all_healthy = false;
            None
        },
    };

    // 3b. Built-in Coding Agent Presets Readiness Check (advisory; never prints secret values)
    let preset_statuses = probe_presets(loaded_registry.as_ref());
    for line in format_doctor_preset_lines(&preset_statuses) {
        println!("{}", line);
    }

    // 4. Bus Serve Reachability Check
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let bus_endpoint = resolve_bus_endpoint(&cwd);
    match check_bus_tcp(&bus_endpoint) {
        Ok(()) => {
            println!(
                "✅ Bus serve reachability: Reachable (endpoint: {})",
                bus_endpoint
            );
        },
        Err(e) => {
            println!(
                "❌ Bus serve reachability: Unreachable (endpoint: {}): {}",
                bus_endpoint, e
            );
            println!("{}", bus_failure_hint(&bus_endpoint));
            all_healthy = false;
        },
    }

    // 5. NixOS / devShell Check
    let nix_check = check_nixos_environment();
    if nix_check.is_nixos {
        if nix_check.missing_vars.is_empty() {
            println!("✅ NixOS environment: Ready (required build vars are set)");
        } else {
            println!(
                "❌ NixOS environment: Missing required variables: {}",
                nix_check.missing_vars.join(", ")
            );
            println!("   Hint: Enter the devShell via `nix-shell` or `direnv allow` to populate OpenSSL and pkg-config variables.");
            all_healthy = false;
        }

        if nix_check.dev_shell_active {
            println!("✅ Nix devShell: Active");
        } else {
            println!("⚠️ Nix devShell: Not active. Some tooling might fail if executed outside of shell.nix.");
        }
    }

    println!("=============================================");
    if all_healthy {
        println!("Verdict: Healthy! All environment components are fully operational.");
        std::process::exit(0);
    } else {
        println!(
            "Verdict: Unhealthy! Some environment checks failed. Please review the ❌ items above."
        );
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn resolves_bus_endpoint_precedence() {
        let tmp = tempfile::tempdir().unwrap();
        let gestalt_dir = tmp.path().join(".gestalt");
        std::fs::create_dir_all(&gestalt_dir).unwrap();
        std::fs::write(
            gestalt_dir.join("collectors.toml"),
            "bus_url = \"http://127.0.0.1:9090\"\n",
        )
        .unwrap();

        // Explicit GESTALT_BUS_URL wins over GESTALT_BUS_ADDR and collectors.toml
        assert_eq!(
            resolve_bus_endpoint_from(
                Some("http://127.0.0.1:9111"),
                Some("127.0.0.1:9222"),
                tmp.path()
            ),
            "http://127.0.0.1:9111"
        );
        // GESTALT_BUS_ADDR wins over collectors.toml when GESTALT_BUS_URL is absent/empty
        assert_eq!(
            resolve_bus_endpoint_from(Some("  "), Some("127.0.0.1:9222"), tmp.path()),
            "127.0.0.1:9222"
        );
        // collectors.toml used when env vars are absent
        assert_eq!(
            resolve_bus_endpoint_from(None, None, tmp.path()),
            "http://127.0.0.1:9090"
        );
        // Default fallback when nothing is configured
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_bus_endpoint_from(None, None, empty.path()),
            "http://127.0.0.1:8081"
        );
    }

    #[test]
    fn extracts_host_port_variants() {
        assert_eq!(
            extract_bus_host_port("http://127.0.0.1:8081"),
            "127.0.0.1:8081"
        );
        assert_eq!(
            extract_bus_host_port("ws://127.0.0.1:9091/ws"),
            "127.0.0.1:9091"
        );
        assert_eq!(extract_bus_host_port("127.0.0.1:9092"), "127.0.0.1:9092");
        assert_eq!(extract_bus_host_port("localhost"), "localhost:8081");
        assert_eq!(
            extract_bus_host_port("https://bus.example.com/api"),
            "bus.example.com:443"
        );
    }

    #[test]
    fn failure_hints_contain_actionable_prefix() {
        assert!(xavier_failure_hint("http://127.0.0.1:8006").contains("Hint:"));
        assert!(statedb_failure_hint(Path::new("/tmp/.gestalt/state.db")).contains("Hint:"));
        assert!(registry_failure_hint(Path::new("agent-registry.toml")).contains("Hint:"));
        assert!(bus_failure_hint("http://127.0.0.1:8081").contains("Hint:"));
    }

    async fn spawn_mock_xavier(
        health_status: u16,
        stats_status: u16,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let (status, reason, body) = if req.starts_with("GET /health ") {
                    let r = if health_status == 200 {
                        "OK"
                    } else {
                        "Service Unavailable"
                    };
                    (health_status, r, r#"{"status":"ok"}"#)
                } else {
                    let (r, b) = match stats_status {
                        200 => (
                            "OK",
                            r#"{"status":"ok","version":"0.2.30","total_memories":7,"storage_bytes":512}"#,
                        ),
                        401 => ("Unauthorized", r#"{"error":"invalid token"}"#),
                        403 => ("Forbidden", r#"{"error":"forbidden"}"#),
                        _ => ("Internal Server Error", r#"{"error":"boom"}"#),
                    };
                    (stats_status, r, b)
                };
                let wire = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(wire.as_bytes()).await;
                let _ = socket.flush().await;
            }
        });
        (format!("http://{}", addr), handle)
    }

    #[tokio::test]
    async fn doctor_marks_xavier_healthy_when_health_and_stats_succeed() {
        let (url, handle) = spawn_mock_xavier(200, 200).await;
        let client = XavierClient::new(url, "valid-token".into()).unwrap();
        let report = check_xavier_health(&client).await;
        assert!(report.healthy, "expected healthy, got: {:?}", report.lines);
        let joined = report.lines.join("\n");
        assert!(
            joined.contains("Authenticated"),
            "unexpected output: {joined}"
        );
        handle.abort();
    }

    #[tokio::test]
    async fn doctor_marks_xavier_unhealthy_on_401_and_403_without_leaking_token() {
        let secret = "raw-secret-xavier-token-99999";
        for status in [401u16, 403u16] {
            let (url, handle) = spawn_mock_xavier(200, status).await;
            let client = XavierClient::new(url, secret.into()).unwrap();
            let report = check_xavier_health(&client).await;
            assert!(
                !report.healthy,
                "expected unhealthy for HTTP {status}, got: {:?}",
                report.lines
            );
            let joined = report.lines.join("\n");
            assert!(
                joined.contains("AUTH_FAILED"),
                "missing AUTH_FAILED: {joined}"
            );
            assert!(
                joined.contains("XAVIER_TOKEN"),
                "missing recovery hint: {joined}"
            );
            assert!(!joined.contains(secret), "raw token leaked: {joined}");
            handle.abort();
        }
    }

    #[tokio::test]
    async fn doctor_prints_recovery_hint_when_xavier_is_unreachable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let client = XavierClient::new(format!("http://127.0.0.1:{port}"), "tok".into()).unwrap();
        let report = check_xavier_health(&client).await;
        assert!(!report.healthy);
        let joined = report.lines.join("\n");
        assert!(
            joined.contains("Unreachable"),
            "unexpected output: {joined}"
        );
        assert!(
            joined.contains("xavier http"),
            "missing recovery hint: {joined}"
        );
    }

    #[test]
    fn doctor_formats_preset_availability_without_leaking_secrets() {
        let statuses = gestalt_core::application::agent::presets::probe_presets_with(
            None,
            |bin| {
                if bin == "claude" {
                    Some(std::path::PathBuf::from("/usr/local/bin/claude"))
                } else {
                    None
                }
            },
            |var| var == "ANTHROPIC_API_KEY",
        );

        let lines = format_doctor_preset_lines(&statuses);
        let joined = lines.join("\n");
        assert!(joined.contains("1/4 ready"), "unexpected header: {joined}");
        assert!(joined.contains("claude"));
        assert!(joined.contains("codex"));
        assert!(joined.contains("gemini"));
        assert!(joined.contains("opencode"));
        assert!(joined.contains("ANTHROPIC_API_KEY"));
    }
}
