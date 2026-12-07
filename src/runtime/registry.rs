//! MCP Registry fetch and mapping helpers.

use crate::IntegrationError;

use super::schema::RegistryEntry;
use reqwest::Client;
use serde::Deserialize;

const MCP_REGISTRY_BASE_URL: &str = "https://registry.modelcontextprotocol.io";
const MCP_REGISTRY_SERVERS_PATH: &str = "/v0.1/servers";

#[derive(Debug, Deserialize)]
struct RegistryServersResponse {
    #[serde(default)]
    servers: Vec<RegistryServerEnvelope>,
    metadata: Option<RegistryResponseMetadata>,
}

#[derive(Debug, Deserialize)]
struct RegistryResponseMetadata {
    #[serde(rename = "nextCursor")]
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RegistryServerEnvelope {
    server: RegistryServer,
    #[serde(rename = "_meta")]
    meta: Option<RegistryServerMeta>,
}

#[derive(Debug, Deserialize)]
struct RegistryServer {
    name: String,
    title: Option<String>,
    description: Option<String>,
    version: Option<String>,
    #[serde(rename = "websiteUrl")]
    website_url: Option<String>,
    repository: Option<RegistryRepository>,
    #[serde(default)]
    icons: Vec<RegistryIcon>,
    #[serde(default)]
    packages: Vec<serde_json::Value>,
    #[serde(default)]
    remotes: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct RegistryRepository {
    url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RegistryIcon {
    src: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RegistryServerMeta {
    #[serde(rename = "io.modelcontextprotocol.registry/official")]
    official: Option<RegistryOfficialMeta>,
    #[serde(rename = "io.modelcontextprotocol.registry/publisher-provided")]
    publisher_provided: Option<RegistryPublisherMeta>,
}

#[derive(Debug, Deserialize)]
struct RegistryOfficialMeta {
    #[serde(rename = "publishedAt")]
    published_at: Option<String>,
    #[serde(rename = "updatedAt")]
    updated_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RegistryPublisherMeta {
    categories: Option<Vec<String>>,
    keywords: Option<Vec<String>>,
    author: Option<String>,
}

/// Fetch the entire MCP Registry (version=latest), following cursor pagination.
pub async fn fetch_registry(client: &Client) -> Result<Vec<RegistryEntry>, IntegrationError> {
    let endpoint = format!("{MCP_REGISTRY_BASE_URL}{MCP_REGISTRY_SERVERS_PATH}");
    let mut cursor: Option<String> = None;
    let mut entries = Vec::new();

    loop {
        let request = if let Some(cursor_value) = cursor.as_deref() {
            client
                .get(&endpoint)
                .query(&[("version", "latest"), ("cursor", cursor_value)])
        } else {
            client.get(&endpoint).query(&[("version", "latest")])
        };

        let response = request
            .send()
            .await
            .map_err(|e| IntegrationError::Other(format!("MCP Registry request failed: {}", e)))?;

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(IntegrationError::Other(format!(
                "MCP Registry returned {}: {}",
                status, body
            )));
        }

        let page: RegistryServersResponse = response.json().await.map_err(|e| {
            IntegrationError::Other(format!("Failed to parse MCP Registry response: {}", e))
        })?;

        entries.extend(
            page.servers
                .into_iter()
                .map(map_registry_entry)
                .collect::<Result<Vec<_>, _>>()?,
        );

        cursor = page
            .metadata
            .and_then(|metadata| metadata.next_cursor)
            .filter(|value| !value.trim().is_empty());

        if cursor.is_none() {
            break;
        }
    }

    Ok(entries)
}

/// Fetch the registry using a default reqwest client.
pub async fn fetch_registry_with_default_client() -> Result<Vec<RegistryEntry>, IntegrationError> {
    let client = Client::new();
    fetch_registry(&client).await
}

fn map_registry_entry(envelope: RegistryServerEnvelope) -> Result<RegistryEntry, IntegrationError> {
    let RegistryServerEnvelope { server, meta } = envelope;
    let icon_url = server.icons.into_iter().find_map(|icon| icon.src);
    let repository_url = server.repository.and_then(|repo| repo.url);
    let packages_json = Some(serde_json::to_string(&server.packages)?);
    let remotes_json = Some(serde_json::to_string(&server.remotes)?);

    let publisher = meta.as_ref().and_then(|m| m.publisher_provided.as_ref());
    let official = meta.as_ref().and_then(|m| m.official.as_ref());

    Ok(RegistryEntry {
        name: server.name,
        title: server.title,
        description: server.description,
        version: server.version,
        icon_url,
        website_url: server.website_url,
        repository_url,
        packages_json,
        remotes_json,
        categories: join_csv(publisher.and_then(|p| p.categories.as_ref())),
        keywords: join_csv(publisher.and_then(|p| p.keywords.as_ref())),
        author: publisher.and_then(|p| p.author.clone()),
        published_at: official.and_then(|o| o.published_at.clone()),
        updated_at: official.and_then(|o| o.updated_at.clone()),
        cached_at: String::new(),
    })
}

fn join_csv(values: Option<&Vec<String>>) -> Option<String> {
    values.and_then(|values| {
        let items = values
            .iter()
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>();
        if items.is_empty() {
            None
        } else {
            Some(items.join(","))
        }
    })
}
