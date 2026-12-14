//! MCP Registry fetch and mapping helpers.

use std::collections::HashSet;
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::header::{HeaderValue, RETRY_AFTER};
use reqwest::{Client, StatusCode};
use serde::Deserialize;

use crate::IntegrationError;

use super::schema::RegistryEntry;

const MCP_REGISTRY_BASE_URL: &str = "https://registry.modelcontextprotocol.io";
const MCP_REGISTRY_SERVERS_PATH: &str = "/v0.1/servers";
const MCP_REGISTRY_PAGE_LIMIT: &str = "100";

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_PAGE_DELAY: Duration = Duration::from_millis(150);
const DEFAULT_RETRY_BASE_DELAY: Duration = Duration::from_secs(1);
const DEFAULT_MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
const DEFAULT_MAX_RETRIES_PER_PAGE: usize = 5;
const MAX_ERROR_BODY_CHARS: usize = 200;

#[derive(Debug, Clone)]
struct RegistryFetchConfig {
    page_limit: &'static str,
    page_delay: Duration,
    retry_base_delay: Duration,
    max_retry_delay: Duration,
    max_retries_per_page: usize,
}

impl Default for RegistryFetchConfig {
    fn default() -> Self {
        Self {
            page_limit: MCP_REGISTRY_PAGE_LIMIT,
            page_delay: DEFAULT_PAGE_DELAY,
            retry_base_delay: DEFAULT_RETRY_BASE_DELAY,
            max_retry_delay: DEFAULT_MAX_RETRY_DELAY,
            max_retries_per_page: DEFAULT_MAX_RETRIES_PER_PAGE,
        }
    }
}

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

/// Fetch the entire MCP Registry (version=latest), following cursor pagination
/// with max page size, gentle inter-page pacing, and bounded 429/5xx retries.
pub async fn fetch_registry(client: &Client) -> Result<Vec<RegistryEntry>, IntegrationError> {
    fetch_registry_from_base_url(
        client,
        MCP_REGISTRY_BASE_URL,
        &RegistryFetchConfig::default(),
    )
    .await
}

/// Fetch the registry using a bounded default reqwest client.
pub async fn fetch_registry_with_default_client() -> Result<Vec<RegistryEntry>, IntegrationError> {
    let client = Client::builder()
        .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
        .timeout(DEFAULT_REQUEST_TIMEOUT)
        .user_agent(concat!("Proxy/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| {
            IntegrationError::Other(format!("Failed to build MCP Registry client: {e}"))
        })?;
    fetch_registry(&client).await
}

async fn fetch_registry_from_base_url(
    client: &Client,
    base_url: &str,
    config: &RegistryFetchConfig,
) -> Result<Vec<RegistryEntry>, IntegrationError> {
    let endpoint = format!(
        "{}{}",
        base_url.trim_end_matches('/'),
        MCP_REGISTRY_SERVERS_PATH
    );
    let mut cursor: Option<String> = None;
    let mut seen_cursors: HashSet<String> = HashSet::new();
    let mut entries = Vec::new();
    let mut page_index: usize = 0;

    loop {
        if page_index > 0 && !config.page_delay.is_zero() {
            tokio::time::sleep(config.page_delay).await;
        }

        let page = fetch_registry_page(client, &endpoint, cursor.as_deref(), config).await?;

        entries.extend(
            page.servers
                .into_iter()
                .map(map_registry_entry)
                .collect::<Result<Vec<_>, _>>()?,
        );

        let next_cursor = page
            .metadata
            .and_then(|metadata| metadata.next_cursor)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());

        match next_cursor {
            Some(next) if seen_cursors.insert(next.clone()) => {
                cursor = Some(next);
                page_index += 1;
            }
            Some(repeated) => {
                tracing::warn!(
                    cursor = %repeated,
                    page_index,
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
    endpoint: &str,
    cursor: Option<&str>,
    config: &RegistryFetchConfig,
) -> Result<RegistryServersResponse, IntegrationError> {
    for attempt in 0..=config.max_retries_per_page {
        let mut query: Vec<(&str, &str)> =
            vec![("version", "latest"), ("limit", config.page_limit)];
        if let Some(cursor_value) = cursor {
            query.push(("cursor", cursor_value));
        }

        let response = match client.get(endpoint).query(&query).send().await {
            Ok(response) => response,
            Err(err) => {
                if attempt < config.max_retries_per_page && is_retryable_transport_error(&err) {
                    let delay =
                        backoff_delay(config.retry_base_delay, config.max_retry_delay, attempt);
                    tracing::debug!(
                        attempt = attempt + 1,
                        delay_ms = delay.as_millis() as u64,
                        error = %err,
                        "MCP Registry request failed transiently; retrying"
                    );
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    continue;
                }
                return Err(IntegrationError::Other(format!(
                    "MCP Registry request failed: {err}"
                )));
            }
        };

        let status = response.status();
        if status.is_success() {
            return response.json().await.map_err(|e| {
                IntegrationError::Other(format!("Failed to parse MCP Registry response: {e}"))
            });
        }

        if is_retryable_status(status) && attempt < config.max_retries_per_page {
            let delay = retry_delay_for_response(
                response.headers().get(RETRY_AFTER),
                config.retry_base_delay,
                config.max_retry_delay,
                attempt,
            );
            tracing::debug!(
                status = %status,
                attempt = attempt + 1,
                delay_ms = delay.as_millis() as u64,
                "MCP Registry page fetch rate-limited or transiently unavailable; retrying"
            );
            drop(response);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            continue;
        }

        let body = response.text().await.unwrap_or_default();
        let summary = summarize_error_body(&body);
        return if summary.is_empty() {
            Err(IntegrationError::Other(format!(
                "MCP Registry returned {status}"
            )))
        } else {
            Err(IntegrationError::Other(format!(
                "MCP Registry returned {status}: {summary}"
            )))
        };
    }

    Err(IntegrationError::Other(
        "MCP Registry request exhausted retries".to_string(),
    ))
}

fn is_retryable_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::REQUEST_TIMEOUT
        || status.is_server_error()
}

fn is_retryable_transport_error(err: &reqwest::Error) -> bool {
    err.is_timeout() || err.is_connect() || err.is_request()
}

fn retry_delay_for_response(
    retry_after: Option<&HeaderValue>,
    base_delay: Duration,
    max_delay: Duration,
    attempt: usize,
) -> Duration {
    if let Some(parsed) = retry_after.and_then(|value| parse_retry_after(value, Utc::now())) {
        if !parsed.is_zero() {
            return parsed.min(max_delay);
        }
    }
    backoff_delay(base_delay, max_delay, attempt)
}

fn parse_retry_after(header: &HeaderValue, now: DateTime<Utc>) -> Option<Duration> {
    let raw = header.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(seconds) = raw.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    if let Ok(http_date) = DateTime::parse_from_rfc2822(raw) {
        let delta = http_date.with_timezone(&Utc).signed_duration_since(now);
        return Some(delta.to_std().unwrap_or(Duration::ZERO));
    }
    None
}

fn backoff_delay(base_delay: Duration, max_delay: Duration, attempt: usize) -> Duration {
    let shift = attempt.min(16) as u32;
    let multiplier = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
    base_delay.saturating_mul(multiplier).min(max_delay)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_registry(
        responses: Vec<(&'static str, &'static str, &'static str)>,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_requests = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen_requests);
        let queue = Arc::new(Mutex::new(responses.into_iter()));

        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or_default().to_string();
                seen_clone.lock().unwrap().push(first_line);

                let next_resp = queue.lock().unwrap().next();
                let Some((status, extra_headers, body)) = next_resp else {
                    break;
                };
                let http = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(http.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        (format!("http://{addr}"), seen_requests)
    }

    fn fast_config(max_retries_per_page: usize) -> RegistryFetchConfig {
        RegistryFetchConfig {
            page_limit: MCP_REGISTRY_PAGE_LIMIT,
            page_delay: Duration::ZERO,
            retry_base_delay: Duration::from_millis(1),
            max_retry_delay: Duration::from_millis(10),
            max_retries_per_page,
        }
    }

    #[tokio::test]
    async fn fetch_registry_paginates_with_limit_100_and_retries_429_and_503() {
        let page1 = r#"{"servers":[{"server":{"name":"io.example/one","title":"One"}}],"metadata":{"nextCursor":"cursor-2"}}"#;
        let html_429 = "<html>\r\n<head><title>429 Too Many Requests</title></head>\r\n<body><h1>429</h1></body>\r\n</html>";
        let page2 =
            r#"{"servers":[{"server":{"name":"io.example/two","title":"Two"}}],"metadata":{}}"#;

        let (base_url, seen) = spawn_mock_registry(vec![
            ("200 OK", "Content-Type: application/json\r\n", page1),
            (
                "429 Too Many Requests",
                "Content-Type: text/html\r\nRetry-After: 1\r\n",
                html_429,
            ),
            (
                "503 Service Unavailable",
                "Content-Type: text/plain\r\n",
                "busy",
            ),
            ("200 OK", "Content-Type: application/json\r\n", page2),
        ])
        .await;

        let client = Client::new();
        let entries = fetch_registry_from_base_url(&client, &base_url, &fast_config(3))
            .await
            .expect("should recover from 429 and 503");

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "io.example/one");
        assert_eq!(entries[1].name, "io.example/two");

        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[0].contains("/v0.1/servers?version=latest&limit=100 "));
        assert!(requests[1].contains("/v0.1/servers?version=latest&limit=100&cursor=cursor-2 "));
        assert!(requests[3].contains("/v0.1/servers?version=latest&limit=100&cursor=cursor-2 "));
    }

    #[tokio::test]
    async fn fetch_registry_exhausted_429_returns_single_line_summary() {
        let html_429 = "<html>\r\n<head><title>429 Too Many Requests</title></head>\r\n<body><center><h1>429 Too Many Requests</h1></center></body>\r\n</html>";
        let (base_url, seen) = spawn_mock_registry(vec![
            (
                "429 Too Many Requests",
                "Content-Type: text/html\r\n",
                html_429,
            ),
            (
                "429 Too Many Requests",
                "Content-Type: text/html\r\n",
                html_429,
            ),
        ])
        .await;

        let client = Client::new();
        let err = fetch_registry_from_base_url(&client, &base_url, &fast_config(1))
            .await
            .expect_err("should fail once retries are exhausted");
        let msg = err.to_string();

        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(
            msg.contains("429 Too Many Requests"),
            "unexpected error: {msg}"
        );
        assert!(
            !msg.contains('\n') && !msg.contains('\r'),
            "error contained newlines: {msg}"
        );
    }

    #[tokio::test]
    async fn fetch_registry_does_not_retry_non_retryable_4xx() {
        let (base_url, seen) = spawn_mock_registry(vec![
            ("404 Not Found", "Content-Type: text/plain\r\n", "missing"),
            (
                "200 OK",
                "Content-Type: application/json\r\n",
                r#"{"servers":[]}"#,
            ),
        ])
        .await;

        let client = Client::new();
        let err = fetch_registry_from_base_url(&client, &base_url, &fast_config(3))
            .await
            .expect_err("404 must fail immediately");

        assert_eq!(seen.lock().unwrap().len(), 1);
        assert!(err.to_string().contains("404 Not Found"));
    }

    #[tokio::test]
    async fn fetch_registry_stops_on_repeated_cursor_cycle() {
        let page = r#"{"servers":[{"server":{"name":"io.example/one"}}],"metadata":{"nextCursor":"same-cursor"}}"#;
        let (base_url, seen) = spawn_mock_registry(vec![
            ("200 OK", "Content-Type: application/json\r\n", page),
            ("200 OK", "Content-Type: application/json\r\n", page),
        ])
        .await;

        let client = Client::new();
        let entries = fetch_registry_from_base_url(&client, &base_url, &fast_config(2))
            .await
            .expect("repeated cursor should terminate cleanly");

        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(entries.len(), 2);
    }

    #[test]
    fn parse_retry_after_handles_seconds_and_http_date() {
        let now = DateTime::parse_from_rfc3339("2026-12-14T17:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let secs = HeaderValue::from_static("7");
        assert_eq!(parse_retry_after(&secs, now), Some(Duration::from_secs(7)));

        let http_date = HeaderValue::from_static("Mon, 14 Dec 2026 17:00:12 GMT");
        assert_eq!(
            parse_retry_after(&http_date, now),
            Some(Duration::from_secs(12))
        );

        let past_date = HeaderValue::from_static("Mon, 14 Dec 2026 16:59:50 GMT");
        assert_eq!(parse_retry_after(&past_date, now), Some(Duration::ZERO));
    }

    #[test]
    fn summarize_error_body_collapses_whitespace_and_truncates() {
        let raw = "<html>\r\n  <head><title>429</title></head>\n\t<body>nginx</body>\r\n</html>";
        assert_eq!(
            summarize_error_body(raw),
            "<html> <head><title>429</title></head> <body>nginx</body> </html>"
        );
        let long = "a".repeat(MAX_ERROR_BODY_CHARS + 25);
        let summarized = summarize_error_body(&long);
        assert_eq!(summarized.len(), MAX_ERROR_BODY_CHARS + 3);
        assert!(summarized.ends_with("..."));
    }
}
