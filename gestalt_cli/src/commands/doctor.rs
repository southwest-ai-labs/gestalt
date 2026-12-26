use crate::commands::doctor_nix::check_nixos_environment;
use gestalt_core::application::agent::registry::AgentRegistry;
use gestalt_core::application::agent::xavier::XavierClient;
use gestalt_router::run_state::StateDb;
use std::time::Duration;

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
                "   Hint: Start Xavier with `xavier http` or set `XAVIER_URL` (or `XAVIER_HOST`/`XAVIER_PORT`) to a reachable endpoint.".to_string(),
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
            all_healthy = false;
        },
    }

    // 3. Agent Registry Check
    let registry_path = AgentRegistry::resolve_path("agent-registry.toml");
    match AgentRegistry::load(&registry_path) {
        Ok(reg) => {
            println!(
                "✅ Agent registry parse: Success ({} agents loaded from {})",
                reg.agents.len(),
                registry_path.display()
            );
        },
        Err(e) => {
            println!(
                "❌ Agent registry parse: Failed to load (path: {}): {}",
                registry_path.display(),
                e
            );
            all_healthy = false;
        },
    }

    // 4. Bus Serve Reachability Check
    use std::net::TcpStream;
    match TcpStream::connect_timeout(&"127.0.0.1:8081".parse().unwrap(), Duration::from_secs(2)) {
        Ok(_) => {
            println!("✅ Bus serve reachability: Reachable (port 8081)");
        },
        Err(e) => {
            println!("❌ Bus serve reachability: Unreachable (port 8081): {}", e);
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
}
