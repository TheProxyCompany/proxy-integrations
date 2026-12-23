//! Computer-use MCP tool dispatcher.

use super::ComputerHost;
use crate::computer::toolbox;
use proxy_node_server::mcp_protocol::{ToolCallRequest, ToolCallResult};
use serde_json::{json, Value};

fn looks_like_uuid(value: &str) -> bool {
    let head = value.split(':').next().unwrap_or(value).trim();
    head.len() == 36
        && head.chars().enumerate().all(|(idx, ch)| match idx {
            8 | 13 | 18 | 23 => ch == '-',
            _ => ch.is_ascii_hexdigit(),
        })
}

fn sanitize_cli_session_token(raw: Option<&str>) -> String {
    let token: String = raw
        .map(str::trim)
        .unwrap_or("default")
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':'))
        .take(64)
        .collect();
    if token.is_empty() {
        "default".to_string()
    } else {
        token
    }
}

/// Strip reserved underscore-prefixed caller fields and bind server-verified
/// session and input-origin identities (`condition-mcp-computer-adapter-strips-reserved-args-and-binds-server-identity`).
pub(crate) fn bind_server_identity(
    host: &dyn ComputerHost,
    raw_args: Option<Value>,
    agent_id: Option<&str>,
    participant_id: Option<&str>,
) -> Value {
    let mut args = match raw_args {
        Some(Value::Object(map)) => Value::Object(map),
        Some(Value::Null) | None => json!({}),
        Some(other) => return other,
    };
    let Some(obj) = args.as_object_mut() else {
        return args;
    };
    obj.retain(|k, _| !k.starts_with('_'));
    obj.insert("_input_origin".to_string(), json!("agent"));

    let pid = participant_id.map(str::trim).filter(|s| !s.is_empty());
    let aid = agent_id.map(str::trim).filter(|s| !s.is_empty());
    if let Some(seat_id) = pid.or(aid) {
        let label = host
            .session_label(aid, pid)
            .unwrap_or_else(|| aid.unwrap_or("proxy").to_string());
        let bound_session = format!("seat:{seat_id}");
        obj.insert("session".to_string(), json!(label));
        obj.insert("_session_id".to_string(), json!(bound_session.clone()));
        obj.insert("_transport_session_id".to_string(), json!(bound_session));
    } else {
        let caller_session = obj
            .get("session")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let cli_token = sanitize_cli_session_token(caller_session.as_deref());
        let bound_session = format!("cli:{cli_token}");
        if caller_session
            .as_deref()
            .is_none_or(|existing| existing.trim().is_empty() || looks_like_uuid(existing))
        {
            obj.remove("session");
        }
        obj.insert("_session_id".to_string(), json!(bound_session.clone()));
        obj.insert("_transport_session_id".to_string(), json!(bound_session));
    }
    args
}

pub async fn handle_tool_call(
    host: &dyn ComputerHost,
    call: &ToolCallRequest,
    agent_id: Option<String>,
    participant_id: Option<String>,
) -> ToolCallResult {
    let mut args = bind_server_identity(
        host,
        call.arguments.clone(),
        agent_id.as_deref(),
        participant_id.as_deref(),
    );
    if toolbox::is_space_tool(&call.name) && call.name == "create_space" {
        if let Some(obj) = args.as_object_mut() {
            if !obj.contains_key("label") {
                if let Some(label) = obj
                    .get("session")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                {
                    obj.insert("label".to_string(), json!(label));
                }
            }
        }
    }
    if crate::computer::vault::is_vault_tool(&call.name) {
        return crate::computer::vault::handle_vault_tool_call_with_host(
            Some(host),
            &call.name,
            args,
            agent_id.as_deref(),
            participant_id.as_deref(),
        )
        .await;
    }
    toolbox::handle_helper_tool_call(&call.name, Some(args)).await
}
