//! File-backed MCP server catalog (`mcp.json`)

use crate::IntegrationError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use super::{
    schema::{AuthType, EnvVarMeta},
    OAuthConfig,
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpCatalog {
    #[serde(rename = "mcpServers", default)]
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum McpServerConfig {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        env_meta: BTreeMap<String, EnvVarMeta>,
        #[serde(default)]
        auth_type: AuthType,
        #[serde(default)]
        oauth_config: Option<OAuthConfig>,
    },
    Http {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default)]
        auth_type: AuthType,
        #[serde(default)]
        oauth_config: Option<OAuthConfig>,
    },
}

pub fn load_or_create_catalog(path: &Path) -> Result<McpCatalog, IntegrationError> {
    if path.exists() {
        return read_catalog(path);
    }

    let catalog = McpCatalog::default();
    write_catalog(path, &catalog)?;
    Ok(catalog)
}

pub fn read_catalog(path: &Path) -> Result<McpCatalog, IntegrationError> {
    let content = fs::read_to_string(path)?;
    let catalog = serde_json::from_str(&content)?;
    Ok(catalog)
}

pub fn write_catalog(path: &Path, catalog: &McpCatalog) -> Result<(), IntegrationError> {
    let json = serde_json::to_string_pretty(catalog)?;
    fs::write(path, json)?;
    Ok(())
}
