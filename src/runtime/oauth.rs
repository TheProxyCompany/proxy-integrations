//! OAuth 2.0 flow handling for integrations

use crate::IntegrationError;
use chrono::{DateTime, Duration, Utc};
use reqwest::header::WWW_AUTHENTICATE;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

/// OAuth 2.0 configuration for an integration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthConfig {
    pub client_id: String,
    pub client_secret: Option<String>, // Some flows don't need this (PKCE)
    pub auth_url: String,
    pub token_url: String,
    #[serde(default)]
    pub refresh_url: Option<String>,
    pub scopes: Vec<String>,
    #[serde(default)]
    pub extra_authorization_params: HashMap<String, String>,
    #[serde(default)]
    pub token_request_format: OAuthTokenRequestFormat,
    #[serde(default)]
    pub pkce_required: bool,
    /// Custom redirect URI (defaults to proxy://oauth/callback)
    pub redirect_uri: Option<String>,
    #[serde(default)]
    pub resource: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum OAuthTokenRequestFormat {
    #[default]
    Form,
    Json,
}

/// OAuth state stored while the browser authorization flow is in progress.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthPendingState {
    #[serde(default)]
    pub expires_at: Option<i64>,
    pub state: String,
    pub code_verifier: Option<String>,
    #[serde(default)]
    pub redirect_uri: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthChallenge {
    pub resource_metadata: Option<String>,
    pub scope: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ProtectedResourceMetadata {
    resource: Option<String>,
    authorization_servers: Vec<String>,
    scopes_supported: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct AuthorizationServerMetadata {
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    scopes_supported: Option<Vec<String>>,
    code_challenge_methods_supported: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct DynamicClientRegistrationResponse {
    pub(crate) client_id: String,
    pub(crate) client_secret: Option<String>,
}

/// OAuth tokens returned from token exchange
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub token_type: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub scope: Option<String>,
}

/// Token response from OAuth provider
#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    token_type: Option<String>,
    expires_in: Option<i64>,
    scope: Option<String>,
}

/// OAuth flow handler
pub struct OAuthFlow {
    config: OAuthConfig,
    code_verifier: Option<String>,
}

impl OAuthFlow {
    pub fn new(config: OAuthConfig) -> Self {
        Self {
            config,
            code_verifier: None,
        }
    }

    pub fn with_code_verifier(config: OAuthConfig, code_verifier: Option<String>) -> Self {
        Self {
            config,
            code_verifier,
        }
    }

    /// Generate the authorization URL and state parameter
    /// Returns (auth_url, pending_state)
    pub fn generate_auth_url(&self) -> (String, OAuthPendingState) {
        self.generate_auth_url_with_redirect_uri(None)
    }

    pub fn generate_auth_url_with_redirect_uri(
        &self,
        redirect_uri_override: Option<String>,
    ) -> (String, OAuthPendingState) {
        let state = generate_state();
        let code_verifier = if self.config.pkce_required {
            Some(generate_code_verifier())
        } else {
            None
        };
        let redirect_uri = redirect_uri_override
            .or_else(|| self.config.redirect_uri.clone())
            .unwrap_or_else(|| "proxy://oauth/callback".to_string());

        let mut url = format!(
            "{}?client_id={}&redirect_uri={}&response_type=code&state={}",
            self.config.auth_url,
            urlencoding::encode(&self.config.client_id),
            urlencoding::encode(&redirect_uri),
            urlencoding::encode(&state),
        );

        if !self.config.scopes.is_empty() {
            url.push_str(&format!(
                "&scope={}",
                urlencoding::encode(&self.config.scopes.join(" "))
            ));
        }

        for (key, value) in &self.config.extra_authorization_params {
            let key = key.trim();
            if key.is_empty() || value.is_empty() {
                continue;
            }
            url.push('&');
            url.push_str(&urlencoding::encode(key));
            url.push('=');
            url.push_str(&urlencoding::encode(value));
        }

        if let Some(ref resource) = self.config.resource {
            url.push_str("&resource=");
            url.push_str(&urlencoding::encode(resource));
        }

        if let Some(ref verifier) = code_verifier {
            url.push_str("&code_challenge_method=S256&code_challenge=");
            url.push_str(&urlencoding::encode(&generate_code_challenge(verifier)));
        }

        (
            url,
            OAuthPendingState {
                expires_at: Some(Utc::now().timestamp() + 600),
                state,
                code_verifier,
                redirect_uri: Some(redirect_uri),
                provider: None,
            },
        )
    }

    /// Exchange authorization code for tokens
    pub async fn exchange_code(&self, code: &str) -> Result<OAuthTokens, IntegrationError> {
        let redirect_uri = self
            .config
            .redirect_uri
            .clone()
            .unwrap_or_else(|| "proxy://oauth/callback".to_string());

        let mut params = vec![
            ("grant_type", "authorization_code".to_string()),
            ("code", code.to_string()),
            ("redirect_uri", redirect_uri),
            ("client_id", self.config.client_id.clone()),
        ];

        if let Some(ref secret) = self.config.client_secret {
            params.push(("client_secret", secret.clone()));
        }

        if let Some(ref verifier) = self.code_verifier {
            params.push(("code_verifier", verifier.clone()));
        }

        if let Some(ref resource) = self.config.resource {
            params.push(("resource", resource.clone()));
        }

        let response = send_token_request(
            &reqwest::Client::new(),
            &self.config.token_url,
            self.config.token_request_format,
            &params,
        )
        .await
        .map_err(|e| IntegrationError::Other(format!("Token exchange request failed: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(IntegrationError::Other(format!(
                "Token exchange failed ({}): {}",
                status, body
            )));
        }

        let token_response: TokenResponse = response.json().await.map_err(|e| {
            IntegrationError::Other(format!("Failed to parse token response: {}", e))
        })?;

        let expires_at = token_response
            .expires_in
            .map(|secs| Utc::now() + Duration::seconds(secs));

        Ok(OAuthTokens {
            access_token: token_response.access_token,
            refresh_token: token_response.refresh_token,
            token_type: token_response
                .token_type
                .unwrap_or_else(|| "Bearer".to_string()),
            expires_at,
            scope: token_response.scope,
        })
    }

    /// Refresh an access token using a refresh token
    pub async fn refresh_token(
        &self,
        refresh_token: &str,
    ) -> Result<OAuthTokens, IntegrationError> {
        let mut params = vec![
            ("grant_type", "refresh_token".to_string()),
            ("refresh_token", refresh_token.to_string()),
            ("client_id", self.config.client_id.clone()),
        ];

        if let Some(ref secret) = self.config.client_secret {
            params.push(("client_secret", secret.clone()));
        }

        if let Some(ref resource) = self.config.resource {
            params.push(("resource", resource.clone()));
        }

        let refresh_url = self
            .config
            .refresh_url
            .as_deref()
            .unwrap_or(self.config.token_url.as_str());
        let response = send_token_request(
            &reqwest::Client::new(),
            refresh_url,
            self.config.token_request_format,
            &params,
        )
        .await
        .map_err(|e| IntegrationError::Other(format!("Token refresh request failed: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(IntegrationError::Other(format!(
                "Token refresh failed ({}): {}",
                status, body
            )));
        }

        let token_response: TokenResponse = response.json().await.map_err(|e| {
            IntegrationError::Other(format!("Failed to parse token response: {}", e))
        })?;

        let expires_at = token_response
            .expires_in
            .map(|secs| Utc::now() + Duration::seconds(secs));

        Ok(OAuthTokens {
            access_token: token_response.access_token,
            refresh_token: token_response
                .refresh_token
                .or_else(|| Some(refresh_token.to_string())),
            token_type: token_response
                .token_type
                .unwrap_or_else(|| "Bearer".to_string()),
            expires_at,
            scope: token_response.scope,
        })
    }
}

async fn send_token_request(
    client: &reqwest::Client,
    url: &str,
    format: OAuthTokenRequestFormat,
    params: &[(&str, String)],
) -> Result<reqwest::Response, reqwest::Error> {
    let request = client.post(url).header("Accept", "application/json");
    match format {
        OAuthTokenRequestFormat::Form => request.form(params).send().await,
        OAuthTokenRequestFormat::Json => {
            let body: serde_json::Map<String, Value> = params
                .iter()
                .map(|(key, value)| (key.to_string(), Value::String(value.clone())))
                .collect();
            request.json(&body).send().await
        }
    }
}

/// Generate a random state parameter for CSRF protection
fn generate_state() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Generate a PKCE code verifier
fn generate_code_verifier() -> String {
    format!(
        "{}{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Generate PKCE code challenge from verifier
fn generate_code_challenge(verifier: &str) -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    let result = hasher.finalize();
    URL_SAFE_NO_PAD.encode(result)
}

pub fn token_access_token(tokens_json: &str) -> Result<String, IntegrationError> {
    let tokens: OAuthTokens = serde_json::from_str(tokens_json)
        .map_err(|e| IntegrationError::Other(format!("Invalid OAuth token JSON: {}", e)))?;
    Ok(tokens.access_token)
}

pub fn token_expires_at(tokens_json: &str) -> Option<DateTime<Utc>> {
    serde_json::from_str::<OAuthTokens>(tokens_json)
        .ok()
        .and_then(|tokens| tokens.expires_at)
}

pub fn token_refresh_token(tokens_json: &str) -> Result<String, IntegrationError> {
    let tokens: OAuthTokens = serde_json::from_str(tokens_json)
        .map_err(|e| IntegrationError::Other(format!("Invalid OAuth token JSON: {}", e)))?;
    tokens.refresh_token.ok_or_else(|| {
        IntegrationError::Other("OAuth tokens do not include a refresh token".to_string())
    })
}

pub fn parse_callback_url(url: &str) -> Result<(String, String), IntegrationError> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|e| IntegrationError::Other(format!("Invalid OAuth callback URL: {}", e)))?;
    let mut code = None;
    let mut state = None;
    let mut error = None;

    for (name, value) in parsed.query_pairs() {
        match name.as_ref() {
            "code" => code = Some(value.into_owned()),
            "state" => state = Some(value.into_owned()),
            "error" => error = Some(value.into_owned()),
            _ => {}
        }
    }

    if let Some(error) = error {
        return Err(IntegrationError::Other(format!(
            "OAuth callback returned error: {}",
            error
        )));
    }

    let code =
        code.ok_or_else(|| IntegrationError::Other("OAuth callback is missing code".to_string()))?;
    let state = state
        .ok_or_else(|| IntegrationError::Other("OAuth callback is missing state".to_string()))?;
    Ok((code, state))
}

pub fn decode_pending_state(raw: &str) -> OAuthPendingState {
    serde_json::from_str(raw).unwrap_or_else(|_| OAuthPendingState {
        expires_at: None,
        state: raw.to_string(),
        code_verifier: None,
        redirect_uri: None,
        provider: None,
    })
}

pub fn encode_tokens(tokens: &OAuthTokens) -> Result<String, IntegrationError> {
    serde_json::to_string(tokens)
        .map_err(|e| IntegrationError::Other(format!("Failed to serialize OAuth tokens: {}", e)))
}

pub fn token_expiry_string(tokens_json: &str) -> Option<String> {
    serde_json::from_str::<Value>(tokens_json)
        .ok()
        .and_then(|value| {
            value
                .get("expires_at")
                .and_then(|expires| expires.as_str())
                .map(str::to_string)
        })
}

pub async fn discover_oauth_config(mcp_url: &str) -> Result<OAuthConfig, IntegrationError> {
    let client = reqwest::Client::new();
    let response = client
        .post(mcp_url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": "oauth-discovery",
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {
                    "name": "Proxy",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        }))
        .send()
        .await
        .map_err(|e| IntegrationError::Other(format!("OAuth discovery request failed: {}", e)))?;

    if response.status() != reqwest::StatusCode::UNAUTHORIZED {
        return Err(IntegrationError::Other(format!(
            "MCP server did not request OAuth authorization (status {})",
            response.status()
        )));
    }

    let challenge = response
        .headers()
        .get_all(WWW_AUTHENTICATE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(parse_www_authenticate)
        .unwrap_or(OAuthChallenge {
            resource_metadata: None,
            scope: None,
        });

    discover_oauth_config_from_challenge(mcp_url, challenge).await
}

async fn discover_oauth_config_from_challenge(
    mcp_url: &str,
    challenge: OAuthChallenge,
) -> Result<OAuthConfig, IntegrationError> {
    let client = reqwest::Client::new();
    let resource_metadata_url = challenge
        .resource_metadata
        .or_else(|| protected_resource_metadata_urls(mcp_url).into_iter().next())
        .ok_or_else(|| {
            IntegrationError::Other(
                "Could not derive OAuth protected resource metadata URL".to_string(),
            )
        })?;

    let resource_metadata: ProtectedResourceMetadata = client
        .get(&resource_metadata_url)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| {
            IntegrationError::Other(format!("Protected resource metadata request failed: {}", e))
        })?
        .error_for_status()
        .map_err(|e| IntegrationError::Other(format!("Protected resource metadata failed: {}", e)))?
        .json()
        .await
        .map_err(|e| {
            IntegrationError::Other(format!("Invalid protected resource metadata: {}", e))
        })?;

    let authorization_server = resource_metadata
        .authorization_servers
        .first()
        .cloned()
        .ok_or_else(|| {
            IntegrationError::Other(
                "Protected resource metadata has no authorization server".to_string(),
            )
        })?;

    let auth_metadata = fetch_authorization_server_metadata(&client, &authorization_server).await?;
    let supports_s256 = auth_metadata
        .code_challenge_methods_supported
        .as_ref()
        .map(|methods| methods.iter().any(|method| method == "S256"))
        .unwrap_or(false);
    if !supports_s256 {
        return Err(IntegrationError::Other(
            "Authorization server metadata does not advertise PKCE S256 support".to_string(),
        ));
    }

    let scopes = challenge
        .scope
        .map(|scope| scope.split_whitespace().map(str::to_string).collect())
        .or(auth_metadata.scopes_supported.clone())
        .or(resource_metadata.scopes_supported)
        .unwrap_or_default();
    let redirect_uri = "proxy://oauth/callback".to_string();
    let registration = match auth_metadata.registration_endpoint.as_deref() {
        Some(endpoint) => register_oauth_client(&client, endpoint, "Proxy", &redirect_uri).await?,
        None => DynamicClientRegistrationResponse {
            client_id: String::new(),
            client_secret: None,
        },
    };

    Ok(OAuthConfig {
        client_id: registration.client_id,
        client_secret: registration.client_secret,
        auth_url: auth_metadata.authorization_endpoint,
        token_url: auth_metadata.token_endpoint,
        refresh_url: None,
        scopes,
        extra_authorization_params: HashMap::new(),
        token_request_format: OAuthTokenRequestFormat::Form,
        pkce_required: true,
        redirect_uri: Some(redirect_uri),
        resource: resource_metadata
            .resource
            .or_else(|| canonical_resource_uri(mcp_url)),
    })
}

async fn fetch_authorization_server_metadata(
    client: &reqwest::Client,
    issuer: &str,
) -> Result<AuthorizationServerMetadata, IntegrationError> {
    let mut attempted = Vec::new();
    for url in authorization_server_metadata_urls(issuer) {
        attempted.push(url.clone());
        let response = match client
            .get(&url)
            .header("Accept", "application/json")
            .send()
            .await
        {
            Ok(response) => response,
            Err(_) => continue,
        };
        if !response.status().is_success() {
            continue;
        }
        return response.json().await.map_err(|e| {
            IntegrationError::Other(format!("Invalid authorization server metadata: {}", e))
        });
    }

    Err(IntegrationError::Other(format!(
        "Could not discover authorization server metadata; tried {}",
        attempted.join(", ")
    )))
}

/// The RFC 7591 registration body: a public client named `client_name` with
/// one redirect. The integration's MCP server registration below sends it,
/// and so does `proxy_ing::client` when this Proxy registers at another
/// address.
pub(crate) fn dynamic_registration_body(
    client_name: &str,
    redirect_uri: &str,
) -> serde_json::Value {
    serde_json::json!({
        "client_name": client_name,
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none"
    })
}

/// RFC 7591 dynamic registration at an integration's `registration_endpoint`,
/// as `client_name` with one redirect.
pub(crate) async fn register_oauth_client(
    client: &reqwest::Client,
    registration_endpoint: &str,
    client_name: &str,
    redirect_uri: &str,
) -> Result<DynamicClientRegistrationResponse, IntegrationError> {
    client
        .post(registration_endpoint)
        .header("Accept", "application/json")
        .json(&dynamic_registration_body(client_name, redirect_uri))
        .send()
        .await
        .map_err(|e| {
            IntegrationError::Other(format!("OAuth client registration request failed: {}", e))
        })?
        .error_for_status()
        .map_err(|e| IntegrationError::Other(format!("OAuth client registration failed: {}", e)))?
        .json()
        .await
        .map_err(|e| {
            IntegrationError::Other(format!("Invalid OAuth client registration response: {}", e))
        })
}

pub fn oauth_config_requires_client_credentials(config: &OAuthConfig) -> bool {
    config.client_id.trim().is_empty()
}

pub fn configured_oauth_config(
    mut config: OAuthConfig,
    client_id: &str,
    client_secret: Option<&str>,
) -> Result<OAuthConfig, IntegrationError> {
    let client_id = client_id.trim();
    if client_id.is_empty() {
        return Err(IntegrationError::Other(
            "OAuth client ID is required".to_string(),
        ));
    }
    config.client_id = client_id.to_string();
    config.client_secret = client_secret
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    Ok(config)
}

fn canonical_resource_uri(mcp_url: &str) -> Option<String> {
    let mut parsed = reqwest::Url::parse(mcp_url).ok()?;
    parsed.set_fragment(None);
    if parsed.path() == "/" {
        parsed.set_path("");
    }
    Some(parsed.to_string())
}

pub fn parse_www_authenticate(header: &str) -> Option<OAuthChallenge> {
    let trimmed = header.trim();
    let rest = trimmed
        .strip_prefix("Bearer")
        .or_else(|| trimmed.strip_prefix("bearer"))?;
    let params = parse_auth_params(rest.trim().trim_start_matches(','));
    Some(OAuthChallenge {
        resource_metadata: params.get("resource_metadata").cloned(),
        scope: params.get("scope").cloned(),
    })
}

fn parse_auth_params(input: &str) -> HashMap<String, String> {
    let mut params = HashMap::new();
    let mut cursor = input.trim();

    while !cursor.is_empty() {
        let Some(eq_index) = cursor.find('=') else {
            break;
        };
        let key = cursor[..eq_index].trim().trim_start_matches(',').trim();
        cursor = cursor[eq_index + 1..].trim_start();

        let (value, rest) = if let Some(quoted) = cursor.strip_prefix('"') {
            let mut escaped = false;
            let mut end = None;
            for (index, ch) in quoted.char_indices() {
                if escaped {
                    escaped = false;
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                    continue;
                }
                if ch == '"' {
                    end = Some(index);
                    break;
                }
            }
            let end = end.unwrap_or(quoted.len());
            (quoted[..end].replace("\\\"", "\""), &quoted[end + 1..])
        } else {
            let end = cursor.find(',').unwrap_or(cursor.len());
            (cursor[..end].trim().to_string(), &cursor[end..])
        };

        if !key.is_empty() {
            params.insert(key.to_string(), value);
        }
        cursor = rest.trim_start().trim_start_matches(',').trim_start();
    }

    params
}

pub fn protected_resource_metadata_urls(mcp_url: &str) -> Vec<String> {
    let Ok(parsed) = reqwest::Url::parse(mcp_url) else {
        return Vec::new();
    };
    let origin = parsed.origin().ascii_serialization();
    let path = parsed.path().trim_start_matches('/');
    let mut urls = Vec::new();
    if !path.is_empty() {
        urls.push(format!(
            "{}/.well-known/oauth-protected-resource/{}",
            origin, path
        ));
    }
    urls.push(format!("{}/.well-known/oauth-protected-resource", origin));
    urls
}

pub fn authorization_server_metadata_urls(issuer: &str) -> Vec<String> {
    let Ok(parsed) = reqwest::Url::parse(issuer) else {
        return Vec::new();
    };
    let origin = parsed.origin().ascii_serialization();
    let path = parsed.path().trim_matches('/');
    let mut urls = Vec::new();
    if path.is_empty() {
        urls.push(format!("{}/.well-known/oauth-authorization-server", origin));
        urls.push(format!("{}/.well-known/openid-configuration", origin));
    } else {
        urls.push(format!(
            "{}/.well-known/oauth-authorization-server/{}",
            origin, path
        ));
        urls.push(format!(
            "{}/.well-known/openid-configuration/{}",
            origin, path
        ));
        urls.push(format!("{}/.well-known/oauth-authorization-server", origin));
        urls.push(format!("{}/.well-known/openid-configuration", origin));
    }
    urls
}
