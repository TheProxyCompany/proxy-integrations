//! OAuth token resolution for Spotify MCP tools.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::bridge;
use crate::runtime::{provider_oauth_config, OAuthFlow, SPOTIFY_MCP_SLUG};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpotifyAccountInfo {
    pub id: String,
    pub provider: String,
    pub provider_account_id: String,
    pub email: String,
    #[serde(default)]
    pub display_name: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct SpotifyAuthContext {
    pub access_token: String,
    pub account: Option<SpotifyAccountInfo>,
}

#[derive(Debug)]
pub enum SpotifyAuthError {
    NotConnected(String),
    Other(String),
}

impl std::fmt::Display for SpotifyAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConnected(msg) | Self::Other(msg) => write!(f, "{msg}"),
        }
    }
}

pub async fn resolve_spotify_token(
    account_selector: Option<&str>,
) -> Result<SpotifyAuthContext, SpotifyAuthError> {
    if bridge::swift_bridge_registered() {
        let mut payload = json!({
            "integration_slug": SPOTIFY_MCP_SLUG,
            "provider": "spotify",
        });
        if let Some(selector) = account_selector
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            payload["account"] = Value::String(selector.to_string());
        }

        let response = bridge::call_swift_async("oauth.access_token", &payload)
            .await
            .map_err(|error| {
                let message = error.to_string();
                if message.contains("No connected")
                    || message.contains("OAuth token is missing")
                    || message.contains("not connected")
                {
                    SpotifyAuthError::NotConnected(message)
                } else {
                    SpotifyAuthError::Other(message)
                }
            })?;

        let access_token = response
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                SpotifyAuthError::NotConnected(
                    "Spotify OAuth token is missing. Connect Spotify in Proxy Setup.".to_string(),
                )
            })?
            .to_string();

        let account = response
            .get("account")
            .cloned()
            .and_then(|value| serde_json::from_value::<SpotifyAccountInfo>(value).ok());

        return Ok(SpotifyAuthContext {
            access_token,
            account,
        });
    }

    if let Ok(token) = std::env::var("PROXY_SPOTIFY_ACCESS_TOKEN") {
        let token = token.trim();
        if !token.is_empty() {
            return Ok(SpotifyAuthContext {
                access_token: token.to_string(),
                account: None,
            });
        }
    }

    if let Ok(refresh_token) = std::env::var("PROXY_SPOTIFY_REFRESH_TOKEN") {
        let refresh_token = refresh_token.trim();
        if !refresh_token.is_empty() {
            let config = provider_oauth_config("spotify")
                .map_err(|error| SpotifyAuthError::Other(error.to_string()))?;
            if !config.client_id.is_empty() {
                let flow = OAuthFlow::new(config);
                let tokens = flow
                    .refresh_token(refresh_token)
                    .await
                    .map_err(|error| SpotifyAuthError::Other(error.to_string()))?;
                return Ok(SpotifyAuthContext {
                    access_token: tokens.access_token,
                    account: None,
                });
            }
        }
    }

    Err(SpotifyAuthError::NotConnected(
        "No connected Spotify account. Connect Spotify in Proxy Setup (or set PROXY_SPOTIFY_ACCESS_TOKEN)."
            .to_string(),
    ))
}

pub async fn list_spotify_accounts() -> Result<Vec<SpotifyAccountInfo>, SpotifyAuthError> {
    if !bridge::swift_bridge_registered() {
        return Ok(Vec::new());
    }

    let response = bridge::call_swift_async(
        "oauth.list_accounts",
        &json!({
            "integration_slug": SPOTIFY_MCP_SLUG,
            "provider": "spotify",
        }),
    )
    .await
    .map_err(|error| SpotifyAuthError::Other(error.to_string()))?;

    let accounts = response
        .get("accounts")
        .cloned()
        .and_then(|value| serde_json::from_value::<Vec<SpotifyAccountInfo>>(value).ok())
        .unwrap_or_default();

    Ok(accounts)
}
