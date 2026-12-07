use proxy_node_server::mcp_protocol::ToolDefinition;
use serde_json::json;
pub fn all_tools() -> Vec<ToolDefinition> {
    [
        (
            "computer_describe",
            "Describe the current desktop in detail using the configured Moondream model.",
            json!({"type":"object","properties":{},"additionalProperties":false}),
        ),
        (
            "computer_point",
            "Locate an object, button or unfilled form on the desktop. Returns coordinates for the captured image; does not click.",
            json!({"type":"object","properties":{"object":{"type":"string","minLength":1,"maxLength":512}},"required":["object"],"additionalProperties":false}),
        ),
    ]
    .into_iter()
    .map(|(name, description, input_schema)| ToolDefinition {
        name: name.into(),
        title: None,
        description: description.into(),
        annotations: json!({"readOnlyHint":true,"destructiveHint":false,"openWorldHint":false}),
        input_schema,
        output_schema: None,
    })
    .collect()
}
