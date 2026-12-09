//! Computer-use MCP tool surface backed by the vendored Rust cua-driver.

mod grounding;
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
    async fn point_window(
        &self,
        agent: &str,
        image: &[u8],
        targets: &[String],
    ) -> Result<Vec<Vec<[f64; 2]>>, String>;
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
        for tool in &mut tools {
            if tool.name == "run_steps" {
                if let Some(names) = tool
                    .input_schema
                    .pointer_mut("/properties/steps/items/properties/tool/enum")
                    .and_then(serde_json::Value::as_array_mut)
                {
                    if let Some(click) = names.iter_mut().find(|name| **name == "click") {
                        *click = "left_click".into();
                    }
                }
            }
            if cua_driver_core::grounding::pointer_tool(&tool.name) {
                tool.input_schema = cua_driver_core::grounding::pointer_schema(
                    &tool.name,
                    tool.input_schema.take(),
                );
                if tool.name == "click" {
                    tool.name = "left_click".into();
                }
                tool.description = match tool.name.as_str() {
                    "move_cursor" => "Hover and park the session cursor in a window by target, accessibility element, or coordinate [x,y] (0..1000). Then locate or click a revealed control.",
                    "right_click" => "Open the context menu or right-click an accessibility element, a described target, or the session's parked cursor. Use region_norm to narrow a target after hovering.",
                    "double_click" => "Double-click or open an accessibility element, a described target, or the session's parked cursor. Use region_norm to narrow a target after hovering.",
                    _ => "Primary left-click an accessibility element, a described target, or the session's parked cursor. Use region_norm to narrow a target after hovering.",
                }.into();
            }
        }
        tools.extend(vault::all_tools());
        tools.extend(vision::all_tools());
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
        let name = match tool_name {
            "click" => "left_click",
            "computer_point" => "locate",
            other => other,
        };
        self.tools.iter().any(|tool| tool.name == name)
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
        let is_non_driving = is_readonly_permission_check
            || is_display_only_window_preview
            || matches!(
                call.name.as_str(),
                "computer_describe"
                    | "locate"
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
        if call.name == "computer_describe" {
            return self
                .host
                .vision(call, agent_id.as_deref(), participant_id.as_deref())
                .await;
        }
        let locator = grounding::Locator::new(self.host.clone(), agent_id.clone());
        let result = cua_driver_core::grounding::LOCATOR
            .scope(
                Arc::new(locator),
                tools::handle_tool_call(self.host.as_ref(), call, agent_id, participant_id),
            )
            .await;
        for item in &result.content {
            if let proxy_node_server::mcp_protocol::ToolContent::Image { data, mime_type } = item {
                self.host.store_image(data, mime_type);
            }
        }
        result
    }
}
