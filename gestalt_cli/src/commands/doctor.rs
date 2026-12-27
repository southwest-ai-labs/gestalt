use crate::commands::doctor_nix::check_nixos_environment;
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
        "   Hint: Start the Xavier service or set XAVIER_URL to a reachable endpoint (current: {endpoint})."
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

pub async fn run_doctor() {
    println!("🔍 Running Gestalt Doctor Environment Check...");
    println!("=============================================");
    let mut all_healthy = true;

    // 1. Xavier Reachability Check
    let xavier_client = XavierClient::from_env();
    match xavier_client.health().await {
        Ok(_) => {
            println!(
                "✅ Xavier reachability: Healthy (endpoint: {})",
                xavier_client.endpoint
            );
        },
        Err(e) => {
            println!(
                "❌ Xavier reachability: Unreachable (endpoint: {}): {}",
                xavier_client.endpoint, e
            );
            println!("{}", xavier_failure_hint(&xavier_client.endpoint));
            all_healthy = false;
        },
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
            println!("{}", registry_failure_hint(&registry_path));
            all_healthy = false;
        },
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
}
