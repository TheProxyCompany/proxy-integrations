//! Connected account MCP tool surfaces.

pub mod mail_host;
pub mod toolbox;
pub mod tools;

use std::sync::Arc;

use async_trait::async_trait;

use crate::mcp::accounts::mail_host::MailHost;
pub use crate::mcp::accounts::toolbox::calendar::{
    deliver_calendar_create_event, staged_calendar_sha256, CalendarApprovalHost,
    CalendarCreateEventRequest,
};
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
    host: Option<Arc<dyn CalendarApprovalHost>>,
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
            host: None,
        }
    }

    pub fn with_host(host: Arc<dyn CalendarApprovalHost>) -> Self {
        Self {
            tools: toolbox::calendar::tools(),
            host: Some(host),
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
        // A writer seat holds the local writer grant and may PROPOSE mail. The host
        // still stages a Move and the owner still approves it, and the send
        // permission still gates delivery. Remote callers arrive through the
        // tunnel, which narrows them to Seat or Nothing, so guests stay read-only.
        ToolGrant::Writer
    }

    fn allows_unattributed_owner(&self) -> bool {
        false
    }

    fn harness_seat_may_call(&self, name: &str) -> bool {
        matches!(
            name,
            "mail_list_accounts"
                | "mail_list_folders"
                | "mail_search_messages"
                | "mail_get_message"
        )
    }

    fn map_writer_may_call(&self, name: &str) -> bool {
        // Every mail tool, including the Move-gated send and draft tools. The
        // approval host decides delivery, so a writer can only ever propose.
        self.tools.iter().any(|tool| tool.name == name)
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

    fn participant_grant(&self, _: &str) -> ToolGrant {
        // Same rule as mail: a writer may propose a Move-gated event, a remote
        // caller narrowed to Seat may not even see the tool.
        ToolGrant::Writer
    }

    fn allows_unattributed_owner(&self) -> bool {
        false
    }

    fn harness_seat_may_call(&self, name: &str) -> bool {
        matches!(
            name,
            "calendar_list_accounts"
                | "calendar_list_calendars"
                | "calendar_list_events"
                | "calendar_search_events"
        )
    }

    fn map_writer_may_call(&self, name: &str) -> bool {
        // calendar_create_event reaches the approval host, never the provider.
        self.tools.iter().any(|tool| tool.name == name)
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
        tools::handle_calendar_tool_call(call, self.host.clone(), agent_id, participant_id).await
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
