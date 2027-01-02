//! Native macOS Messages MCP surface.

pub mod toolbox;
pub mod tools;

use async_trait::async_trait;
use std::sync::Arc;

#[async_trait]
pub trait MessageApprovalHost: Send + Sync {
    async fn propose(
        self: Arc<Self>,
        request: crate::messages::SendRequest,
        caller: ToolCaller,
        agent: Option<String>,
        seat: Option<String>,
    ) -> Result<serde_json::Value, String>;
}

use proxy_node_server::mcp_protocol::{
    ServerInfo, ToolCallRequest, ToolCallResult, ToolCaller, ToolDefinition, ToolGrant,
};
use proxy_node_server::mcp_server::McpToolSurface;

pub struct MessagesToolSurface {
    tools: Vec<ToolDefinition>,
    host: Arc<dyn MessageApprovalHost>,
}

impl MessagesToolSurface {
    pub fn new(host: Arc<dyn MessageApprovalHost>) -> Self {
        Self {
            tools: toolbox::all_tools(),
            host,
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

    fn participant_grant(&self, _: &str) -> ToolGrant {
        // A writer seat may PROPOSE a message. MessageApprovalHost stages the
        // Move and the owner approves it. Remote callers are narrowed to Seat by
        // the tunnel, so a guest still cannot see messages_send.
        ToolGrant::Writer
    }

    fn allows_unattributed_owner(&self) -> bool {
        false
    }

    fn harness_seat_may_call(&self, name: &str) -> bool {
        name != "messages_send" && self.tools.iter().any(|tool| tool.name == name)
    }

    fn map_writer_may_call(&self, name: &str) -> bool {
        // messages_send reaches MessageApprovalHost, never the send path directly.
        self.tools.iter().any(|tool| tool.name == name)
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
        agent_id: Option<String>,
        participant_id: Option<String>,
    ) -> ToolCallResult {
        tools::handle_tool_call(call, self.host.clone(), agent_id, participant_id).await
    }
}
