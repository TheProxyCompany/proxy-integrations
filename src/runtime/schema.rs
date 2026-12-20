//! Database schema for integrations

use crate::IntegrationError;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::oauth::OAuthConfig;
use super::{is_always_on_integration_slug, PROXY_MCP_SLUG};

/// Loadout source for an always-on integration: no row is needed.
const ALWAYS_ON_LOADOUT_SOURCE: &str = "builtin";

/// Integration status
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IntegrationStatus {
    Available,   // Not connected
    Pending,     // OAuth in progress
    Connected,   // Ready to use
    Error,       // Connection failed
    Uninstalled, // User removed, hidden from UI, blocks re-import
}

impl IntegrationStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Pending => "pending",
            Self::Connected => "connected",
            Self::Error => "error",
            Self::Uninstalled => "uninstalled",
        }
    }
}

impl From<&str> for IntegrationStatus {
    fn from(s: &str) -> Self {
        match s {
            "pending" => Self::Pending,
            "connected" => Self::Connected,
            "error" => Self::Error,
            "uninstalled" => Self::Uninstalled,
            _ => Self::Available,
        }
    }
}

/// Authentication type
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AuthType {
    #[serde(rename = "none")]
    #[default]
    None,
    #[serde(rename = "api_key")]
    ApiKey,
    #[serde(rename = "oauth2")]
    OAuth2,
}

impl AuthType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ApiKey => "api_key",
            Self::OAuth2 => "oauth2",
        }
    }
}

impl From<&str> for AuthType {
    fn from(s: &str) -> Self {
        match s {
            "api_key" => Self::ApiKey,
            "oauth2" => Self::OAuth2,
            _ => Self::None,
        }
    }
}

/// MCP transport type
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Stdio, // Spawn subprocess, communicate via stdin/stdout
    Http,  // HTTP POST for calls
}

impl Transport {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
        }
    }
}

impl From<&str> for Transport {
    fn from(s: &str) -> Self {
        match s {
            "http" => Self::Http,
            _ => Self::Stdio,
        }
    }
}

/// Transport configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TransportConfig {
    Stdio {
        command: String,
        args: Vec<String>,
        #[serde(default)]
        env: std::collections::HashMap<String, String>,
        #[serde(default)]
        env_meta: std::collections::HashMap<String, EnvVarMeta>,
    },
    Http {
        url: String,
        #[serde(default)]
        headers: std::collections::HashMap<String, String>,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnvVarMeta {
    #[serde(default)]
    pub is_secret: bool,
    #[serde(default)]
    pub is_required: bool,
    #[serde(default)]
    pub description: Option<String>,
}

/// An integration - configuration and connection state
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Integration {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub icon: Option<String>,
    pub description: Option<String>,
    pub category: Option<String>,

    // Auth
    pub auth_type: AuthType,
    pub oauth_config: Option<OAuthConfig>,
    pub credential_key: Option<String>, // Keychain key (if connected)
    pub oauth_expires_at: Option<String>,

    // Transport
    pub transport: Transport,
    pub transport_config: Option<TransportConfig>,

    // State
    pub status: IntegrationStatus,
    pub error_message: Option<String>,

    // Timestamps
    pub created_at: String,
    pub connected_at: Option<String>,
    pub built_in: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    /// Why a loadout lists this row: "user", "registry", or "builtin" for an
    /// always-on integration. Set only by `get_loadout_integrations`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudAccount {
    pub id: String,
    pub provider: String,
    pub provider_account_id: String,
    pub email: String,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub credential_key: String,
    pub scopes: Vec<String>,
    pub status: String,
    pub error_message: Option<String>,
    pub connected_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Cached MCP Registry entry for browsing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryEntry {
    pub name: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub version: Option<String>,
    pub icon_url: Option<String>,
    pub website_url: Option<String>,
    pub repository_url: Option<String>,
    pub packages_json: Option<String>,
    pub remotes_json: Option<String>,
    pub categories: Option<String>,
    pub keywords: Option<String>,
    pub author: Option<String>,
    pub published_at: Option<String>,
    pub updated_at: Option<String>,
    pub cached_at: String,
}

/// Initialize the integrations schema
pub fn init_schema(conn: &Connection) -> Result<(), IntegrationError> {
    conn.execute_batch(r#"
        -- Integrations: configuration and connection state
        CREATE TABLE IF NOT EXISTS integrations (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            slug TEXT NOT NULL UNIQUE,
            icon TEXT,
            description TEXT,
            category TEXT,

            -- Auth
            auth_type TEXT NOT NULL DEFAULT 'none',
            oauth_config TEXT,           -- JSON: OAuthConfig
            credential_key TEXT,         -- Keychain key for stored credential
            oauth_expires_at TEXT,       -- Token expiry (ISO 8601)
            oauth_state TEXT,            -- CSRF state during OAuth flow

            -- Transport
            transport TEXT NOT NULL DEFAULT 'stdio',
            transport_config TEXT,       -- JSON: TransportConfig

            -- State
            status TEXT NOT NULL DEFAULT 'available',
            error_message TEXT,

            -- Timestamps
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            updated_at TEXT NOT NULL DEFAULT (datetime('now')),
            connected_at TEXT,
            built_in INTEGER NOT NULL DEFAULT 0
        );

        -- Loadout equipment (which integrations an agent loadout has access to)
        CREATE TABLE IF NOT EXISTS loadout_integrations (
            loadout_id TEXT NOT NULL REFERENCES agent_loadouts(id) ON DELETE CASCADE,
            integration_id TEXT NOT NULL REFERENCES integrations(id) ON DELETE CASCADE,
            allowed_tools TEXT,
            source TEXT NOT NULL DEFAULT 'user',
            PRIMARY KEY (loadout_id, integration_id)
        );

        CREATE TABLE IF NOT EXISTS cloud_accounts (
            id TEXT PRIMARY KEY,
            provider TEXT NOT NULL,
            provider_account_id TEXT NOT NULL,
            email TEXT NOT NULL,
            display_name TEXT,
            avatar_url TEXT,
            credential_key TEXT NOT NULL,
            scopes TEXT NOT NULL DEFAULT '[]',
            status TEXT NOT NULL DEFAULT 'connected',
            error_message TEXT,
            connected_at TEXT,
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            updated_at TEXT NOT NULL DEFAULT (datetime('now')),
            UNIQUE(provider, provider_account_id)
        );

        CREATE TABLE IF NOT EXISTS x_move_deliveries (
            handle TEXT NOT NULL,
            move_id TEXT PRIMARY KEY,
            account_id TEXT NOT NULL,
            payload_sha256 TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending',
            result TEXT,
            receipt_recorded INTEGER NOT NULL DEFAULT 0,
            direct_callback_due INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            updated_at TEXT NOT NULL DEFAULT (datetime('now'))
        );

        CREATE TABLE IF NOT EXISTS x_bookmarks_cache (
            account_id TEXT NOT NULL REFERENCES cloud_accounts(id) ON DELETE CASCADE,
            tweet_id TEXT NOT NULL,
            post_json TEXT NOT NULL,
            saved_order INTEGER NOT NULL,
            PRIMARY KEY(account_id,tweet_id)
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS idx_x_bookmarks_order ON x_bookmarks_cache(account_id,saved_order DESC);
        CREATE TABLE IF NOT EXISTS x_bookmark_sync (
            account_id TEXT PRIMARY KEY REFERENCES cloud_accounts(id) ON DELETE CASCADE,
            resume_token TEXT,
            resume_floor_order INTEGER
        );
        CREATE TABLE IF NOT EXISTS cloud_account_grants (
            account_id TEXT NOT NULL REFERENCES cloud_accounts(id) ON DELETE CASCADE,
            integration_id TEXT NOT NULL REFERENCES integrations(id) ON DELETE CASCADE,
            credential_key TEXT NOT NULL,
            scopes TEXT NOT NULL DEFAULT '[]',
            status TEXT NOT NULL DEFAULT 'connected',
            connected_at TEXT,
            updated_at TEXT NOT NULL DEFAULT (datetime('now')),
            PRIMARY KEY (account_id, integration_id)
        );

        -- Indexes
        CREATE INDEX IF NOT EXISTS idx_integrations_slug ON integrations(slug);
        CREATE INDEX IF NOT EXISTS idx_integrations_status ON integrations(status);
        CREATE INDEX IF NOT EXISTS idx_loadout_integrations_loadout ON loadout_integrations(loadout_id);
        CREATE INDEX IF NOT EXISTS idx_cloud_accounts_provider_status ON cloud_accounts(provider, status);
        CREATE INDEX IF NOT EXISTS idx_cloud_account_grants_integration ON cloud_account_grants(integration_id, status);
    "#).map_err(|e| IntegrationError::Other(format!("Failed to init integrations schema: {}", e)))?;
    let _ = conn.execute(
        "ALTER TABLE x_bookmark_sync ADD COLUMN resume_token TEXT",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE x_bookmark_sync ADD COLUMN resume_floor_order INTEGER",
        [],
    );

    Ok(())
}

/// Initialize the MCP registry cache schema.
pub fn init_registry_schema(conn: &Connection) -> Result<(), IntegrationError> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS mcp_registry (
            name TEXT PRIMARY KEY,
            title TEXT,
            description TEXT,
            version TEXT,
            icon_url TEXT,
            website_url TEXT,
            repository_url TEXT,
            packages_json TEXT,
            remotes_json TEXT,
            categories TEXT,
            keywords TEXT,
            author TEXT,
            published_at TEXT,
            updated_at TEXT,
            cached_at TEXT NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_mcp_registry_cached_at ON mcp_registry(cached_at);

        -- When the last whole catalog sync finished. A row's cached_at says
        -- when that row last changed, which a partial sync also moves.
        CREATE TABLE IF NOT EXISTS mcp_registry_sync_state (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            synced_at TEXT NOT NULL
        );
    "#,
    )
    .map_err(|e| IntegrationError::Other(format!("Failed to init mcp registry schema: {}", e)))?;

    Ok(())
}

/// Get all integrations (excludes dismissed)
pub fn get_all_integrations(conn: &Connection) -> Result<Vec<Integration>, IntegrationError> {
    let mut stmt = conn
        .prepare(
            r#"SELECT id, name, slug, icon, description, category,
                  auth_type, oauth_config, credential_key, oauth_expires_at,
                  transport, transport_config, status, error_message,
                  created_at, connected_at, built_in
           FROM integrations WHERE status != 'uninstalled' ORDER BY name"#,
        )
        .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

    let rows = stmt
        .query_map([], |row| Ok(row_to_integration(row)))
        .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

    let mut integrations = Vec::new();
    for row in rows {
        integrations.push(row.map_err(|e| IntegrationError::Other(format!("Row error: {}", e)))?);
    }
    Ok(integrations)
}

/// Get integration by ID
pub fn get_integration(
    conn: &Connection,
    id: &str,
) -> Result<Option<Integration>, IntegrationError> {
    let mut stmt = conn
        .prepare(
            r#"SELECT id, name, slug, icon, description, category,
                  auth_type, oauth_config, credential_key, oauth_expires_at,
                  transport, transport_config, status, error_message,
                  created_at, connected_at, built_in
           FROM integrations WHERE id = ?"#,
        )
        .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

    let result = stmt.query_row(params![id], |row| Ok(row_to_integration(row)));

    match result {
        Ok(integration) => Ok(Some(integration)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(IntegrationError::Other(format!("Query error: {}", e))),
    }
}

/// Get integration by slug
pub fn get_integration_by_slug(
    conn: &Connection,
    slug: &str,
) -> Result<Option<Integration>, IntegrationError> {
    let mut stmt = conn
        .prepare(
            r#"SELECT id, name, slug, icon, description, category,
                  auth_type, oauth_config, credential_key, oauth_expires_at,
                  transport, transport_config, status, error_message,
                  created_at, connected_at, built_in
           FROM integrations WHERE slug = ?"#,
        )
        .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

    let result = stmt.query_row(params![slug], |row| Ok(row_to_integration(row)));

    match result {
        Ok(integration) => Ok(Some(integration)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(IntegrationError::Other(format!("Query error: {}", e))),
    }
}

/// Get connected integrations only
pub fn get_connected_integrations(conn: &Connection) -> Result<Vec<Integration>, IntegrationError> {
    let mut stmt = conn
        .prepare(
            r#"SELECT id, name, slug, icon, description, category,
                  auth_type, oauth_config, credential_key, oauth_expires_at,
                  transport, transport_config, status, error_message,
                  created_at, connected_at, built_in
           FROM integrations WHERE status = 'connected' ORDER BY name"#,
        )
        .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

    let rows = stmt
        .query_map([], |row| Ok(row_to_integration(row)))
        .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

    let mut integrations = Vec::new();
    for row in rows {
        integrations.push(row.map_err(|e| IntegrationError::Other(format!("Row error: {}", e)))?);
    }
    Ok(integrations)
}

pub fn get_cloud_accounts(
    conn: &Connection,
    provider: Option<&str>,
) -> Result<Vec<CloudAccount>, IntegrationError> {
    let mut accounts = Vec::new();
    if let Some(provider) = provider {
        let mut stmt = conn
            .prepare(
                r#"SELECT id, provider, provider_account_id, email, display_name, avatar_url,
                          credential_key, scopes, status, error_message, connected_at,
                          created_at, updated_at
                   FROM cloud_accounts
                   WHERE provider = ?1 AND status != 'disconnected'
                   ORDER BY email COLLATE NOCASE, provider_account_id"#,
            )
            .map_err(|e| {
                IntegrationError::Other(format!("Failed to prepare cloud accounts query: {e}"))
            })?;
        let rows = stmt
            .query_map(params![provider], map_cloud_account)
            .map_err(|e| IntegrationError::Other(format!("Failed to query cloud accounts: {e}")))?;
        for row in rows {
            accounts.push(row.map_err(|e| IntegrationError::Other(format!("Row error: {e}")))?);
        }
    } else {
        let mut stmt = conn
            .prepare(
                r#"SELECT id, provider, provider_account_id, email, display_name, avatar_url,
                          credential_key, scopes, status, error_message, connected_at,
                          created_at, updated_at
                   FROM cloud_accounts
                   WHERE status != 'disconnected'
                   ORDER BY provider, email COLLATE NOCASE, provider_account_id"#,
            )
            .map_err(|e| {
                IntegrationError::Other(format!("Failed to prepare cloud accounts query: {e}"))
            })?;
        let rows = stmt
            .query_map([], map_cloud_account)
            .map_err(|e| IntegrationError::Other(format!("Failed to query cloud accounts: {e}")))?;
        for row in rows {
            accounts.push(row.map_err(|e| IntegrationError::Other(format!("Row error: {e}")))?);
        }
    }
    Ok(accounts)
}

pub fn find_cloud_account_by_credential_key(
    conn: &Connection,
    credential_key: &str,
) -> Result<Option<CloudAccount>, IntegrationError> {
    conn.query_row(
        r#"SELECT id, provider, provider_account_id, email, display_name, avatar_url,
                  credential_key, scopes, status, error_message, connected_at,
                  created_at, updated_at
           FROM cloud_accounts
           WHERE credential_key = ?1 AND status != 'disconnected'"#,
        params![credential_key],
        map_cloud_account,
    )
    .optional()
    .map_err(|e| IntegrationError::Other(format!("Failed to query cloud account: {e}")))
}

/// Get integrations equipped on a loadout, plus the always-on proxy-mcp.
///
/// Every seat gets the builtin proxy-mcp without a loadout row: when no row
/// names it and this device's proxy-mcp is connected, it is added with
/// source "builtin". Rows keep their own source, except always-on slugs,
/// which always read "builtin".
pub fn get_loadout_integrations(
    conn: &Connection,
    loadout_id: &str,
) -> Result<Vec<Integration>, IntegrationError> {
    let mut stmt = conn
        .prepare(
            r#"SELECT i.id, i.name, i.slug, i.icon, i.description, i.category,
                  i.auth_type, i.oauth_config, i.credential_key, i.oauth_expires_at,
                  i.transport, i.transport_config, i.status, i.error_message,
                  i.created_at, i.connected_at, i.built_in, li.allowed_tools, li.source
           FROM integrations i
           INNER JOIN loadout_integrations li ON i.id = li.integration_id
           WHERE li.loadout_id = ?
           ORDER BY i.name"#,
        )
        .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

    let rows = stmt
        .query_map(params![loadout_id], |row| {
            let mut integration = row_to_integration(row);
            integration.allowed_tools = row
                .get::<_, Option<String>>(17)
                .ok()
                .flatten()
                .and_then(|raw| parse_allowed_tools(&raw));
            integration.source = Some(if is_always_on_integration_slug(&integration.slug) {
                ALWAYS_ON_LOADOUT_SOURCE.to_string()
            } else {
                row.get::<_, Option<String>>(18)
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| "user".to_string())
            });
            Ok(integration)
        })
        .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

    let mut integrations = Vec::new();
    for row in rows {
        integrations.push(row.map_err(|e| IntegrationError::Other(format!("Row error: {}", e)))?);
    }

    if !integrations
        .iter()
        .any(|integration| integration.slug == PROXY_MCP_SLUG)
    {
        if let Some(mut proxy_mcp) = get_integration_by_slug(conn, PROXY_MCP_SLUG)? {
            if proxy_mcp.status == IntegrationStatus::Connected {
                proxy_mcp.source = Some(ALWAYS_ON_LOADOUT_SOURCE.to_string());
                integrations.push(proxy_mcp);
                integrations.sort_by(|left, right| left.name.cmp(&right.name));
            }
        }
    }
    Ok(integrations)
}

fn row_to_integration(row: &rusqlite::Row) -> Integration {
    let integration_id: String = row.get(0).unwrap_or_default();
    let auth_type_str: String = row
        .get::<_, Option<String>>(6)
        .ok()
        .flatten()
        .unwrap_or_default();
    let oauth_config_json: Option<String> = row.get(7).ok();
    let transport_str: String = row
        .get::<_, Option<String>>(10)
        .ok()
        .flatten()
        .unwrap_or_default();
    let transport_config_json: Option<String> = row.get(11).ok();
    let status_str: String = row
        .get::<_, Option<String>>(12)
        .ok()
        .flatten()
        .unwrap_or_default();

    Integration {
        id: integration_id.clone(),
        name: row.get(1).unwrap_or_default(),
        slug: row.get(2).unwrap_or_default(),
        icon: row.get(3).ok(),
        description: row.get(4).ok(),
        category: row.get(5).ok(),
        auth_type: AuthType::from(auth_type_str.as_str()),
        oauth_config: oauth_config_json.and_then(|s| match serde_json::from_str(&s) {
            Ok(config) => Some(config),
            Err(e) => {
                tracing::warn!(
                    integration_id = %integration_id,
                    raw = %s,
                    error = %e,
                    "Failed to parse oauth_config JSON"
                );
                None
            }
        }),
        credential_key: row.get(8).ok(),
        oauth_expires_at: row.get(9).ok(),
        transport: Transport::from(transport_str.as_str()),
        transport_config: transport_config_json.and_then(|s| match serde_json::from_str(&s) {
            Ok(config) => Some(config),
            Err(e) => {
                tracing::warn!(
                    integration_id = %integration_id,
                    raw = %s,
                    error = %e,
                    "Failed to parse transport_config JSON"
                );
                None
            }
        }),
        status: IntegrationStatus::from(status_str.as_str()),
        error_message: row.get(13).ok(),
        created_at: row.get(14).unwrap_or_default(),
        connected_at: row.get(15).ok(),
        built_in: row.get::<_, i32>(16).unwrap_or(0) != 0,
        allowed_tools: None,
        source: None,
    }
}

fn parse_allowed_tools(raw: &str) -> Option<Vec<String>> {
    serde_json::from_str::<Vec<String>>(raw)
        .ok()
        .map(|tools| {
            tools
                .into_iter()
                .map(|tool| tool.trim().to_string())
                .filter(|tool| !tool.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|tools| !tools.is_empty())
}

fn map_cloud_account(row: &rusqlite::Row) -> rusqlite::Result<CloudAccount> {
    let scopes_json: String = row.get(7)?;
    let scopes = serde_json::from_str::<Vec<String>>(&scopes_json).unwrap_or_default();
    Ok(CloudAccount {
        id: row.get(0)?,
        provider: row.get(1)?,
        provider_account_id: row.get(2)?,
        email: row.get(3)?,
        display_name: row.get(4)?,
        avatar_url: row.get(5)?,
        credential_key: row.get(6)?,
        scopes,
        status: row.get(8)?,
        error_message: row.get(9)?,
        connected_at: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}
