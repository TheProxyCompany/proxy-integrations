#[allow(unused_imports)]
use crate::ToolCallResultExt as _;
use serde_json::{json, Value};

use proxy_node_server::mcp_protocol::{ToolCallResult, ToolDefinition};

pub fn tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "health_list_accounts".to_string(),
            title: Some("List Health Accounts".to_string()),
            description:
                "List connected health accounts available to agents, across supported providers."
                    .to_string(),
            annotations: read_only_annotations(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string", "enum": ["whoop"], "description": "Optional provider filter." }
                }
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "health_get_recovery".to_string(),
            title: Some("Get Recovery".to_string()),
            description:
                "Read daily recovery scores (recovery %, HRV, resting heart rate) from connected health accounts. Omit provider and account to fan out across every connected health account."
                    .to_string(),
            annotations: read_only_annotations(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string", "enum": ["whoop"], "description": "Optional provider filter." },
                    "account": { "type": "string", "description": "Optional connected account id, email, provider account id, or display name." },
                    "since": { "type": "string", "description": "Optional inclusive ISO-8601 lower bound." },
                    "until": { "type": "string", "description": "Optional exclusive ISO-8601 upper bound." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 25, "default": 7 }
                }
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "health_get_sleep".to_string(),
            title: Some("Get Sleep".to_string()),
            description:
                "Read sleep sessions (duration, stages, performance) from connected health accounts. Omit provider and account to fan out across every connected health account."
                    .to_string(),
            annotations: read_only_annotations(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string", "enum": ["whoop"], "description": "Optional provider filter." },
                    "account": { "type": "string", "description": "Optional connected account id, email, provider account id, or display name." },
                    "since": { "type": "string", "description": "Optional inclusive ISO-8601 lower bound." },
                    "until": { "type": "string", "description": "Optional exclusive ISO-8601 upper bound." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 25, "default": 7 }
                }
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "health_get_cycles".to_string(),
            title: Some("Get Strain Cycles".to_string()),
            description:
                "Read physiological day cycles (strain, energy expenditure, heart rate) from connected health accounts."
                    .to_string(),
            annotations: read_only_annotations(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string", "enum": ["whoop"], "description": "Optional provider filter." },
                    "account": { "type": "string", "description": "Optional connected account id, email, provider account id, or display name." },
                    "since": { "type": "string", "description": "Optional inclusive ISO-8601 lower bound." },
                    "until": { "type": "string", "description": "Optional exclusive ISO-8601 upper bound." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 25, "default": 7 }
                }
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "health_get_workouts".to_string(),
            title: Some("Get Workouts".to_string()),
            description:
                "Read workout activities (sport, strain, duration, heart rate zones) from connected health accounts."
                    .to_string(),
            annotations: read_only_annotations(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string", "enum": ["whoop"], "description": "Optional provider filter." },
                    "account": { "type": "string", "description": "Optional connected account id, email, provider account id, or display name." },
                    "since": { "type": "string", "description": "Optional inclusive ISO-8601 lower bound." },
                    "until": { "type": "string", "description": "Optional exclusive ISO-8601 upper bound." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 25, "default": 10 }
                }
            }),
            output_schema: None,
        },
    ]
}

pub async fn handle_list_accounts(args: Value) -> ToolCallResult {
    call_local_bridge("health.list_accounts", args).await
}

pub async fn handle_get_recovery(args: Value) -> ToolCallResult {
    call_local_bridge("health.get_recovery", args).await
}

pub async fn handle_get_sleep(args: Value) -> ToolCallResult {
    call_local_bridge("health.get_sleep", args).await
}

pub async fn handle_get_cycles(args: Value) -> ToolCallResult {
    call_local_bridge("health.get_cycles", args).await
}

pub async fn handle_get_workouts(args: Value) -> ToolCallResult {
    call_local_bridge("health.get_workouts", args).await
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
