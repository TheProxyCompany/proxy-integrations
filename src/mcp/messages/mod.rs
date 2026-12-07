//! Native macOS Messages MCP surface.

pub mod toolbox;
pub mod tools;

use async_trait::async_trait;

use proxy_node_server::mcp_protocol::{
    ServerInfo, ToolCallRequest, ToolCallResult, ToolDefinition,
};
use proxy_node_server::mcp_server::McpToolSurface;

pub struct MessagesToolSurface {
    tools: Vec<ToolDefinition>,
}

impl Default for MessagesToolSurface {
    fn default() -> Self {
        Self::new()
    }
}

impl MessagesToolSurface {
    pub fn new() -> Self {
        Self {
            tools: toolbox::all_tools(),
        }
    }
}

#[async_trait]
impl McpToolSurface for MessagesToolSurface {
    fn name(&self) -> &'static str {
        "messages"
    }

    fn session_prefix(&self) -> &'static str {
        "messages-session-"
    }

    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: "messages".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            description: Some(
                "Read local Messages history and send through the signed Proxy app".to_string(),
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
        tools::handle_tool_call(call).await
    }
}
