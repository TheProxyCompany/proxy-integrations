//! Proxy Feedback MCP surface.

#[allow(unused_imports)]
use crate::ToolCallResultExt as _;
pub mod toolbox;

use async_trait::async_trait;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

use proxy_node_server::mcp_protocol::{
    ServerInfo, ToolCallRequest, ToolCallResult, ToolDefinition,
};
use proxy_node_server::mcp_server::{McpToolSurface, RuntimeAgentInfo};

pub struct FeedbackToolSurface {
    tools: Vec<ToolDefinition>,
    context: toolbox::FeedbackToolContext,
}

impl FeedbackToolSurface {
    pub fn new(proxy_pool: Option<Arc<dyn toolbox::FeedbackHost>>, data_dir: PathBuf) -> Self {
        Self {
            tools: toolbox::tools(),
            context: toolbox::FeedbackToolContext {
                proxy_pool,
                data_dir,
            },
        }
    }
}

#[async_trait]
impl McpToolSurface for FeedbackToolSurface {
    fn name(&self) -> &'static str {
        "feedback"
    }

    fn session_prefix(&self) -> &'static str {
        "feedback-session-"
    }

    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: "proxy-feedback".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            description: Some(
                "Submit Proxy product feedback with diagnostic evidence and device context."
                    .to_string(),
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
        match &self.context.proxy_pool {
            Some(host) => host.participant_for_runtime_agent(agent),
            None => Ok(None),
        }
    }

    async fn handle_tool_call(
        &self,
        call: &ToolCallRequest,
        agent_id: Option<String>,
        participant_id: Option<String>,
    ) -> ToolCallResult {
        if call.name != "proxy_submit_feedback" {
            return ToolCallResult::error(format!("Unknown tool: {}", call.name));
        }
        toolbox::handle_submit_feedback(
            &self.context,
            call.arguments.clone().unwrap_or_else(|| json!({})),
            agent_id,
            participant_id,
        )
        .await
    }
}
