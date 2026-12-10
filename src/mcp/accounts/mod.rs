//! Connected account MCP tool surfaces.

pub mod mail_host;
pub mod toolbox;
pub mod tools;

use std::sync::Arc;

use async_trait::async_trait;

use crate::mcp::accounts::mail_host::MailHost;
use proxy_node_server::mcp_protocol::{
    ServerInfo, ToolCallRequest, ToolCallResult, ToolDefinition, ToolGrant,
};
use proxy_node_server::mcp_server::McpToolSurface;

pub struct MailToolSurface {
    tools: Vec<ToolDefinition>,
    pool: Option<Arc<dyn MailHost>>,
}

pub struct CalendarToolSurface {
    tools: Vec<ToolDefinition>,
}

pub struct HealthToolSurface {
    tools: Vec<ToolDefinition>,
}

impl Default for MailToolSurface {
    fn default() -> Self {
        Self::new()
    }
}

impl MailToolSurface {
    pub fn new() -> Self {
        Self {
            tools: toolbox::mail::tools(),
            pool: None,
        }
    }

    pub fn with_host(pool: Arc<dyn MailHost>) -> Self {
        Self {
            tools: toolbox::mail::tools(),
            pool: Some(pool),
        }
    }
}

impl Default for CalendarToolSurface {
    fn default() -> Self {
        Self::new()
    }
}

impl CalendarToolSurface {
    pub fn new() -> Self {
        Self {
            tools: toolbox::calendar::tools(),
        }
    }
}

impl Default for HealthToolSurface {
    fn default() -> Self {
        Self::new()
    }
}

impl HealthToolSurface {
    pub fn new() -> Self {
        Self {
            tools: toolbox::health::tools(),
        }
    }
}

#[async_trait]
impl McpToolSurface for MailToolSurface {
    fn name(&self) -> &'static str {
        "mail"
    }

    fn session_prefix(&self) -> &'static str {
        "mail-session-"
    }

    fn participant_grant(&self, _: &str) -> ToolGrant {
        ToolGrant::Seat
    }

    fn allows_unattributed_owner(&self) -> bool {
        false
    }

    fn harness_seat_may_call(&self, name: &str) -> bool {
        name == "mail_reply" || self.tools.iter().any(|tool| tool.name == name)
    }

    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: "mail".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            description: Some(
                "Mail tools backed by <username>@proxy.ing and connected accounts".to_string(),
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
        tools::handle_mail_tool_call(call, self.pool.clone(), agent_id, participant_id).await
    }
}

#[async_trait]
impl McpToolSurface for CalendarToolSurface {
    fn name(&self) -> &'static str {
        "calendar"
    }

    fn session_prefix(&self) -> &'static str {
        "calendar-session-"
    }

    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: "calendar".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            description: Some("Calendar tools backed by connected accounts".to_string()),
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
        tools::handle_calendar_tool_call(call, agent_id, participant_id).await
    }
}

#[async_trait]
impl McpToolSurface for HealthToolSurface {
    fn name(&self) -> &'static str {
        "health"
    }

    fn session_prefix(&self) -> &'static str {
        "health-session-"
    }

    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: "health".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            description: Some("Health tools backed by connected accounts".to_string()),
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
        tools::handle_health_tool_call(call, agent_id, participant_id).await
    }
}
