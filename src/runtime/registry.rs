//! MCP Registry fetch and mapping helpers.

use std::collections::HashSet;
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::header::{HeaderValue, RETRY_AFTER};
use reqwest::{Client, StatusCode};
use serde::Deserialize;

use crate::IntegrationError;

use super::schema::RegistryEntry;

const MCP_REGISTRY_SERVERS: &str = "https://registry.modelcontextprotocol.io/v0.1/servers";
const MAX_RETRIES_PER_PAGE: u32 = 5;
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
const MAX_ERROR_BODY_CHARS: usize = 200;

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

/// Fetch the registry using a bounded default reqwest client.
pub async fn fetch_registry_with_default_client() -> Result<Vec<RegistryEntry>, IntegrationError> {
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .user_agent(concat!("Proxy/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| {
            IntegrationError::Other(format!("Failed to build MCP Registry client: {e}"))
        })?;
    fetch_registry(&client).await
}

/// Fetch the latest registry entries, following each distinct cursor once.
pub async fn fetch_registry(client: &Client) -> Result<Vec<RegistryEntry>, IntegrationError> {
    let mut cursor: Option<String> = None;
    let mut seen_cursors: HashSet<String> = HashSet::new();
    let mut entries = Vec::new();

    loop {
        let page = fetch_registry_page(client, cursor.as_deref()).await?;
        for server in page.servers {
            entries.push(map_registry_entry(server)?);
        }

        let next_cursor = page
            .metadata
            .and_then(|metadata| metadata.next_cursor)
            .filter(|value| !value.trim().is_empty());

        match next_cursor {
            Some(next) if seen_cursors.insert(next.clone()) => {
                cursor = Some(next);
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            Some(repeated) => {
                tracing::warn!(
                    cursor = %repeated,
                    "MCP Registry pagination repeated a cursor; stopping sync cleanly"
                );
                break;
            }
            None => break,
        }
    }

    Ok(entries)
}

async fn fetch_registry_page(
    client: &Client,
    cursor: Option<&str>,
) -> Result<RegistryServersResponse, IntegrationError> {
    let mut url = reqwest::Url::parse(MCP_REGISTRY_SERVERS).expect("valid registry URL");
    url.query_pairs_mut()
        .append_pair("version", "latest")
        .append_pair("limit", "100");
    if let Some(cursor) = cursor {
        url.query_pairs_mut().append_pair("cursor", cursor);
    }

    let mut retries = 0;
    loop {
        let mut retry_after = None;
        let result = match client.get(url.clone()).send().await {
            Ok(response) if response.status().is_success() => response.json().await.map(Some),
            Ok(response) => {
                let status = response.status();
                if retries == MAX_RETRIES_PER_PAGE || !is_retryable_status(status) {
                    let body = response.text().await.unwrap_or_default();
                    let summary = summarize_error_body(&body);
                    let mut message = format!("MCP Registry returned {status}");
                    if !summary.is_empty() {
                        message.push_str(": ");
                        message.push_str(&summary);
                    }
                    return Err(IntegrationError::Other(message));
                }
                retry_after = response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(parse_retry_after);
                tracing::debug!(%status, retries, "Retrying MCP Registry page");
                Ok(None)
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(Some(page)) => return Ok(page),
            Ok(None) => {}
            Err(error)
                if retries < MAX_RETRIES_PER_PAGE && is_retryable_transport_error(&error) =>
            {
                tracing::debug!(%error, retries, "Retrying MCP Registry page");
            }
            Err(error) => {
                return Err(IntegrationError::Other(format!(
                    "MCP Registry page failed: {error}"
                )))
            }
        }
        let delay = retry_after
            .filter(|delay| !delay.is_zero())
            .unwrap_or_else(|| Duration::from_secs(1 << retries))
            .min(MAX_RETRY_DELAY);
        tokio::time::sleep(delay).await;
        retries += 1;
    }
}

fn is_retryable_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::REQUEST_TIMEOUT
        || status.is_server_error()
}

fn is_retryable_transport_error(err: &reqwest::Error) -> bool {
    err.is_timeout() || err.is_connect() || err.is_request()
}

fn parse_retry_after(header: &HeaderValue) -> Option<Duration> {
    let raw = header.to_str().ok()?.trim();
    if let Ok(seconds) = raw.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    DateTime::parse_from_rfc2822(raw)
        .ok()?
        .signed_duration_since(Utc::now())
        .to_std()
        .ok()
}

fn summarize_error_body(body: &str) -> String {
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let truncated: String = chars.by_ref().take(MAX_ERROR_BODY_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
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
