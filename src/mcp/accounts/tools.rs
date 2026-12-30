//! Connected account tool dispatchers.

use std::sync::Arc;

#[allow(unused_imports)]
use crate::ToolCallResultExt as _;
use serde_json::json;

use crate::mcp::accounts::mail_host::MailHost;
use crate::mcp::accounts::toolbox;
use crate::mcp::accounts::toolbox::calendar::CalendarApprovalHost;
use proxy_node_server::mcp_protocol::{ToolCallRequest, ToolCallResult};

pub async fn handle_mail_tool_call(
    call: &ToolCallRequest,
    pool: Option<Arc<dyn MailHost>>,
    agent_id: Option<String>,
    participant_id: Option<String>,
) -> ToolCallResult {
    let args = call.arguments.clone().unwrap_or(json!({}));
    match call.name.as_str() {
        "mail_list_accounts" => toolbox::mail::handle_list_accounts_with_host(args, pool).await,
        "mail_list_folders" => toolbox::mail::handle_list_folders_with_host(args, pool).await,
        "mail_search_messages" => toolbox::mail::handle_search_messages_with_host(args, pool).await,
        "mail_get_message" => toolbox::mail::handle_get_message_with_host(args, pool).await,
        "mail_send" | "mail_reply" | "mail_create_draft" => {
            toolbox::mail::compose(
                &call.name,
                &args,
                pool,
                call.caller,
                agent_id,
                participant_id,
            )
            .await
        }
        "mail_update_draft" => toolbox::mail::update_draft(&args, pool).await,
        "mail_delete_draft" => toolbox::mail::delete_draft(&args, pool).await,
        _ => ToolCallResult::error(format!("Unknown mail tool: {}", call.name)),
    }
}

pub async fn handle_calendar_tool_call(
    call: &ToolCallRequest,
    host: Option<Arc<dyn CalendarApprovalHost>>,
    agent_id: Option<String>,
    participant_id: Option<String>,
) -> ToolCallResult {
    let args = call.arguments.clone().unwrap_or(json!({}));
    match call.name.as_str() {
        "calendar_list_accounts" => toolbox::calendar::handle_list_accounts(args).await,
        "calendar_list_calendars" => toolbox::calendar::handle_list_calendars(args).await,
        "calendar_list_events" => toolbox::calendar::handle_list_events(args).await,
        "calendar_search_events" => toolbox::calendar::handle_search_events(args).await,
        "calendar_create_event" => {
            toolbox::calendar::handle_create_event(
                args,
                host,
                call.caller,
                agent_id,
                participant_id,
            )
            .await
        }
        _ => ToolCallResult::error(format!("Unknown calendar tool: {}", call.name)),
    }
}

pub async fn handle_health_tool_call(
    call: &ToolCallRequest,
    _agent_id: Option<String>,
    _participant_id: Option<String>,
) -> ToolCallResult {
    match call.name.as_str() {
        "health_list_accounts"
        | "health_get_recovery"
        | "health_get_sleep"
        | "health_get_cycles"
        | "health_get_workouts" => handle_any_tool_call(call).await,
        _ => ToolCallResult::error(format!("Unknown health tool: {}", call.name)),
    }
}

async fn handle_any_tool_call(call: &ToolCallRequest) -> ToolCallResult {
    let args = call.arguments.clone().unwrap_or(json!({}));

    match call.name.as_str() {
        "health_list_accounts" => toolbox::health::handle_list_accounts(args).await,
        "health_get_recovery" => toolbox::health::handle_get_recovery(args).await,
        "health_get_sleep" => toolbox::health::handle_get_sleep(args).await,
        "health_get_cycles" => toolbox::health::handle_get_cycles(args).await,
        "health_get_workouts" => toolbox::health::handle_get_workouts(args).await,
        _ => ToolCallResult::error(format!("Unknown tool: {}", call.name)),
    }
}
