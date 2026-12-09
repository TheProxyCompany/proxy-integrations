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
            "locate",
            "Find targets in one window image. Returns candidate [x,y] points in full-window units (0..1000), without clicking. Hover first to reveal controls.",
            json!({"type":"object","properties":{"target":{"type":"string","minLength":1,"maxLength":512},"targets":{"type":"array","minItems":1,"maxItems":16,"items":{"type":"string","minLength":1,"maxLength":512}},"region_norm":cua_driver_core::grounding::normalized_tuple(4),"pid":{"type":"integer","minimum":1},"window_id":{"type":"integer","minimum":1},"session":{"type":"string"}},"oneOf":[{"required":["target"]},{"required":["targets"]}],"additionalProperties":false}),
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
