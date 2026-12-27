//! Event Bus & WebSocket Auth + Shadow Snippet Redaction (`FEAT-GT-020`, `FEAT-GT-035`).
//!
//! - Protects HTTP `:8081` (`Authorization: Bearer <token>` / `x-gestalt-token`)
//!   and WebSocket `:3001` upgrades using constant-time token comparison.
//! - Automatically enforces auth whenever bound outside loopback (`127.0.0.1` / `::1`).
//! - Redacts common secret/token patterns from 240-char shadow log snippets before
//!   they enter `StateDb` or `XavierEventSink`.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BusSecurityConfig {
    #[serde(default = "default_bind_host")]
    pub bind_host: String,
    #[serde(default = "default_token_env")]
    pub token_env_var: String,
    /// When true and bound strictly to loopback, allows local shadow collectors without token
    /// if `token_env_var` is unset. Ignored (forced false) when bound to non-loopback hosts.
    #[serde(default = "default_true")]
    pub allow_localhost_unauthenticated: bool,
    #[serde(default = "default_true")]
    pub redact_shadow_snippets: bool,
}

fn default_bind_host() -> String {
    "127.0.0.1".to_string()
}
fn default_token_env() -> String {
    "GESTALT_BUS_TOKEN".to_string()
}
fn default_true() -> bool {
    true
}

impl Default for BusSecurityConfig {
    fn default() -> Self {
        Self {
            bind_host: default_bind_host(),
            token_env_var: default_token_env(),
            allow_localhost_unauthenticated: true,
            redact_shadow_snippets: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthOutcome {
    Allowed,
    Unauthorized,
    MisconfiguredMissingToken,
}

impl BusSecurityConfig {
    pub fn load_from_repo(repo_root: &Path) -> Result<Self, String> {
        let path = repo_root.join(".gestalt").join("bus-security.toml");
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path)
            .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
        toml::from_str(&raw).map_err(|e| format!("Invalid TOML in {}: {e}", path.display()))
    }

    pub fn is_loopback_bind(&self) -> bool {
        matches!(self.bind_host.trim(), "127.0.0.1" | "::1" | "localhost")
    }

    /// Resolves the bus token from `[self.token_env_var, "GESTALT_API_TOKEN"]`
    /// using the provided lookup function, trimming whitespace and skipping blank values.
    pub fn resolve_token_with<F>(&self, mut lookup: F) -> Option<String>
    where
        F: FnMut(&str) -> Option<String>,
    {
        [self.token_env_var.as_str(), "GESTALT_API_TOKEN"]
            .iter()
            .filter_map(|k| lookup(k))
            .map(|t| t.trim().to_string())
            .find(|t| !t.is_empty())
    }

    /// Resolves the bus token from the process environment using
    /// `[self.token_env_var, "GESTALT_API_TOKEN"]`, trimming whitespace and skipping blank values.
    pub fn resolve_token(&self) -> Option<String> {
        self.resolve_token_with(|k| std::env::var(k).ok())
    }

    /// Evaluates whether an incoming HTTP or WebSocket request is authorized.
    pub fn authorize(
        &self,
        configured_token: Option<&str>,
        presented_token: Option<&str>,
    ) -> AuthOutcome {
        let expected = configured_token.map(str::trim).filter(|s| !s.is_empty());

        if !self.is_loopback_bind() && expected.is_none() {
            return AuthOutcome::MisconfiguredMissingToken;
        }

        match expected {
            None => {
                if self.is_loopback_bind() && self.allow_localhost_unauthenticated {
                    AuthOutcome::Allowed
                } else {
                    AuthOutcome::MisconfiguredMissingToken
                }
            },
            Some(secret) => match presented_token.map(str::trim).filter(|s| !s.is_empty()) {
                Some(candidate) if constant_time_eq(secret.as_bytes(), candidate.as_bytes()) => {
                    AuthOutcome::Allowed
                },
                _ => AuthOutcome::Unauthorized,
            },
        }
    }
}

/// `.gestalt/bus-security.toml` (cwd), loaded once; defaults when absent/invalid.
pub fn cached_bus_security() -> &'static BusSecurityConfig {
    static CFG: OnceLock<BusSecurityConfig> = OnceLock::new();
    CFG.get_or_init(|| {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        BusSecurityConfig::load_from_repo(&cwd).unwrap_or_else(|e| {
            tracing::warn!("bus-security.toml ignored, using defaults: {e}");
            BusSecurityConfig::default()
        })
    })
}

/// Bus token: `<token_env_var>` (default `GESTALT_BUS_TOKEN`), falling back to
/// the legacy `GESTALT_API_TOKEN`.
pub fn configured_bus_token() -> Option<String> {
    cached_bus_security().resolve_token()
}

/// Formats an `Authorization` header value (`Bearer <token>`) after trimming
/// whitespace and rejecting empty/blank tokens.
pub fn format_bearer_header(token: Option<&str>) -> Option<String> {
    token
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| format!("Bearer {t}"))
}

/// Extracts bearer token from `Authorization: Bearer <token>` or raw header value.
pub fn extract_bearer_token(header_value: &str) -> Option<&str> {
    let trimmed = header_value.trim();
    if let Some(rest) = trimmed
        .strip_prefix("Bearer ")
        .or_else(|| trimmed.strip_prefix("bearer "))
    {
        let tok = rest.trim();
        if !tok.is_empty() {
            return Some(tok);
        }
    }
    None
}

/// Constant-time byte slice equality to avoid timing side channels.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Redacts common API keys, tokens, and credentials from shadow log snippets
/// before forwarding to `StateDb` or `XavierEventSink`.
pub fn redact_sensitive_snippet(input: &str) -> String {
    let prefixes = [
        "sk-",
        "ghp_",
        "gho_",
        "github_pat_",
        "AIza",
        "AKIA",
        "xoxb-",
        "xoxp-",
        "eyJ",
    ];
    let mut out = Vec::new();
    let mut redact_next = false;

    for token in input.split_whitespace() {
        // `Authorization: Bearer <tok>`: keep the scheme word, redact what follows it.
        if redact_next && token.eq_ignore_ascii_case("bearer") {
            out.push(token.to_string());
            continue;
        }
        if redact_next {
            out.push("[REDACTED]".to_string());
            redact_next = false;
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if lower == "bearer" || lower == "token" || lower == "authorization:" {
            out.push(token.to_string());
            redact_next = true;
            continue;
        }
        if let Some((k, v)) = token.split_once('=') {
            let kl = k.to_ascii_lowercase();
            if (kl.contains("token")
                || kl.contains("secret")
                || kl.contains("key")
                || kl.contains("pass"))
                && !v.is_empty()
            {
                out.push(format!("{k}=[REDACTED]"));
                continue;
            }
        }
        if prefixes.iter().any(|p| token.starts_with(p)) && token.len() >= 12 {
            out.push("[REDACTED]".to_string());
            continue;
        }
        out.push(token.to_string());
    }
    out.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_auth_on_non_loopback_and_validates_token() {
        let remote = BusSecurityConfig {
            bind_host: "0.0.0.0".to_string(),
            ..Default::default()
        };
        assert_eq!(
            remote.authorize(None, None),
            AuthOutcome::MisconfiguredMissingToken
        );
        assert_eq!(
            remote.authorize(Some("secret-123"), Some("wrong")),
            AuthOutcome::Unauthorized
        );
        assert_eq!(
            remote.authorize(Some("secret-123"), Some("secret-123")),
            AuthOutcome::Allowed
        );
    }

    #[test]
    fn allows_loopback_without_token_only_when_configured() {
        let local = BusSecurityConfig::default();
        assert_eq!(local.authorize(None, None), AuthOutcome::Allowed);
        assert_eq!(
            local.authorize(Some("secret-123"), None),
            AuthOutcome::Unauthorized
        );
    }

    #[test]
    fn redacts_api_keys_and_bearer_tokens() {
        let raw = "curl -H Authorization: Bearer supersecret123 OPENAI_API_KEY=sk-1234567890abcdef ghp_abcdef1234567890";
        let clean = redact_sensitive_snippet(raw);
        assert!(!clean.contains("supersecret123"));
        assert!(!clean.contains("sk-1234567890abcdef"));
        assert!(!clean.contains("ghp_abcdef1234567890"));
        assert!(clean.contains("[REDACTED]"));
    }

    #[test]
    fn resolve_token_uses_custom_env_var_and_falls_back_to_api_token() {
        let cfg = BusSecurityConfig {
            token_env_var: "CUSTOM_GESTALT_TOKEN".to_string(),
            ..Default::default()
        };

        // Custom env var takes precedence and is trimmed.
        let tok = cfg.resolve_token_with(|k| match k {
            "CUSTOM_GESTALT_TOKEN" => Some("  custom-secret  ".to_string()),
            "GESTALT_API_TOKEN" => Some("legacy-secret".to_string()),
            _ => None,
        });
        assert_eq!(tok.as_deref(), Some("custom-secret"));

        // Blank custom env var falls back to GESTALT_API_TOKEN (trimmed).
        let tok = cfg.resolve_token_with(|k| match k {
            "CUSTOM_GESTALT_TOKEN" => Some("   \t ".to_string()),
            "GESTALT_API_TOKEN" => Some("  legacy-secret\n".to_string()),
            _ => None,
        });
        assert_eq!(tok.as_deref(), Some("legacy-secret"));

        // Missing or blank in both returns None.
        let tok = cfg.resolve_token_with(|k| match k {
            "CUSTOM_GESTALT_TOKEN" => Some("".to_string()),
            "GESTALT_API_TOKEN" => Some("   ".to_string()),
            _ => None,
        });
        assert_eq!(tok, None);
    }

    #[test]
    fn format_bearer_header_trims_and_rejects_blank_tokens() {
        assert_eq!(
            format_bearer_header(Some("secret-123")).as_deref(),
            Some("Bearer secret-123")
        );
        assert_eq!(
            format_bearer_header(Some("  secret-123 \t\n")).as_deref(),
            Some("Bearer secret-123")
        );
        assert_eq!(format_bearer_header(None), None);
        assert_eq!(format_bearer_header(Some("")), None);
        assert_eq!(format_bearer_header(Some("   \t\n ")), None);
    }
}
