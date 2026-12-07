#[allow(unused_imports)]
use crate::ToolCallResultExt as _;
use serde_json::{json, Value};

use proxy_node_server::mcp_protocol::{ToolCallResult, ToolDefinition};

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

pub async fn handle_create_event(args: Value) -> ToolCallResult {
    call_local_bridge("calendar.create_event", args).await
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
