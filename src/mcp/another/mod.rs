//! Another.app MCP tool surface.
//!
//! Launches, focuses, and drives the local `Another.app` visual and editorial
//! comparison studio over its Streamable HTTP MCP server (`127.0.0.1:4789/mcp`
//! or the endpoint discovered from `~/Library/Application Support/Another/mcp.json`).

pub mod client;
pub mod toolbox;

use async_trait::async_trait;

use proxy_node_server::mcp_protocol::{
    ServerInfo, ToolCallRequest, ToolCallResult, ToolDefinition,
};
use proxy_node_server::mcp_server::McpToolSurface;

pub struct AnotherToolSurface {
    tools: Vec<ToolDefinition>,
    client: client::AnotherClient,
}

impl Default for AnotherToolSurface {
    fn default() -> Self {
        Self::new()
    }
}

impl AnotherToolSurface {
    pub fn new() -> Self {
        Self {
            tools: toolbox::all_tools(),
            client: client::AnotherClient::new(),
        }
    }

    pub fn with_endpoint(endpoint: impl Into<String>) -> Self {
        Self {
            tools: toolbox::all_tools(),
            client: client::AnotherClient::with_endpoint(endpoint),
        }
    }
}

#[async_trait]
impl McpToolSurface for AnotherToolSurface {
    fn name(&self) -> &'static str {
        "another"
    }

    fn session_prefix(&self) -> &'static str {
        "another-session-"
    }

    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: "another".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            description: Some(
                "Launch and drive Another.app for visual, icon, and editorial side-by-side comparisons."
                    .to_string(),
            ),
        }
    }

    fn all_tools(&self) -> Vec<ToolDefinition> {
        self.tools.clone()
    }

    async fn handle_tool_call(
        &self,
        call: &ToolCallRequest,
        _agent_id: Option<String>,
        _participant_id: Option<String>,
    ) -> ToolCallResult {
        toolbox::handle_tool_call(&self.client, call).await
    }
}
