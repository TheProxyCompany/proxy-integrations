use super::*;
use chrono::Utc;
use reqwest::Url;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::path::{Path, PathBuf};

const PROXY_MCP_PORT: u16 = 51711;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImportResult {
    pub imported_count: usize,
    pub secrets: Vec<ImportSecret>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportSecret {
    pub integration_id: String,
    pub credential_key: String,
    pub secrets_json: String,
}

#[derive(Debug, Deserialize)]
struct ExternalMcpConfigFile {
    #[serde(rename = "mcpServers", default)]
    mcp_servers: BTreeMap<String, ExternalMcpServerConfig>,
}

#[derive(Debug, Clone, Deserialize)]
struct ExternalMcpServerConfig {
    #[serde(rename = "type")]
    server_type: String,
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    url: Option<String>,
}

#[derive(Debug, Clone)]
struct DiscoveredExternalMcp {
    name: String,
    config: ExternalMcpServerConfig,
}

pub fn import_external_mcp_configs(conn: &Connection) -> Result<ImportResult, IntegrationError> {
    let manager = IntegrationManager::new(conn);
    let mut result = ImportResult::default();

    for discovered in discover_external_mcps() {
        if is_proxy_server(&discovered) {
            continue;
        }

        let discovered_slug = slugify(&discovered.name);
        if discovered_slug.is_empty() {
            continue;
        }

        if manager.get_by_slug(&discovered_slug)?.is_some() {
            continue;
        }

        if let Some(catalog_id) = find_catalog_match_id(conn, &discovered_slug)? {
            if manager.get_by_slug(&catalog_id)?.is_some() {
                continue;
            }

            let auth_type = load_curated_auth_type(conn, &catalog_id)?;
            let category = load_curated_category(conn, &catalog_id)?;
            let env_meta = load_curated_env_meta(conn, &catalog_id)?;
            let persisted_env = persistable_envs(&discovered.config.env, &env_meta);
            let server_config = match build_server_config(
                &discovered.config,
                auth_type,
                env_meta.clone(),
                persisted_env,
            ) {
                Some(server_config) => server_config,
                None => continue,
            };

            let installed = manager.install_curated_mcp(&catalog_id)?;
            upsert_catalog_server_config(&manager, &catalog_id, server_config)?;
            set_integration_category(conn, &catalog_id, category.as_deref())?;

            if let Some(secret) = build_secret_entry(
                &installed,
                filter_secret_envs(&discovered.config.env, &env_meta),
            )? {
                result.secrets.push(secret);
            }
            result.imported_count += 1;
            continue;
        }

        let env_meta = discovered
            .config
            .env
            .keys()
            .map(|name| {
                (
                    name.clone(),
                    EnvVarMeta {
                        is_secret: true,
                        is_required: false,
                        description: None,
                    },
                )
            })
            .collect::<HashMap<_, _>>();

        let server_config = match build_server_config(
            &discovered.config,
            AuthType::None,
            env_meta,
            BTreeMap::new(),
        ) {
            Some(server_config) => server_config,
            None => continue,
        };

        let installed = install_custom_external_mcp(
            &manager,
            &discovered.name,
            &discovered_slug,
            server_config,
        )?;

        if let Some(secret) = build_secret_entry(&installed, discovered.config.env.clone())? {
            result.secrets.push(secret);
        }
        result.imported_count += 1;
    }

    Ok(result)
}

fn discover_external_mcps() -> Vec<DiscoveredExternalMcp> {
    external_config_paths()
        .into_iter()
        .filter_map(|path| read_external_config(&path))
        .flat_map(|config| config.mcp_servers.into_iter())
        .map(|(name, config)| DiscoveredExternalMcp { name, config })
        .collect()
}

fn external_config_paths() -> Vec<PathBuf> {
    let Some(home_dir) = env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };

    // Claude Code CLI only (~/.claude.json). Claude Desktop's config lives in
    // that app's Application Support container, and reading it fired macOS's
    // "access data from other apps" prompt on every launch, the principal
    // ruled the desktop config out of discovery entirely.
    vec![home_dir.join(".claude.json")]
}

fn read_external_config(path: &Path) -> Option<ExternalMcpConfigFile> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<ExternalMcpConfigFile>(&raw).ok()
}

fn is_proxy_server(discovered: &DiscoveredExternalMcp) -> bool {
    if slugify(&discovered.name) == "proxy" {
        return true;
    }

    let Some(url) = discovered
        .config
        .url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return false;
    };

    let Ok(parsed) = Url::parse(url) else {
        return false;
    };

    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let port_matches = parsed.port_or_known_default() == Some(PROXY_MCP_PORT);
    let path = parsed.path();
    let path_matches = path.ends_with("/mcp/proxy")
        || path.ends_with("/mcp/party")
        || path.ends_with("/proxy/mcp")
        || path.ends_with("/party/mcp");

    (host == "localhost" || host == "127.0.0.1" || host == "::1") && (port_matches || path_matches)
}

fn find_catalog_match_id(
    conn: &Connection,
    discovered_slug: &str,
) -> Result<Option<String>, IntegrationError> {
    let mut stmt = conn
        .prepare("SELECT id, name FROM mcps ORDER BY ordering ASC, id ASC")
        .map_err(|e| {
            IntegrationError::Other(format!("Failed to prepare catalog match query: {}", e))
        })?;

    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| IntegrationError::Other(format!("Failed to query catalog entries: {}", e)))?;

    let mut exact_id_match: Option<String> = None;
    let mut name_match: Option<String> = None;
    let mut last_segment_match: Option<String> = None;

    for row in rows {
        let (id, name) =
            row.map_err(|e| IntegrationError::Other(format!("Catalog match row error: {}", e)))?;

        if exact_id_match.is_none() && id.eq_ignore_ascii_case(discovered_slug) {
            exact_id_match = Some(id.clone());
        }

        if name_match.is_none() && slugify(&name) == discovered_slug {
            name_match = Some(id.clone());
        }

        if last_segment_match.is_none() {
            if let Some(last_segment) = id.rsplit('/').next() {
                if slugify(last_segment) == discovered_slug {
                    last_segment_match = Some(id.clone());
                }
            }
        }
    }

    Ok(exact_id_match.or(name_match).or(last_segment_match))
}

fn load_curated_auth_type(conn: &Connection, mcp_id: &str) -> Result<AuthType, IntegrationError> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT auth_type FROM mcps WHERE id = ?1 LIMIT 1",
            params![mcp_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| {
            IntegrationError::Other(format!("Failed to query curated auth type: {}", e))
        })?;

    Ok(raw.as_deref().map(AuthType::from).unwrap_or(AuthType::None))
}

fn load_curated_category(
    conn: &Connection,
    mcp_id: &str,
) -> Result<Option<String>, IntegrationError> {
    conn.query_row(
        "SELECT category FROM mcps WHERE id = ?1 LIMIT 1",
        params![mcp_id],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .map_err(|e| IntegrationError::Other(format!("Failed to query curated category: {}", e)))
    .map(|value| value.flatten().and_then(normalize_string))
}

fn load_curated_env_meta(
    conn: &Connection,
    mcp_id: &str,
) -> Result<HashMap<String, EnvVarMeta>, IntegrationError> {
    let mut stmt = conn
        .prepare(
            r#"SELECT name, description, is_required, is_secret
               FROM mcp_env_vars
               WHERE mcp_id = ?1
               ORDER BY ordering ASC, id ASC"#,
        )
        .map_err(|e| IntegrationError::Other(format!("Failed to prepare env var query: {}", e)))?;

    let rows = stmt
        .query_map(params![mcp_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, bool>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })
        .map_err(|e| IntegrationError::Other(format!("Failed to query env vars: {}", e)))?;

    let mut env_meta = HashMap::new();
    for row in rows {
        let (name, description, is_required, is_secret) =
            row.map_err(|e| IntegrationError::Other(format!("Env var row error: {}", e)))?;
        env_meta.insert(
            name,
            EnvVarMeta {
                is_secret,
                is_required,
                description: description.and_then(normalize_string),
            },
        );
    }

    Ok(env_meta)
}

fn build_server_config(
    discovered: &ExternalMcpServerConfig,
    auth_type: AuthType,
    env_meta: HashMap<String, EnvVarMeta>,
    env: BTreeMap<String, String>,
) -> Option<McpServerConfig> {
    let normalized_type = discovered.server_type.trim().to_ascii_lowercase();

    match normalized_type.as_str() {
        "stdio" => {
            let command = discovered
                .command
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())?
                .to_string();

            let env_meta = env_meta
                .into_iter()
                .collect::<BTreeMap<String, EnvVarMeta>>();

            Some(McpServerConfig::Stdio {
                command,
                args: discovered.args.clone(),
                env,
                env_meta,
                auth_type,
                oauth_config: None,
            })
        }
        "http" => {
            let url = discovered
                .url
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())?
                .to_string();

            Some(McpServerConfig::Http {
                url,
                headers: BTreeMap::new(),
                auth_type,
                oauth_config: None,
            })
        }
        _ => None,
    }
}

fn persistable_envs(
    env: &BTreeMap<String, String>,
    env_meta: &HashMap<String, EnvVarMeta>,
) -> BTreeMap<String, String> {
    env.iter()
        .filter_map(|(name, value)| {
            let normalized_name = name.trim();
            let normalized_value = value.trim();
            let is_secret = env_meta
                .get(normalized_name)
                .map(|meta| meta.is_secret)
                .unwrap_or(false);

            if normalized_name.is_empty() || normalized_value.is_empty() || is_secret {
                None
            } else {
                Some((normalized_name.to_string(), value.clone()))
            }
        })
        .collect()
}

fn upsert_catalog_server_config(
    manager: &IntegrationManager<'_>,
    slug: &str,
    server_config: McpServerConfig,
) -> Result<(), IntegrationError> {
    let catalog_path = manager.resolve_data_dir()?.join("mcp.json");
    let mut catalog = load_or_create_mcp_catalog(&catalog_path)?;
    catalog.mcp_servers.insert(slug.to_string(), server_config);
    write_mcp_catalog(&catalog_path, &catalog)?;
    manager.sync_from_mcp_catalog(&catalog)
}

fn install_custom_external_mcp(
    manager: &IntegrationManager<'_>,
    name: &str,
    slug: &str,
    server_config: McpServerConfig,
) -> Result<Integration, IntegrationError> {
    upsert_catalog_server_config(manager, slug, server_config)?;
    manager.set_name_by_slug(slug, name)?;
    manager.get_by_slug(slug)?.ok_or_else(|| {
        IntegrationError::Other("Imported integration could not be loaded".to_string())
    })
}

fn set_integration_category(
    conn: &Connection,
    slug: &str,
    category: Option<&str>,
) -> Result<(), IntegrationError> {
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "UPDATE integrations SET category = ?1, updated_at = ?2 WHERE slug = ?3",
        params![category, now, slug],
    )
    .map_err(|e| {
        IntegrationError::Other(format!("Failed to persist integration category: {}", e))
    })?;
    Ok(())
}

fn filter_secret_envs(
    env: &BTreeMap<String, String>,
    env_meta: &HashMap<String, EnvVarMeta>,
) -> BTreeMap<String, String> {
    env.iter()
        .filter_map(|(name, value)| {
            let normalized_name = name.trim();
            let normalized_value = value.trim();
            let is_secret = env_meta
                .get(normalized_name)
                .map(|meta| meta.is_secret)
                .unwrap_or(false);

            if !is_secret || normalized_name.is_empty() || normalized_value.is_empty() {
                None
            } else {
                Some((normalized_name.to_string(), value.clone()))
            }
        })
        .collect()
}

fn build_secret_entry(
    integration: &Integration,
    secrets: BTreeMap<String, String>,
) -> Result<Option<ImportSecret>, IntegrationError> {
    let secrets = secrets
        .into_iter()
        .filter_map(|(name, value)| {
            let normalized_name = name.trim();
            let normalized_value = value.trim();
            if normalized_name.is_empty() || normalized_value.is_empty() {
                None
            } else {
                Some((normalized_name.to_string(), value))
            }
        })
        .collect::<BTreeMap<_, _>>();

    if secrets.is_empty() {
        return Ok(None);
    }

    Ok(Some(ImportSecret {
        integration_id: integration.id.clone(),
        credential_key: format!("mcp-{}", integration.slug),
        secrets_json: serde_json::to_string(&secrets)?,
    }))
}

fn slugify(text: &str) -> String {
    text.to_lowercase()
        .replace(' ', "-")
        .chars()
        .filter(|ch| ch.is_alphanumeric() || *ch == '-')
        .collect()
}

fn normalize_string(value: String) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}
