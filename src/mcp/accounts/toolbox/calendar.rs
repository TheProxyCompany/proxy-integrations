#[allow(unused_imports)]
use crate::ToolCallResultExt as _;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use proxy_node_server::mcp_protocol::{ToolCallResult, ToolCaller, ToolDefinition};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CalendarCreateEventRequest {
    pub title: String,
    pub start: String,
    pub end: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attendees: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calendar: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

pub fn staged_calendar_sha256(request: &CalendarCreateEventRequest) -> Result<String, String> {
    let encoded = serde_json::to_vec(request).map_err(|error| error.to_string())?;
    Ok(hex::encode(Sha256::digest(encoded)))
}

#[async_trait]
pub trait CalendarApprovalHost: Send + Sync {
    async fn propose_calendar_event(
        self: Arc<Self>,
        request: CalendarCreateEventRequest,
        caller: ToolCaller,
        agent: Option<String>,
        seat: Option<String>,
    ) -> Result<Value, String>;
}

pub fn tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "calendar_list_accounts".to_string(),
            title: Some("List Calendar Accounts".to_string()),
            description:
                "List connected calendar accounts available to agents across Google, Microsoft, and local Apple Calendar."
                    .to_string(),
            annotations: read_only_annotations(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string", "enum": ["google", "microsoft", "local"], "description": "Optional provider filter; use local for calendars configured in Apple Calendar." }
                }
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "calendar_list_calendars".to_string(),
            title: Some("List Calendars".to_string()),
            description:
                "List calendars across connected Google, Microsoft, and local Apple Calendar accounts. Omit provider and account to fan out across every connected calendar account."
                    .to_string(),
            annotations: read_only_annotations(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string", "enum": ["google", "microsoft", "local"], "description": "Optional provider filter; use local for Apple Calendar." },
                    "account": { "type": "string", "description": "Optional connected account id, email, provider account id, or display name." }
                }
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "calendar_list_events".to_string(),
            title: Some("List Calendar Events".to_string()),
            description:
                "List events across connected Google, Microsoft, and local Apple Calendar accounts. Omit provider and account to fan out across every connected calendar account."
                    .to_string(),
            annotations: read_only_annotations(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "start": { "type": "string", "description": "Inclusive ISO-8601 start timestamp." },
                    "end": { "type": "string", "description": "Exclusive ISO-8601 end timestamp." },
                    "calendar": { "type": "string", "description": "Optional calendar id or name filter." },
                    "provider": { "type": "string", "enum": ["google", "microsoft", "local"], "description": "Optional provider filter; use local for Apple Calendar." },
                    "account": { "type": "string", "description": "Optional connected account id, email, provider account id, or display name." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 50 }
                },
                "required": ["start", "end"]
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "calendar_search_events".to_string(),
            title: Some("Search Calendar Events".to_string()),
            description:
                "Search events across connected Google, Microsoft, and local Apple Calendar accounts. Omit provider and account to fan out across every connected calendar account."
                    .to_string(),
            annotations: read_only_annotations(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Text to search for." },
                    "start": { "type": "string", "description": "Inclusive ISO-8601 start timestamp." },
                    "end": { "type": "string", "description": "Exclusive ISO-8601 end timestamp." },
                    "provider": { "type": "string", "enum": ["google", "microsoft", "local"], "description": "Optional provider filter; use local for Apple Calendar." },
                    "account": { "type": "string", "description": "Optional connected account id, email, provider account id, or display name." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 50 }
                },
                "required": ["query", "start", "end"]
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "calendar_create_event".to_string(),
            title: Some("Create Calendar Event".to_string()),
            description:
                "Create a calendar event on a connected Google, Microsoft, or local Apple Calendar account."
                    .to_string(),
            annotations: write_annotations(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "Event title/summary." },
                    "start": { "type": "string", "description": "ISO-8601 start timestamp (or YYYY-MM-DD for all-day events)." },
                    "end": { "type": "string", "description": "ISO-8601 end timestamp (or YYYY-MM-DD for all-day events)." },
                    "description": { "type": "string", "description": "Optional event description or notes." },
                    "location": { "type": "string", "description": "Optional event location." },
                    "attendees": { "type": "array", "items": { "type": "string" }, "description": "Optional attendee email addresses." },
                    "calendar": { "type": "string", "description": "Optional calendar id or name (defaults to primary calendar)." },
                    "provider": { "type": "string", "enum": ["google", "microsoft", "local"], "description": "Optional provider filter; use local for Apple Calendar." },
                    "account": { "type": "string", "description": "Optional connected account id, email, provider account id, or display name." }
                },
                "required": ["title", "start", "end"]
            }),
            output_schema: None,
        },
    ]
}

pub async fn handle_list_accounts(args: Value) -> ToolCallResult {
    call_local_bridge("calendar.list_accounts", args).await
}

pub async fn handle_list_calendars(args: Value) -> ToolCallResult {
    call_local_bridge("calendar.list_calendars", args).await
}

pub async fn handle_list_events(args: Value) -> ToolCallResult {
    call_local_bridge("calendar.list_events", args).await
}

pub async fn handle_search_events(args: Value) -> ToolCallResult {
    call_local_bridge("calendar.search_events", args).await
}

pub async fn deliver_calendar_create_event(
    request: &CalendarCreateEventRequest,
) -> Result<Value, String> {
    let args = serde_json::to_value(request).map_err(|error| error.to_string())?;
    let result = crate::bridge::call_swift_async("calendar.create_event", &args)
        .await
        .map_err(|error| error.to_string())?;
    let provider_errors: Vec<&str> = result["errors"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["error"].as_str().map(str::trim))
                .filter(|msg| !msg.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if !provider_errors.is_empty() {
        return Err(format!(
            "Calendar provider reported errors: {}",
            provider_errors.join("; ")
        ));
    }
    let confirmed = result["results"].as_array().is_some_and(|entries| {
        !entries.is_empty()
            && entries.iter().all(|entry| {
                entry["result"]["succeeded"] == true
                    && request
                        .provider
                        .as_deref()
                        .is_none_or(|p| entry["provider"].as_str() == Some(p))
            })
    });
    if !confirmed {
        return Err("The calendar provider did not confirm event creation".into());
    }
    Ok(result)
}

pub async fn handle_create_event(
    args: Value,
    host: Option<Arc<dyn CalendarApprovalHost>>,
    caller: ToolCaller,
    agent_id: Option<String>,
    participant_id: Option<String>,
) -> ToolCallResult {
    let request: CalendarCreateEventRequest = match serde_json::from_value(args) {
        Ok(req) => req,
        Err(error) => {
            return ToolCallResult::error(format!(
                "Invalid calendar_create_event arguments: {error}"
            ))
        }
    };
    if request.title.trim().is_empty()
        || request.start.trim().is_empty()
        || request.end.trim().is_empty()
    {
        return ToolCallResult::error(
            "calendar_create_event requires non-empty title, start, and end".to_string(),
        );
    }
    let Some(host) = host else {
        return ToolCallResult::error(
            "calendar_create_event requires an approval host".to_string(),
        );
    };
    match host
        .propose_calendar_event(request, caller, agent_id, participant_id)
        .await
    {
        Ok(value) => ToolCallResult::structured(value),
        Err(error) => ToolCallResult::error(error),
    }
}

fn write_annotations() -> Value {
    json!({
        "readOnlyHint": false,
        "destructiveHint": false,
        "idempotentHint": false,
        "openWorldHint": true
    })
}

fn read_only_annotations() -> Value {
    json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": true
    })
}

async fn call_local_bridge(command: &str, args: Value) -> ToolCallResult {
    match crate::bridge::call_swift_async(command, &args).await {
        Ok(value) => ToolCallResult::structured(value),
        Err(error) => ToolCallResult::error(error.to_string()),
    }
}
