//! Local HTTP MCP client, discovery, health checks, and macOS app launch for Another.app.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const DEFAULT_ANOTHER_MCP_URL: &str = "http://127.0.0.1:4789/mcp";
pub const ANOTHER_BUNDLE_ID: &str = "com.theproxycompany.another";
const DEFAULT_OPEN_TIMEOUT_MS: u64 = 8_000;
const MAX_OPEN_TIMEOUT_MS: u64 = 30_000;
const PING_TIMEOUT: Duration = Duration::from_secs(2);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DiscoveryMetadata {
    pub endpoint: Option<String>,
    pub sse_endpoint: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub pid: Option<i32>,
    pub stdio_bridge: Option<String>,
    #[serde(default)]
    pub protocol_versions: Vec<String>,
    pub started_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AnotherStatus {
    pub installed: bool,
    pub running: bool,
    pub reachable: bool,
    pub endpoint: String,
    pub app_path: Option<String>,
    pub discovery_path: Option<String>,
    pub pid: Option<i32>,
    pub protocol_versions: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AnotherOpenResult {
    pub ok: bool,
    pub launched: bool,
    pub running: bool,
    pub reachable: bool,
    pub endpoint: String,
    pub app_path: Option<String>,
    pub pid: Option<i32>,
    pub protocol_versions: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct AnotherClient {
    http: reqwest::Client,
    endpoint_override: Option<String>,
}

impl Default for AnotherClient {
    fn default() -> Self {
        Self::new()
    }
}

impl AnotherClient {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            endpoint_override: None,
        }
    }

    pub fn with_endpoint(endpoint: impl Into<String>) -> Self {
        let mut client = Self::new();
        client.endpoint_override = Some(endpoint.into());
        client
    }

    pub fn discovery_file_path() -> Option<PathBuf> {
        #[cfg(target_os = "macos")]
        {
            dirs::home_dir().map(|home| {
                home.join("Library")
                    .join("Application Support")
                    .join("Another")
                    .join("mcp.json")
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            dirs::config_dir().map(|dir| dir.join("Another").join("mcp.json"))
        }
    }

    pub fn read_discovery_file(path: &Path) -> Option<DiscoveryMetadata> {
        let bytes = std::fs::read(path).ok()?;
        serde_json::from_slice::<DiscoveryMetadata>(&bytes).ok()
    }

    pub fn resolve_endpoint_from_parts(
        endpoint_override: Option<&str>,
        env_url: Option<&str>,
        discovery: Option<&DiscoveryMetadata>,
    ) -> String {
        if let Some(url) = endpoint_override
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return url.to_string();
        }
        if let Some(url) = env_url.map(str::trim).filter(|value| !value.is_empty()) {
            return url.to_string();
        }
        if let Some(meta) = discovery {
            if let Some(ep) = meta
                .endpoint
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                return ep.to_string();
            }
            if let Some(port) = meta.port.filter(|port| *port > 0) {
                let host = meta
                    .host
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("127.0.0.1");
                return format!("http://{host}:{port}/mcp");
            }
        }
        DEFAULT_ANOTHER_MCP_URL.to_string()
    }

    pub fn resolve_endpoint(&self) -> (String, Option<DiscoveryMetadata>, Option<PathBuf>) {
        let discovery_path = Self::discovery_file_path();
        let discovery = discovery_path
            .as_deref()
            .and_then(Self::read_discovery_file);
        let env_url = std::env::var("ANOTHER_MCP_URL").ok();
        let endpoint = Self::resolve_endpoint_from_parts(
            self.endpoint_override.as_deref(),
            env_url.as_deref(),
            discovery.as_ref(),
        );
        (endpoint, discovery, discovery_path)
    }

    pub fn find_app_bundle() -> Option<PathBuf> {
        if let Ok(raw) = std::env::var("ANOTHER_APP_PATH") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let candidate = PathBuf::from(trimmed);
                if candidate.exists() {
                    return Some(candidate);
                }
            }
        }

        let mut candidates = vec![PathBuf::from("/Applications/Another.app")];
        if let Some(home) = dirs::home_dir() {
            candidates.push(home.join("Applications").join("Another.app"));
            candidates.push(home.join("Documents").join("Another").join("Another.app"));
        }

        for candidate in candidates {
            if candidate.exists() {
                return Some(candidate);
            }
        }

        #[cfg(target_os = "macos")]
        {
            if let Ok(output) = std::process::Command::new("mdfind")
                .arg(format!(
                    "kMDItemCFBundleIdentifier == '{ANOTHER_BUNDLE_ID}'"
                ))
                .output()
            {
                if output.status.success() {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    for line in stdout.lines() {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            let path = PathBuf::from(trimmed);
                            if path.exists() {
                                return Some(path);
                            }
                        }
                    }
                }
            }
        }

        None
    }

    pub async fn ping(&self, endpoint: &str) -> bool {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "ping",
            "params": {}
        });
        let response = self
            .http
            .post(endpoint)
            .timeout(PING_TIMEOUT)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .json(&body)
            .send()
            .await;

        match response {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(payload) = resp.json::<Value>().await {
                    payload.get("error").is_none()
                } else {
                    true
                }
            }
            _ => false,
        }
    }

    pub async fn status(&self) -> AnotherStatus {
        let (endpoint, discovery, discovery_path) = self.resolve_endpoint();
        let reachable = self.ping(&endpoint).await;
        let app_path = Self::find_app_bundle();
        let installed = app_path.is_some() || reachable;
        let pid = discovery.as_ref().and_then(|meta| meta.pid);
        let protocol_versions = discovery
            .as_ref()
            .map(|meta| meta.protocol_versions.clone())
            .unwrap_or_default();

        AnotherStatus {
            installed,
            running: reachable,
            reachable,
            endpoint,
            app_path: app_path.map(|path| path.display().to_string()),
            discovery_path: discovery_path
                .filter(|path| path.exists())
                .map(|path| path.display().to_string()),
            pid: if reachable { pid } else { None },
            protocol_versions,
        }
    }

    pub async fn open_app(
        &self,
        bring_to_front: bool,
        wait_for_ready: bool,
        timeout_ms: Option<u64>,
    ) -> Result<AnotherOpenResult, String> {
        let (initial_endpoint, _, _) = self.resolve_endpoint();
        let already_reachable = self.ping(&initial_endpoint).await;
        let app_path = Self::find_app_bundle();

        let launched = if !already_reachable || bring_to_front {
            self.spawn_open_command(app_path.as_deref(), bring_to_front)
                .await?;
            !already_reachable
        } else {
            false
        };

        if wait_for_ready && !already_reachable {
            let budget = Duration::from_millis(
                timeout_ms
                    .unwrap_or(DEFAULT_OPEN_TIMEOUT_MS)
                    .clamp(500, MAX_OPEN_TIMEOUT_MS),
            );
            let deadline = Instant::now() + budget;
            loop {
                let (endpoint, discovery, _) = self.resolve_endpoint();
                if self.ping(&endpoint).await {
                    return Ok(AnotherOpenResult {
                        ok: true,
                        launched,
                        running: true,
                        reachable: true,
                        endpoint,
                        app_path: app_path.map(|path| path.display().to_string()),
                        pid: discovery.as_ref().and_then(|meta| meta.pid),
                        protocol_versions: discovery
                            .map(|meta| meta.protocol_versions)
                            .unwrap_or_default(),
                    });
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "Launched Another.app, but its local MCP server did not respond at {endpoint} within {} ms.",
                        budget.as_millis()
                    ));
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }

        let status = self.status().await;
        Ok(AnotherOpenResult {
            ok: status.reachable || !wait_for_ready,
            launched,
            running: status.running,
            reachable: status.reachable,
            endpoint: status.endpoint,
            app_path: status.app_path,
            pid: status.pid,
            protocol_versions: status.protocol_versions,
        })
    }

    async fn spawn_open_command(
        &self,
        app_path: Option<&Path>,
        bring_to_front: bool,
    ) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            let mut cmd = tokio::process::Command::new("/usr/bin/open");
            if !bring_to_front {
                cmd.arg("-g");
            }
            if let Some(path) = app_path {
                cmd.arg("-a").arg(path);
            } else {
                cmd.arg("-b").arg(ANOTHER_BUNDLE_ID);
            }

            let output = cmd
                .output()
                .await
                .map_err(|err| format!("Failed to invoke macOS open for Another.app: {err}"))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                let detail = if stderr.is_empty() {
                    format!("exit status {}", output.status)
                } else {
                    stderr
                };
                return Err(format!(
                    "Could not open Another.app ({detail}). Confirm Another.app is installed in /Applications, ~/Applications, or ~/Documents/Another/Another.app."
                ));
            }
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (app_path, bring_to_front);
            Err("Launching Another.app is only supported on macOS.".to_string())
        }
    }

    pub async fn call_remote_tool(
        &self,
        remote_tool_name: &str,
        arguments: Value,
        auto_launch: bool,
        bring_to_front_on_launch: bool,
    ) -> Result<Value, String> {
        let (mut endpoint, _, _) = self.resolve_endpoint();
        if auto_launch && !self.ping(&endpoint).await {
            let opened = self.open_app(bring_to_front_on_launch, true, None).await?;
            endpoint = opened.endpoint;
        }

        let rpc_body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": remote_tool_name,
                "arguments": arguments,
            }
        });

        let result = self.send_json_rpc(&endpoint, &rpc_body).await?;
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if let Some(structured) = result.get("structuredContent") {
            if is_error {
                let message = structured
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| structured.to_string());
                return Err(message);
            }
            return Ok(structured.clone());
        }

        if let Some(text) = result
            .get("content")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .and_then(|item| item.get("text"))
            .and_then(Value::as_str)
        {
            if is_error {
                return Err(text.to_string());
            }
            if let Ok(parsed) = serde_json::from_str::<Value>(text) {
                return Ok(parsed);
            }
            return Ok(json!({ "text": text }));
        }

        if is_error {
            return Err(format!(
                "Another.app returned an error for {remote_tool_name}."
            ));
        }

        Ok(result)
    }

    pub async fn read_resource(&self, uri: &str) -> Result<Value, String> {
        let (endpoint, _, _) = self.resolve_endpoint();
        let rpc_body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "resources/read",
            "params": {
                "uri": uri,
            }
        });

        let result = self.send_json_rpc(&endpoint, &rpc_body).await?;
        if let Some(text) = result
            .get("contents")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .and_then(|item| item.get("text"))
            .and_then(Value::as_str)
        {
            if let Ok(parsed) = serde_json::from_str::<Value>(text) {
                return Ok(parsed);
            }
            return Ok(json!({ "uri": uri, "text": text }));
        }

        Ok(result)
    }

    async fn send_json_rpc(&self, endpoint: &str, body: &Value) -> Result<Value, String> {
        let response = self
            .http
            .post(endpoint)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .json(body)
            .send()
            .await
            .map_err(|err| {
                format!(
                    "Another.app local MCP server is not reachable at {endpoint} ({err}). Call another_open to launch Another.app and retry."
                )
            })?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|err| format!("Failed reading response from Another.app: {err}"))?;

        if !status.is_success() {
            return Err(format!(
                "Another.app MCP server returned HTTP {status}: {text}"
            ));
        }

        let envelope: Value = serde_json::from_str(&text)
            .map_err(|err| format!("Invalid JSON-RPC response from Another.app: {err}"))?;

        if let Some(error) = envelope.get("error").filter(|value| !value.is_null()) {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Unknown JSON-RPC error from Another.app");
            return Err(message.to_string());
        }

        envelope
            .get("result")
            .cloned()
            .ok_or_else(|| "Another.app JSON-RPC response was missing a result field.".to_string())
    }
}
