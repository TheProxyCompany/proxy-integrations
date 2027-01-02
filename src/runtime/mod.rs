//! Integration management for Proxy
//!
//! This module handles external service integrations.
//! Each integration exposes tools via MCP that agents can use.
//!
//! Architecture:
//! - Integrations table stores configuration and connection state
//! - Credentials stored in macOS Keychain (via Swift callback)
//! - MCP client connects to integration servers (stdio or HTTP)
//! - Loadouts can equip integrations, giving agents access to their tools

mod catalog;
mod import;
mod manager;
mod oauth;
mod providers;
pub mod registry;
mod registry_cache;
mod registry_install;
mod schema;

pub use catalog::{
    load_or_create_catalog as load_or_create_mcp_catalog, read_catalog as read_mcp_catalog,
    write_catalog as write_mcp_catalog, McpCatalog, McpServerConfig,
};
pub use import::{import_external_mcp_configs, ImportResult, ImportSecret};
pub use oauth::{
    configured_oauth_config, decode_pending_state, discover_oauth_config, encode_tokens,
    oauth_config_requires_client_credentials, parse_callback_url, token_access_token,
    token_expires_at, token_expiry_string, token_refresh_token, OAuthConfig, OAuthFlow,
    OAuthPendingState, OAuthTokenRequestFormat, OAuthTokens,
};
pub use providers::{
    fetch_provider_account_identity, provider_anchor_slug, provider_grant_integration_ids,
    provider_oauth_config,
};
pub use registry::{fetch_registry, fetch_registry_with_default_client};
pub use registry_install::PreparedMcpInstall;
pub use schema::{
    AuthType, CloudAccount, EnvVarMeta, Integration, IntegrationStatus, RegistryEntry, Transport,
    TransportConfig,
};

use crate::IntegrationError;
use chrono::{DateTime, Utc};
use reqwest::Url;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use uuid::Uuid;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OAuthCompletion {
    pub integration_id: String,
    pub credential_key: String,
    pub tokens_json: String,
    pub expires_at: Option<String>,
    #[serde(default)]
    pub account: Option<OAuthAccountIdentity>,
    #[serde(default)]
    pub grant_integration_ids: Vec<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OAuthAccountIdentity {
    pub provider: String,
    pub provider_account_id: String,
    pub email: String,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
}

fn cloud_account_id(provider: &str, provider_account_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(provider.as_bytes());
    hasher.update(b":");
    hasher.update(provider_account_id.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("cloud-{provider}-{}", &digest[..24])
}

pub fn cloud_account_credential_key(provider: &str, provider_account_id: &str) -> String {
    format!("oauth-{}", cloud_account_id(provider, provider_account_id))
}

/// Integration manager - handles CRUD and connection lifecycle
pub struct IntegrationManager<'a> {
    conn: &'a Connection,
}

fn normalize_filter(value: Option<&str>) -> Option<&str> {
    value.and_then(|text| {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    })
}

pub const PROXY_MCP_INTEGRATION_ID: &str = "int_proxy_mcp";
pub const PROXY_MCP_SLUG: &str = "proxy-mcp";
pub(crate) const PROXY_MCP_NAME: &str = "Proxy MCP";
pub(crate) const PROXY_MCP_DESCRIPTION: &str =
    "Explore and update your Life Map, relationships, priorities, activity, and moves.";
pub(crate) const PROXY_FEEDBACK_INTEGRATION_ID: &str = "int_proxy_feedback";
pub const PROXY_FEEDBACK_SLUG: &str = "proxy-feedback";
pub(crate) const PROXY_FEEDBACK_NAME: &str = "Proxy Feedback";
pub(crate) const PROXY_FEEDBACK_DESCRIPTION: &str =
    "Report Proxy issues with verbatim user context, diagnostics, logs, and screenshots.";
pub const PARTY_MCP_INTEGRATION_ID: &str = "int_party_mcp";
pub const PARTY_MCP_SLUG: &str = "party-mcp";
pub(crate) const PARTY_MCP_NAME: &str = "Party MCP";
pub(crate) const PARTY_MCP_DESCRIPTION: &str = "Coordinate party participants and shared context.";
pub const ADVISOR_MCP_INTEGRATION_ID: &str = "int_advisor_mcp";
pub const ADVISOR_MCP_SLUG: &str = "advisor";
pub(crate) const ADVISOR_MCP_NAME: &str = "Advisor";
pub(crate) const ADVISOR_MCP_DESCRIPTION: &str =
    "Consult a configured advising agent for strategic guidance and second opinions.";
pub const IMAGES_MCP_INTEGRATION_ID: &str = "int_images_mcp";
pub const IMAGES_MCP_SLUG: &str = "images";
pub(crate) const IMAGES_MCP_NAME: &str = "Images";
pub(crate) const IMAGES_MCP_DESCRIPTION: &str =
    "Generate and edit images using the configured image model.";
pub const MESSAGES_MCP_INTEGRATION_ID: &str = "int_messages_mcp";
pub const MESSAGES_MCP_SLUG: &str = "messages";
pub(crate) const MESSAGES_MCP_NAME: &str = "Messages";
pub(crate) const MESSAGES_MCP_DESCRIPTION: &str =
    "Read local Messages history, resolve contacts, and send through Messages.";
pub const X_MCP_INTEGRATION_ID: &str = "int_x_mcp";
pub const X_MCP_SLUG: &str = "x";
const X_MCP_NAME: &str = "X";
const X_MCP_DESCRIPTION: &str = "Read posts and bookmarks from a connected X account.";
fn x_mcp_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp/x")
}

pub const MAIL_MCP_INTEGRATION_ID: &str = "int_mail_mcp";
pub const MAIL_MCP_SLUG: &str = "mail";
pub(crate) const MAIL_MCP_NAME: &str = "Mail";
pub(crate) const MAIL_MCP_DESCRIPTION: &str =
    "Read and send mail with your built-in @proxy.ing inbox and connected Apple Mail, Google, and Microsoft accounts.";
pub const CALENDAR_MCP_INTEGRATION_ID: &str = "int_calendar_mcp";
pub const CALENDAR_MCP_SLUG: &str = "calendar";
pub(crate) const CALENDAR_MCP_NAME: &str = "Calendar";
pub(crate) const CALENDAR_MCP_DESCRIPTION: &str =
    "Read events from connected Apple Calendar, Google, and Microsoft accounts.";
pub const HEALTH_MCP_INTEGRATION_ID: &str = "int_health_mcp";
pub const HEALTH_MCP_SLUG: &str = "health";
pub(crate) const HEALTH_MCP_NAME: &str = "Health";
pub(crate) const HEALTH_MCP_DESCRIPTION: &str =
    "Read recovery, sleep, cycles, and workouts from connected WHOOP accounts.";
pub const COMPUTER_USE_INTEGRATION_ID: &str = "int_computer_use";
pub const COMPUTER_USE_SLUG: &str = "computer-use";
pub(crate) const COMPUTER_USE_NAME: &str = "Computer Use";
pub(crate) const COMPUTER_USE_DESCRIPTION: &str =
    "Inspect windows and operate approved apps on this Mac.";
pub const BUILTIN_INTEGRATION_SLUGS: [&str; 11] = [
    X_MCP_SLUG,
    PROXY_MCP_SLUG,
    PROXY_FEEDBACK_SLUG,
    PARTY_MCP_SLUG,
    ADVISOR_MCP_SLUG,
    IMAGES_MCP_SLUG,
    MESSAGES_MCP_SLUG,
    MAIL_MCP_SLUG,
    CALENDAR_MCP_SLUG,
    HEALTH_MCP_SLUG,
    COMPUTER_USE_SLUG,
];

pub fn is_builtin_integration_slug(slug: &str) -> bool {
    BUILTIN_INTEGRATION_SLUGS.contains(&slug)
}

/// Built-ins a loadout cannot drop: every seat gets proxy-mcp without a
/// loadout row. Party seats get party-mcp; native direct roots use its skill
/// surface. Unequip is refused for both.
/// Every other built-in stays an ordinary equippable row.
pub(crate) const ALWAYS_ON_INTEGRATION_SLUGS: [&str; 2] = [PROXY_MCP_SLUG, PARTY_MCP_SLUG];

pub(crate) fn is_always_on_integration_slug(slug: &str) -> bool {
    ALWAYS_ON_INTEGRATION_SLUGS.contains(&slug)
}

/// MCPs every new loadout starts with, and every registry sync keeps on a cdn
/// loadout unless the user took one off.
pub const DEFAULT_EQUIPPED_INTEGRATION_SLUGS: [&str; 8] = [
    "ai.exa/exa",
    PARTY_MCP_SLUG,
    PROXY_MCP_SLUG,
    PROXY_FEEDBACK_SLUG,
    ADVISOR_MCP_SLUG,
    IMAGES_MCP_SLUG,
    MAIL_MCP_SLUG,
    COMPUTER_USE_SLUG,
];

pub fn default_proxy_mcp_port() -> u16 {
    std::env::var("PROXY_PORT")
        .ok()
        .and_then(|raw| raw.trim().parse::<u16>().ok())
        .filter(|port| *port != 0)
        .unwrap_or(51711)
}

pub(crate) fn proxy_mcp_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp/proxy")
}

pub(crate) fn proxy_feedback_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp/feedback")
}

pub(crate) fn default_party_mcp_port() -> u16 {
    default_proxy_mcp_port()
}

pub(crate) fn party_mcp_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp/party")
}

pub(crate) fn advisor_mcp_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp/advisor")
}

pub(crate) fn images_mcp_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp/images")
}

pub(crate) fn messages_mcp_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp/messages")
}

pub(crate) fn mail_mcp_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp/mail")
}

pub(crate) fn calendar_mcp_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp/calendar")
}

pub(crate) fn health_mcp_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp/health")
}

pub(crate) fn default_computer_mcp_port() -> u16 {
    default_proxy_mcp_port()
}

pub(crate) fn computer_mcp_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp/computer")
}
