use crate::ToolCallResultExt;
use async_trait::async_trait;
use proxy_node_server::mcp_protocol::{
    ServerInfo, ToolCallRequest, ToolCallResult, ToolDefinition,
};
use proxy_node_server::mcp_server::{McpToolSurface, RuntimeAgentInfo};
use std::sync::Arc;

#[async_trait]
pub trait ImagesHost: Send + Sync {
    fn all_tools(&self) -> Vec<ToolDefinition>;
    fn participant_for_runtime_agent(
        &self,
        agent: &RuntimeAgentInfo,
    ) -> Result<Option<String>, String>;
    async fn handle_tool_call(
        &self,
        call: &ToolCallRequest,
        agent_id: Option<String>,
        participant_id: Option<String>,
    ) -> ToolCallResult;
}

pub struct ImagesToolSurface {
    host: Arc<dyn ImagesHost>,
    tools: Vec<ToolDefinition>,
}

impl ImagesToolSurface {
    pub fn new(host: Arc<dyn ImagesHost>) -> Self {
        Self {
            tools: host.all_tools(),
            host,
        }
    }
}

#[async_trait]
impl McpToolSurface for ImagesToolSurface {
    fn name(&self) -> &'static str {
        "images"
    }

    fn session_prefix(&self) -> &'static str {
        "images-session-"
    }

    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: "images".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            description: Some(
                "Generate and edit images using the configured image model.".to_string(),
            ),
        }
    }

    fn all_tools(&self) -> Vec<ToolDefinition> {
        self.tools.clone()
    }
    fn participant_for_runtime_agent(
        &self,
        agent: &RuntimeAgentInfo,
    ) -> Result<Option<String>, String> {
        self.host.participant_for_runtime_agent(agent)
    }
    async fn handle_tool_call(
        &self,
        call: &ToolCallRequest,
        agent_id: Option<String>,
        participant_id: Option<String>,
    ) -> ToolCallResult {
        if !self.tools.iter().any(|tool| tool.name == call.name) {
            return ToolCallResult::error(format!("Unknown tool: {}", call.name));
        }
        self.host
            .handle_tool_call(call, agent_id, participant_id)
            .await
    }
}
