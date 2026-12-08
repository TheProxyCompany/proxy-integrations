//! Phone-control MCP tool surface backed by a WebDriverAgent phone station.

pub mod toolbox;
pub mod tools;

use async_trait::async_trait;

use proxy_node_server::mcp_protocol::{
    ServerInfo, ToolCallRequest, ToolCallResult, ToolDefinition,
};
use proxy_node_server::mcp_server::McpToolSurface;

pub struct PhoneToolSurface {
    tools: Vec<ToolDefinition>,
}

impl Default for PhoneToolSurface {
    fn default() -> Self {
        Self::new()
    }
}

impl PhoneToolSurface {
    pub fn new() -> Self {
        Self {
            tools: toolbox::all_tools(),
        }
    }
}

#[async_trait]
impl McpToolSurface for PhoneToolSurface {
    fn name(&self) -> &'static str {
        "phone"
    }

    fn session_prefix(&self) -> &'static str {
        "phone-session-"
    }

    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: "phone".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            description: Some(
                "Phone-control tools backed by a WebDriverAgent phone station".to_string(),
            ),
        }
    }

    fn all_tools(&self) -> Vec<ToolDefinition> {
        self.tools.clone()
    }

    async fn handle_tool_call(
        &self,
        call: &ToolCallRequest,
        agent_id: Option<String>,
        participant_id: Option<String>,
    ) -> ToolCallResult {
        tools::handle_tool_call(call, agent_id, participant_id).await
    }
}
