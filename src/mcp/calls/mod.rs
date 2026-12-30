//! Native macOS Continuity call history MCP surface.
//!
//! The surface is read-only: it answers from a snapshot copy of the store and
//! never writes to it. A store this process may not read reports a permission
//! finding instead of an empty history.

pub mod toolbox;
pub mod tools;

use async_trait::async_trait;

use proxy_node_server::mcp_protocol::{
    ServerInfo, ToolCallRequest, ToolCallResult, ToolDefinition, ToolGrant,
};
use proxy_node_server::mcp_server::McpToolSurface;

pub struct CallsToolSurface {
    tools: Vec<ToolDefinition>,
}

impl Default for CallsToolSurface {
    fn default() -> Self {
        Self::new()
    }
}

impl CallsToolSurface {
    pub fn new() -> Self {
        Self {
            tools: toolbox::all_tools(),
        }
    }
}

#[async_trait]
impl McpToolSurface for CallsToolSurface {
    fn name(&self) -> &'static str {
        "calls"
    }

    fn session_prefix(&self) -> &'static str {
        "calls-session-"
    }

    fn participant_grant(&self, _: &str) -> ToolGrant {
        ToolGrant::Seat
    }

    fn allows_unattributed_owner(&self) -> bool {
        false
    }

    /// Every call tool is read-only, so a harness seat may use all of them.
    fn harness_seat_may_call(&self, name: &str) -> bool {
        self.tools.iter().any(|tool| tool.name == name)
    }

    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: "calls".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            description: Some(
                "Read local Continuity call history: phone and FaceTime calls with direction, duration and participants"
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
        agent_id: Option<String>,
        participant_id: Option<String>,
    ) -> ToolCallResult {
        tools::handle_tool_call(call, agent_id, participant_id).await
    }
}
