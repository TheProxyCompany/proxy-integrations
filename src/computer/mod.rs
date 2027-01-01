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

#[derive(Debug, Clone)]
pub struct VaultAutofillRequest {
    pub service: String,
    pub account: Option<String>,
    pub target_app_bundle_id: Option<String>,
    pub target_origin: Option<String>,
    pub target_matched: bool,
    pub mismatch_reason: Option<String>,
    pub pid: i32,
    pub window_id: u64,
    pub element_role: String,
}

#[derive(Debug, Clone)]
pub enum VaultAutofillApproval {
    Approved,
    PendingMove { move_id: String, reason: String },
    Denied { reason: String },
}

#[async_trait]
pub trait ComputerHost: Send + Sync {
    fn acquire_desktop(&self, agent: Option<&str>, participant: Option<&str>)
        -> Result<(), String>;
    fn acquire_window(
        &self,
        _window_id: u64,
        agent: Option<&str>,
        participant: Option<&str>,
    ) -> Result<(), String> {
        self.acquire_desktop(agent, participant)
    }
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
    async fn check_vault_autofill_approval(
        &self,
        _req: &VaultAutofillRequest,
        _agent: Option<&str>,
        _participant: Option<&str>,
    ) -> VaultAutofillApproval {
        VaultAutofillApproval::Denied {
            reason: "Vault autofill approval host is not configured".to_string(),
        }
    }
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
        match resolve_lease_target(call) {
            LeaseTarget::None => {}
            LeaseTarget::Window(window_id) => {
                if let Err(err) = self.host.acquire_window(
                    window_id,
                    agent_id.as_deref(),
                    participant_id.as_deref(),
                ) {
                    return ToolCallResult::error_text(err);
                }
            }
            LeaseTarget::Desktop => {
                if let Err(err) = self
                    .host
                    .acquire_desktop(agent_id.as_deref(), participant_id.as_deref())
                {
                    return ToolCallResult::error_text(err);
                }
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

enum LeaseTarget {
    None,
    Window(u64),
    Desktop,
}

fn is_desktop_or_foreground(args: &serde_json::Value) -> bool {
    if args
        .get("scope")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("desktop"))
    {
        return true;
    }
    if args
        .get("delivery_mode")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("foreground"))
    {
        return true;
    }
    if args
        .get("target")
        .and_then(|t| t.get("kind"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("desktop"))
    {
        return true;
    }
    args.get("foreground_fallback")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

fn extract_window_id(args: &serde_json::Value) -> Option<u64> {
    if let Some(wid) = args.get("window_id").and_then(serde_json::Value::as_u64) {
        return Some(wid);
    }
    if let Some(target) = args.get("target") {
        if target
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|k| k.eq_ignore_ascii_case("window"))
        {
            if let Some(wid) = target.get("window_id").and_then(serde_json::Value::as_u64) {
                return Some(wid);
            }
        }
    }
    if let Some(token) = args
        .get("element_token")
        .and_then(serde_json::Value::as_str)
    {
        return toolbox::window_id_for_element_token(token);
    }
    None
}

fn step_action_args(step: &serde_json::Value) -> Option<&serde_json::Value> {
    if let Some(args) = step.get("args") {
        return Some(args);
    }
    for key in [
        "click",
        "double_click",
        "right_click",
        "set_value",
        "type_text",
        "press_key",
        "hotkey",
        "scroll",
        "drag",
        "move_cursor",
    ] {
        if let Some(args) = step.get(key) {
            return Some(args);
        }
    }
    None
}

fn resolve_lease_target(call: &ToolCallRequest) -> LeaseTarget {
    let args = call.arguments.as_ref();
    // toolbox::handle_permission_check defaults prompt to false unless prompt=true.
    let is_readonly_permission_check = call.name == "check_permissions"
        && args
            .and_then(|v| v.get("prompt"))
            .is_none_or(|v| v.is_null() || v.as_bool() == Some(false));
    let is_non_driving = call.name.starts_with("omni_perception_")
        || is_readonly_permission_check
        || matches!(
            call.name.as_str(),
            "computer_describe"
                | "computer_point"
                | "clipboard_read"
                | "get_accessibility_tree"
                | "get_agent_cursor_state"
                | "get_browser_state"
                | "get_config"
                | "get_cursor_position"
                | "get_desktop_state"
                | "get_guide"
                | "get_recording_state"
                | "get_screen_size"
                | "get_window_state"
                | "list_apps"
                | "list_spaces"
                | "list_windows"
                | "zoom"
                | "space_bash"
                | "computer_space_status"
                | "prepare_computer_space"
                | "allocate_child_space"
                | "restore_child_space"
                | "release_child_space"
        );
    if is_non_driving {
        return LeaseTarget::None;
    }

    if matches!(
        call.name.as_str(),
        "bring_to_front"
            | "switch_space"
            | "create_space"
            | "destroy_space"
            | "move_window_to_space"
            | "launch_app"
            | "kill_app"
            | "clipboard_write"
            | "start_recording"
            | "stop_recording"
            | "check_permissions"
    ) {
        return LeaseTarget::Desktop;
    }

    let Some(args) = args else {
        return LeaseTarget::Desktop;
    };
    if is_desktop_or_foreground(args) {
        return LeaseTarget::Desktop;
    }

    if call.name == "run_steps" {
        let default_wid = extract_window_id(args);
        let mut resolved_wid: Option<u64> = None;
        let Some(steps) = args.get("steps").and_then(serde_json::Value::as_array) else {
            return default_wid.map_or(LeaseTarget::Desktop, LeaseTarget::Window);
        };
        for step in steps {
            let Some(s_args) = step_action_args(step) else {
                continue;
            };
            if is_desktop_or_foreground(s_args) {
                return LeaseTarget::Desktop;
            }
            let Some(wid) = extract_window_id(s_args).or(default_wid) else {
                return LeaseTarget::Desktop;
            };
            match resolved_wid {
                None => resolved_wid = Some(wid),
                Some(prev) if prev == wid => {}
                Some(_) => return LeaseTarget::Desktop,
            }
        }
        return resolved_wid
            .or(default_wid)
            .map_or(LeaseTarget::Desktop, LeaseTarget::Window);
    }

    extract_window_id(args).map_or(LeaseTarget::Desktop, LeaseTarget::Window)
}
