//! Phone-control MCP tool dispatcher.

use serde_json::json;

use super::toolbox;
use proxy_node_server::mcp_protocol::{ToolCallRequest, ToolCallResult};

pub async fn handle_tool_call(
    call: &ToolCallRequest,
    _agent_id: Option<String>,
    _participant_id: Option<String>,
) -> ToolCallResult {
    let args = call.arguments.clone().unwrap_or(json!({}));
    toolbox::handle_phone_tool_call(&call.name, args).await
}
