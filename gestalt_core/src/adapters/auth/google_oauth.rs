//! Google OAuth2 integration for Gemini authentication.
//!
//! Reuses tokens from `gemini-cli` (stored in ~/.gemini/oauth_creds.json)
//! instead of implementing our own OAuth flow.

use oauth2::{
    basic::BasicClient, ClientId, ClientSecret, EndpointNotSet, EndpointSet, RefreshToken,
    TokenResponse, TokenUrl,
};

type GoogleOAuthClient =
    BasicClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokio::fs;
use tracing::info;

/// Read a required OAuth credential from the environment.
///
/// There is deliberately no fallback to a bundled or placeholder credential:
/// callers must configure the variables explicitly or receive an error.
fn require_oauth_env_with<F>(name: &str, lookup: F) -> anyhow::Result<String>
where
    F: FnOnce(&str) -> Option<String>,
{
    let value = lookup(name).ok_or_else(|| {
        anyhow::anyhow!(
            "{name} is not set; configure it in the environment or .env file (no default OAuth credentials are bundled)"
        )
    })?;
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.starts_with("YOUR_") {
        anyhow::bail!(
            "{name} is empty or still contains a placeholder; configure a real OAuth client credential"
        );
    }
    Ok(trimmed.to_string())
}

fn require_oauth_env(name: &str) -> anyhow::Result<String> {
    require_oauth_env_with(name, |key| std::env::var(key).ok())
}

/// Get OAuth Client ID from environment variable.
/// Set GOOGLE_OAUTH_CLIENT_ID in your environment or .env file.
pub(crate) fn require_oauth_client_id() -> anyhow::Result<String> {
    require_oauth_env("GOOGLE_OAUTH_CLIENT_ID")
}

/// Get OAuth Client Secret from environment variable.
/// Set GOOGLE_OAUTH_CLIENT_SECRET in your environment or .env file.
pub(crate) fn require_oauth_client_secret() -> anyhow::Result<String> {
    require_oauth_env("GOOGLE_OAUTH_CLIENT_SECRET")
}

/// Token structure matching gemini-cli's oauth_creds.json format.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeminiCliToken {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expiry_date: Option<i64>, // Unix timestamp in milliseconds
    pub scope: Option<String>,
    pub token_type: Option<String>,
    pub id_token: Option<String>,
}

/// Get the path to gemini-cli's cached credentials file.
fn get_gemini_cli_credentials_path() -> PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(".gemini").join("oauth_creds.json")
}

/// Load cached credentials from gemini-cli.
pub async fn load_cached_credentials() -> Option<GeminiCliToken> {
    let path = get_gemini_cli_credentials_path();
    if let Ok(content) = fs::read_to_string(&path).await {
        match serde_json::from_str(&content) {
            Ok(token) => {
                info!("Loaded Gemini CLI credentials from {:?}", path);
                Some(token)
            },
            Err(e) => {
                tracing::warn!("Failed to parse gemini-cli credentials: {}", e);
                None
            },
        }
    } else {
        None
    }
}

/// Save credentials back to gemini-cli's file.
pub async fn save_credentials(token: &GeminiCliToken) -> anyhow::Result<()> {
    let path = get_gemini_cli_credentials_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }
    let content = serde_json::to_string_pretty(token)?;
    fs::write(&path, content).await?;
    info!("Saved OAuth credentials to {:?}", path);
    Ok(())
}

/// Clear cached credentials (not typically needed since we share with gemini-cli).
pub async fn clear_credentials() -> anyhow::Result<()> {
    let path = get_gemini_cli_credentials_path();
    if path.exists() {
        fs::remove_file(&path).await?;
        info!("Cleared cached OAuth credentials");
    }
    Ok(())
}

/// Build the OAuth2 client for token refresh.
fn build_oauth_client() -> anyhow::Result<GoogleOAuthClient> {
    let client_id = require_oauth_client_id()?;
    let client_secret = require_oauth_client_secret()?;
    Ok(BasicClient::new(ClientId::new(client_id))
        .set_client_secret(ClientSecret::new(client_secret))
        .set_auth_uri(
            oauth2::AuthUrl::new("https://accounts.google.com/o/oauth2/v2/auth".to_string())
                .unwrap(),
        )
        .set_token_uri(TokenUrl::new("https://oauth2.googleapis.com/token".to_string()).unwrap()))
}

/// Refresh the access token using the refresh token.
pub async fn refresh_access_token(refresh_token: &str) -> anyhow::Result<GeminiCliToken> {
    let client = build_oauth_client()?;

    // No redirects on the token request (oauth2 5 guidance, avoids SSRF).
    let http_client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let token_result = client
        .exchange_refresh_token(&RefreshToken::new(refresh_token.to_string()))
        .request_async(&http_client)
        .await?;

    let new_token = GeminiCliToken {
        access_token: token_result.access_token().secret().clone(),
        refresh_token: token_result
            .refresh_token()
            .map(|t| t.secret().clone())
            .or_else(|| Some(refresh_token.to_string())), // Keep old refresh token if not returned
        expiry_date: token_result
            .expires_in()
            .map(|d| chrono::Utc::now().timestamp_millis() + (d.as_secs() as i64 * 1000)),
        scope: None,
        token_type: Some("Bearer".to_string()),
        id_token: None,
    };

    save_credentials(&new_token).await?;
    info!("Refreshed access token successfully");

    Ok(new_token)
}

/// Get a valid access token, refreshing if necessary.
pub async fn get_valid_access_token() -> anyhow::Result<String> {
    let cached = load_cached_credentials().await.ok_or_else(|| {
        anyhow::anyhow!("No Gemini CLI credentials found. Run `gemini` CLI to login first.")
    })?;

    // Check if token is expired (expiry_date is in milliseconds)
    if let Some(expiry_date) = cached.expiry_date {
        let now = chrono::Utc::now().timestamp_millis();
        if now >= expiry_date - 60_000 {
            // Refresh 60 seconds before expiry
            if let Some(refresh_token) = &cached.refresh_token {
                info!("Access token expired, refreshing...");
                let new_token = refresh_access_token(refresh_token).await?;
                return Ok(new_token.access_token);
            } else {
                anyhow::bail!(
                    "Token expired and no refresh token available. Run `gemini` CLI again."
                );
            }
        }
    }

    Ok(cached.access_token)
}

/// Check if gemini-cli credentials exist.
pub async fn has_gemini_cli_credentials() -> bool {
    load_cached_credentials().await.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_oauth_env_errors_when_missing() {
        let err = require_oauth_env_with("GOOGLE_OAUTH_CLIENT_ID", |_| None)
            .expect_err("missing credentials must return an explicit error");
        let message = err.to_string();
        assert!(message.contains("GOOGLE_OAUTH_CLIENT_ID"));
        assert!(message.contains("not set"));
    }

    #[test]
    fn require_oauth_env_rejects_empty_and_placeholder_values() {
        assert!(
            require_oauth_env_with("GOOGLE_OAUTH_CLIENT_ID", |_| Some("   ".to_string())).is_err()
        );
        assert!(require_oauth_env_with("GOOGLE_OAUTH_CLIENT_ID", |_| {
            Some("YOUR_CLIENT_ID".to_string())
        })
        .is_err());
    }

    #[test]
    fn require_oauth_env_accepts_explicit_value() {
        let value = require_oauth_env_with("GOOGLE_OAUTH_CLIENT_ID", |_| {
            Some(" explicit-client-id.apps.googleusercontent.com ".to_string())
        })
        .expect("explicit credentials must be accepted");
        assert_eq!(value, "explicit-client-id.apps.googleusercontent.com");
    }

    #[test]
    fn require_oauth_env_reads_explicit_environment_variable() {
        let key = "GESTALT_F01_TEST_OAUTH_CLIENT_ID";
        std::env::set_var(key, "explicit-client-id");
        let value = require_oauth_env(key).expect("explicit env var must be accepted");
        std::env::remove_var(key);
        assert_eq!(value, "explicit-client-id");
    }
}
