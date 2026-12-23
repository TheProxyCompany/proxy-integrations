//! First-party cloud account providers.
//!
//! Single registration point for a connectable account provider: its OAuth
//! config, how to resolve the connected account's identity, and which
//! built-in integrations a completed grant unlocks. Adding a provider means
//! adding one `CloudProvider` entry here (plus its UI card in the app).

use std::collections::HashMap;

use serde::Deserialize;

use crate::IntegrationError;

use super::oauth::{OAuthConfig, OAuthTokenRequestFormat};
use super::{
    IntegrationManager, OAuthAccountIdentity, CALENDAR_MCP_SLUG, HEALTH_MCP_SLUG, MAIL_MCP_SLUG,
    SPOTIFY_MCP_SLUG,
};

pub(crate) struct CloudProvider {
    pub key: &'static str,
    pub display_name: &'static str,
    /// Built-in integration slugs a completed grant unlocks. The first slug
    /// anchors pending OAuth state.
    pub domain_slugs: &'static [&'static str],
    pub oauth_config: fn() -> OAuthConfig,
    identity_url: &'static str,
    identity_query: &'static [(&'static str, &'static str)],
    parse_identity: fn(serde_json::Value) -> Result<OAuthAccountIdentity, IntegrationError>,
}

pub(crate) const CLOUD_PROVIDERS: &[CloudProvider] = &[
    CloudProvider {
        key: "google",
        display_name: "Google",
        domain_slugs: &[MAIL_MCP_SLUG, CALENDAR_MCP_SLUG],
        oauth_config: google_workspace_oauth_config,
        identity_url: "https://openidconnect.googleapis.com/v1/userinfo",
        identity_query: &[],
        parse_identity: parse_google_identity,
    },
    CloudProvider {
        key: "microsoft",
        display_name: "Microsoft",
        domain_slugs: &[MAIL_MCP_SLUG, CALENDAR_MCP_SLUG],
        oauth_config: microsoft_graph_oauth_config,
        identity_url: "https://graph.microsoft.com/v1.0/me",
        identity_query: &[("$select", "id,displayName,mail,userPrincipalName")],
        parse_identity: parse_microsoft_identity,
    },
    CloudProvider {
        key: "whoop",
        display_name: "WHOOP",
        domain_slugs: &[HEALTH_MCP_SLUG],
        oauth_config: whoop_oauth_config,
        identity_url: "https://api.prod.whoop.com/developer/v2/user/profile/basic",
        identity_query: &[],
        parse_identity: parse_whoop_identity,
    },
    CloudProvider {
        key: "spotify",
        display_name: "Spotify",
        domain_slugs: &[SPOTIFY_MCP_SLUG],
        oauth_config: spotify_oauth_config,
        identity_url: "https://api.spotify.com/v1/me",
        identity_query: &[],
        parse_identity: parse_spotify_identity,
    },
];

pub(crate) fn cloud_provider(key: &str) -> Result<&'static CloudProvider, IntegrationError> {
    CLOUD_PROVIDERS
        .iter()
        .find(|provider| provider.key == key)
        .ok_or_else(|| IntegrationError::Other(format!("Unsupported OAuth provider '{key}'")))
}

pub fn provider_oauth_config(provider: &str) -> Result<OAuthConfig, IntegrationError> {
    Ok((cloud_provider(provider)?.oauth_config)())
}

/// Slug of the built-in integration that parks pending OAuth state for a
/// provider flow.
pub fn provider_anchor_slug(provider: &str) -> Result<&'static str, IntegrationError> {
    Ok(cloud_provider(provider)?.domain_slugs[0])
}

/// Integration ids a completed provider grant fans out to.
pub fn provider_grant_integration_ids(
    manager: &IntegrationManager<'_>,
    provider: &str,
) -> Result<Vec<String>, IntegrationError> {
    let mut ids = Vec::new();
    for slug in cloud_provider(provider)?.domain_slugs {
        if let Some(integration) = manager.get_by_slug(slug)? {
            ids.push(integration.id);
        }
    }
    Ok(ids)
}

pub async fn fetch_provider_account_identity(
    provider: &str,
    access_token: &str,
) -> Result<OAuthAccountIdentity, IntegrationError> {
    let spec = cloud_provider(provider)?;
    let mut request = reqwest::Client::new()
        .get(spec.identity_url)
        .bearer_auth(access_token)
        .header("Accept", "application/json");
    if !spec.identity_query.is_empty() {
        request = request.query(spec.identity_query);
    }
    let response = request.send().await.map_err(|error| {
        IntegrationError::Other(format!(
            "{} account identity request failed: {error}",
            spec.display_name
        ))
    })?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(IntegrationError::Other(format!(
            "{} account identity request failed ({status}): {body}",
            spec.display_name
        )));
    }

    let payload: serde_json::Value = response.json().await.map_err(|error| {
        IntegrationError::Other(format!(
            "Failed to parse {} account identity: {error}",
            spec.display_name
        ))
    })?;
    (spec.parse_identity)(payload)
}

fn google_workspace_oauth_config() -> OAuthConfig {
    OAuthConfig {
        client_id: "66453881055-aqta97d1tave8bi5kbljrsa2mpuo87ut.apps.googleusercontent.com"
            .to_string(),
        client_secret: None,
        auth_url: "https://accounts.google.com/o/oauth2/v2/auth".to_string(),
        token_url: "https://api.theproxycompany.com/oauth/google/exchange".to_string(),
        refresh_url: Some("https://api.theproxycompany.com/oauth/google/refresh".to_string()),
        scopes: vec![
            "openid".to_string(),
            "email".to_string(),
            "profile".to_string(),
            "https://www.googleapis.com/auth/gmail.readonly".to_string(),
            "https://www.googleapis.com/auth/gmail.compose".to_string(),
            "https://www.googleapis.com/auth/calendar.calendarlist.readonly".to_string(),
            "https://www.googleapis.com/auth/calendar.events".to_string(),
            "https://www.googleapis.com/auth/calendar.events.freebusy".to_string(),
        ],
        extra_authorization_params: HashMap::from([
            ("access_type".to_string(), "offline".to_string()),
            ("prompt".to_string(), "consent".to_string()),
            ("include_granted_scopes".to_string(), "true".to_string()),
        ]),
        token_request_format: OAuthTokenRequestFormat::Json,
        pkce_required: true,
        redirect_uri: Some("com.theproxycompany.proxy:/oauth2redirect".to_string()),
        resource: None,
    }
}

fn microsoft_graph_oauth_config() -> OAuthConfig {
    OAuthConfig {
        client_id: "8b6736da-adcb-4d71-9b5e-55d29202167b".to_string(),
        client_secret: None,
        auth_url: "https://login.microsoftonline.com/common/oauth2/v2.0/authorize".to_string(),
        token_url: "https://login.microsoftonline.com/common/oauth2/v2.0/token".to_string(),
        refresh_url: None,
        scopes: vec![
            "offline_access".to_string(),
            "User.Read".to_string(),
            "Mail.Read".to_string(),
            "Calendars.Read".to_string(),
        ],
        extra_authorization_params: HashMap::from([(
            "prompt".to_string(),
            "select_account".to_string(),
        )]),
        token_request_format: OAuthTokenRequestFormat::Form,
        pkce_required: true,
        redirect_uri: Some("http://localhost/oauth2redirect".to_string()),
        resource: None,
    }
}

// Token exchange goes through the Proxy OAuth broker, which injects the
// confidential client secret. WHOOP does not accept loopback redirect URIs,
// so the flow returns through the registered custom scheme instead of the
// local redirect server.
fn whoop_oauth_config() -> OAuthConfig {
    OAuthConfig {
        client_id: "bf00451d-90c4-4241-bbc5-7c287b281830".to_string(),
        client_secret: None,
        auth_url: "https://api.prod.whoop.com/oauth/oauth2/auth".to_string(),
        token_url: "https://api.theproxycompany.com/oauth/whoop/exchange".to_string(),
        refresh_url: Some("https://api.theproxycompany.com/oauth/whoop/refresh".to_string()),
        scopes: vec![
            "offline".to_string(),
            "read:profile".to_string(),
            "read:recovery".to_string(),
            "read:sleep".to_string(),
            "read:cycles".to_string(),
            "read:workout".to_string(),
            "read:body_measurement".to_string(),
        ],
        extra_authorization_params: HashMap::new(),
        token_request_format: OAuthTokenRequestFormat::Form,
        pkce_required: false,
        redirect_uri: Some("com.theproxycompany.proxy://oauth2redirect".to_string()),
        resource: None,
    }
}

// Spotify supports native PKCE without a client secret, using the registered
// custom URI scheme so macOS and iOS can complete OAuth without relying on
// Spotify's deprecated localhost redirect URI. PROXY_SPOTIFY_CLIENT_ID allows
// developers or self-hosters to supply their own Spotify Developer app client id.
fn spotify_oauth_config() -> OAuthConfig {
    let client_id = std::env::var("PROXY_SPOTIFY_CLIENT_ID")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_default();

    OAuthConfig {
        client_id,
        client_secret: None,
        auth_url: "https://accounts.spotify.com/authorize".to_string(),
        token_url: "https://accounts.spotify.com/api/token".to_string(),
        refresh_url: None,
        scopes: vec![
            "user-read-email".to_string(),
            "user-read-private".to_string(),
            "user-read-playback-state".to_string(),
            "user-modify-playback-state".to_string(),
            "user-read-currently-playing".to_string(),
            "playlist-read-private".to_string(),
            "playlist-read-collaborative".to_string(),
            "playlist-modify-public".to_string(),
            "playlist-modify-private".to_string(),
            "user-library-read".to_string(),
            "user-library-modify".to_string(),
            "user-read-recently-played".to_string(),
            "user-top-read".to_string(),
        ],
        extra_authorization_params: HashMap::new(),
        token_request_format: OAuthTokenRequestFormat::Form,
        pkce_required: true,
        redirect_uri: Some("com.theproxycompany.proxy://oauth2redirect".to_string()),
        resource: None,
    }
}

#[derive(Deserialize)]
struct GoogleUserInfo {
    sub: String,
    email: Option<String>,
    name: Option<String>,
    picture: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MicrosoftUserInfo {
    id: String,
    display_name: Option<String>,
    mail: Option<String>,
    user_principal_name: Option<String>,
}

#[derive(Deserialize)]
struct WhoopUserInfo {
    user_id: serde_json::Value,
    email: Option<String>,
    first_name: Option<String>,
    last_name: Option<String>,
}

#[derive(Deserialize)]
struct SpotifyImage {
    url: Option<String>,
}

#[derive(Deserialize)]
struct SpotifyUserInfo {
    id: String,
    email: Option<String>,
    display_name: Option<String>,
    #[serde(default)]
    images: Vec<SpotifyImage>,
}

fn parse_google_identity(
    payload: serde_json::Value,
) -> Result<OAuthAccountIdentity, IntegrationError> {
    let identity: GoogleUserInfo = serde_json::from_value(payload).map_err(|error| {
        IntegrationError::Other(format!("Failed to parse Google account identity: {error}"))
    })?;
    let provider_account_id = identity.sub.trim().to_string();
    if provider_account_id.is_empty() {
        return Err(IntegrationError::Other(
            "Google account identity did not include a subject".to_string(),
        ));
    }
    let email = non_empty(identity.email.as_deref()).unwrap_or_else(|| provider_account_id.clone());

    Ok(OAuthAccountIdentity {
        provider: "google".to_string(),
        provider_account_id,
        email,
        display_name: non_empty(identity.name.as_deref()),
        avatar_url: non_empty(identity.picture.as_deref()),
    })
}

fn parse_microsoft_identity(
    payload: serde_json::Value,
) -> Result<OAuthAccountIdentity, IntegrationError> {
    let identity: MicrosoftUserInfo = serde_json::from_value(payload).map_err(|error| {
        IntegrationError::Other(format!(
            "Failed to parse Microsoft account identity: {error}"
        ))
    })?;
    let provider_account_id = identity.id.trim().to_string();
    if provider_account_id.is_empty() {
        return Err(IntegrationError::Other(
            "Microsoft account identity did not include an id".to_string(),
        ));
    }
    let email = non_empty(identity.mail.as_deref())
        .or_else(|| non_empty(identity.user_principal_name.as_deref()))
        .unwrap_or_else(|| provider_account_id.clone());

    Ok(OAuthAccountIdentity {
        provider: "microsoft".to_string(),
        provider_account_id,
        email,
        display_name: non_empty(identity.display_name.as_deref()),
        avatar_url: None,
    })
}

fn parse_whoop_identity(
    payload: serde_json::Value,
) -> Result<OAuthAccountIdentity, IntegrationError> {
    let identity: WhoopUserInfo = serde_json::from_value(payload).map_err(|error| {
        IntegrationError::Other(format!("Failed to parse WHOOP account identity: {error}"))
    })?;
    let provider_account_id = match &identity.user_id {
        serde_json::Value::Number(id) => id.to_string(),
        serde_json::Value::String(id) => id.trim().to_string(),
        _ => String::new(),
    };
    if provider_account_id.is_empty() {
        return Err(IntegrationError::Other(
            "WHOOP account identity did not include a user id".to_string(),
        ));
    }
    let email = non_empty(identity.email.as_deref()).unwrap_or_else(|| provider_account_id.clone());
    let display_name = match (
        non_empty(identity.first_name.as_deref()),
        non_empty(identity.last_name.as_deref()),
    ) {
        (Some(first), Some(last)) => Some(format!("{first} {last}")),
        (first, last) => first.or(last),
    };

    Ok(OAuthAccountIdentity {
        provider: "whoop".to_string(),
        provider_account_id,
        email,
        display_name,
        avatar_url: None,
    })
}

fn parse_spotify_identity(
    payload: serde_json::Value,
) -> Result<OAuthAccountIdentity, IntegrationError> {
    let identity: SpotifyUserInfo = serde_json::from_value(payload).map_err(|error| {
        IntegrationError::Other(format!("Failed to parse Spotify account identity: {error}"))
    })?;
    let provider_account_id = identity.id.trim().to_string();
    if provider_account_id.is_empty() {
        return Err(IntegrationError::Other(
            "Spotify account identity did not include an id".to_string(),
        ));
    }
    let email = non_empty(identity.email.as_deref()).unwrap_or_else(|| provider_account_id.clone());
    let avatar_url = identity
        .images
        .iter()
        .find_map(|image| non_empty(image.url.as_deref()));

    Ok(OAuthAccountIdentity {
        provider: "spotify".to_string(),
        provider_account_id,
        email,
        display_name: non_empty(identity.display_name.as_deref()),
        avatar_url,
    })
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}
