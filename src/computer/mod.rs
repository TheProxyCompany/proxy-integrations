//! Computer-use MCP tool surface backed by the vendored Rust cua-driver.

mod perception;
pub mod toolbox;
pub mod tools;
pub mod vault;
mod vision;

use async_trait::async_trait;

use proxy_node_server::mcp_protocol::{
    ServerInfo, ToolCallRequest, ToolCallResult, ToolDefinition,
};
use proxy_node_server::mcp_server::McpToolSurface;

use std::sync::Arc;

#[async_trait]
pub trait ComputerHost: Send + Sync {
    fn acquire_desktop(&self, agent: Option<&str>, participant: Option<&str>)
        -> Result<(), String>;
    fn session_label(&self, agent: Option<&str>, participant: Option<&str>) -> Option<String>;
    fn store_image(&self, data: &str, mime_type: &str);
    async fn perceive(
        &self,
        call: &ToolCallRequest,
        agent: Option<&str>,
        participant: Option<&str>,
    ) -> ToolCallResult;
    async fn vision(
        &self,
        call: &ToolCallRequest,
        agent: Option<&str>,
        participant: Option<&str>,
    ) -> ToolCallResult;
}

pub struct ComputerToolSurface {
    host: Arc<dyn ComputerHost>,
    tools: Vec<ToolDefinition>,
}
impl ComputerToolSurface {
    pub fn new(host: Arc<dyn ComputerHost>) -> Self {
        let mut tools = toolbox::all_tools();
        tools.extend(vault::all_tools());
        tools.extend(vision::all_tools());
        tools.extend(perception::all_tools());
        Self { host, tools }
    }
}
#[async_trait]
impl McpToolSurface for ComputerToolSurface {
    fn name(&self) -> &'static str {
        "computer"
    }

    fn session_prefix(&self) -> &'static str {
        "computer-session-"
    }

    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: "computer".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            description: Some(
                "Computer-use tools powered by the native Rust Cua Driver".to_string(),
            ),
        }
    }

    fn all_tools(&self) -> Vec<ToolDefinition> {
        self.tools.clone()
    }

    fn tools_for_participant(&self, _participant_id: Option<&str>) -> Vec<ToolDefinition> {
        self.tools.clone()
    }

    fn harness_seat_may_call(&self, tool_name: &str) -> bool {
        self.tools.iter().any(|tool| tool.name == tool_name)
    }

    async fn handle_tool_call(
        &self,
        call: &ToolCallRequest,
        agent_id: Option<String>,
        participant_id: Option<String>,
    ) -> ToolCallResult {
        let args = call.arguments.as_ref();
        // toolbox::handle_permission_check defaults prompt to false unless prompt=true.
        let is_readonly_permission_check = call.name == "check_permissions"
            && args
                .and_then(|v| v.get("prompt"))
                .is_none_or(|v| v.is_null() || v.as_bool() == Some(false));
        let is_display_only_window_preview = call.name == "get_window_state"
            && args.is_some_and(|v| {
                v.get("display_only").and_then(serde_json::Value::as_bool) == Some(true)
                    && v.get("include_accessibility_tree")
                        .and_then(serde_json::Value::as_bool)
                        == Some(false)
                    && v.get("screenshot_out_file")
                        .is_none_or(serde_json::Value::is_null)
            });
        let is_non_driving = call.name.starts_with("omni_perception_")
            || is_readonly_permission_check
            || is_display_only_window_preview
            || matches!(
                call.name.as_str(),
                "computer_describe"
                    | "computer_point"
                    | "clipboard_read"
                    | "get_accessibility_tree"
                    | "get_agent_cursor_state"
                    | "get_config"
                    | "get_cursor_position"
                    | "get_guide"
                    | "get_recording_state"
                    | "get_screen_size"
                    | "list_apps"
                    | "list_spaces"
                    | "list_windows"
                    | "space_bash"
                    | "computer_space_status"
                    | "prepare_computer_space"
                    | "allocate_child_space"
                    | "restore_child_space"
                    | "release_child_space"
            );
        if !is_non_driving {
            if let Err(err) = self
                .host
                .acquire_desktop(agent_id.as_deref(), participant_id.as_deref())
            {
                return ToolCallResult::error_text(err);
            }
        }
        if call.name.starts_with("omni_perception_") {
            return self
                .host
                .perceive(call, agent_id.as_deref(), participant_id.as_deref())
                .await;
        }
        if matches!(call.name.as_str(), "computer_describe" | "computer_point") {
            return self
                .host
                .vision(call, agent_id.as_deref(), participant_id.as_deref())
                .await;
        }
        let result =
            tools::handle_tool_call(self.host.as_ref(), call, agent_id, participant_id).await;
        for item in &result.content {
            if let proxy_node_server::mcp_protocol::ToolContent::Image { data, mime_type } = item {
                self.host.store_image(data, mime_type);
            }
        }
        result
    }
}
