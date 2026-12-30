use serde_json::json;

use proxy_node_server::mcp_protocol::ToolDefinition;

pub fn all_tools() -> Vec<ToolDefinition> {
    vec![
        tool(
            "calls_check_access",
            "Check Call History Access",
            "Check read access to the local macOS Continuity call history store. This is read-only. Reports path, one of the statuses ok, empty, missing, denied or unsupported_schema, the call count, and the oldest and newest call timestamps. A missing store, an empty store and a denied read are reported as different statuses, so an unreadable store never looks like a quiet history.",
            json!({"type":"object","properties":{}}),
            read_only_annotations(),
        ),
        tool(
            "calls_get_recent",
            "Read Recent Calls",
            "Read phone and FaceTime calls that Continuity synced to this Mac, newest first. Each call carries call_id (stable ZUNIQUE_ID), started_at, started_at_unix_ms, duration_seconds, direction (incoming, outgoing or missed), answered, originated, service (telephony or facetime), service_provider, address, name, contact_name resolved from Contacts, remote_participants, originating_device_name, and was_emergency. duration_seconds is 0 on missed or unanswered calls. Defaults to the last 30 days; pass since and until for another window. The response repeats the store status so an empty history and a denied read stay distinguishable.",
            query_schema(true),
            read_only_annotations(),
        ),
        tool(
            "calls_search",
            "Search Calls",
            "Search the numbers, stored names, service names and remote participant handles on calls synced to this Mac, newest first. The call store holds no transcript, so this cannot match on what was said. Defaults to the last 30 days.",
            query_schema(false),
            read_only_annotations(),
        ),
    ]
}

fn query_schema(recent: bool) -> serde_json::Value {
    let mut properties = serde_json::Map::from_iter([
        (
            "since".to_string(),
            json!({"type":"string","description":"Inclusive RFC3339 timestamp. Defaults to 30 days ago."}),
        ),
        (
            "until".to_string(),
            json!({"type":"string","description":"Exclusive RFC3339 timestamp."}),
        ),
        (
            "direction".to_string(),
            json!({
                "type":"string",
                "enum":["incoming","outgoing","missed"],
                "description":"Filter by direction. Missed means the call arrived and was never answered; outgoing means it left this device."
            }),
        ),
        (
            "handle".to_string(),
            json!({"type":"string","description":"Phone number or FaceTime address. Matched exactly or by its digits."}),
        ),
        (
            "limit".to_string(),
            json!({"type":"integer","minimum":1,"maximum":200,"default":50}),
        ),
        (
            "offset".to_string(),
            json!({"type":"integer","minimum":0,"default":0}),
        ),
    ]);
    if !recent {
        properties.insert(
            "query".to_string(),
            json!({"type":"string","minLength":1,"description":"Substring of the number, stored name or service."}),
        );
    }
    let mut schema = json!({"type":"object","properties":properties});
    if !recent {
        schema["required"] = json!(["query"]);
    }
    schema
}

fn tool(
    name: &str,
    title: &str,
    description: &str,
    input_schema: serde_json::Value,
    annotations: serde_json::Value,
) -> ToolDefinition {
    ToolDefinition {
        name: name.to_string(),
        title: Some(title.to_string()),
        description: description.to_string(),
        annotations,
        input_schema,
        output_schema: None,
    }
}

fn read_only_annotations() -> serde_json::Value {
    json!({
        "readOnlyHint":true,
        "destructiveHint":false,
        "idempotentHint":true,
        "openWorldHint":false
    })
}

#[cfg(test)]
mod tests {
    use super::all_tools;

    #[test]
    fn calls_tools_are_read_only_and_name_the_fields_they_return() {
        let tools = all_tools();
        let names = tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            vec!["calls_check_access", "calls_get_recent", "calls_search"]
        );
        for tool in &tools {
            assert_eq!(
                tool.annotations.get("readOnlyHint").and_then(|v| v.as_bool()),
                Some(true),
                "{} must be read-only",
                tool.name
            );
        }

        let recent = tools
            .iter()
            .find(|tool| tool.name == "calls_get_recent")
            .unwrap();
        for field in [
            "duration_seconds",
            "direction",
            "answered",
            "originated",
            "service",
            "remote_participants",
        ] {
            assert!(
                recent.description.contains(field),
                "missing {field} in calls_get_recent description"
            );
        }

        let search = tools
            .iter()
            .find(|tool| tool.name == "calls_search")
            .unwrap();
        assert_eq!(search.input_schema["required"], serde_json::json!(["query"]));

        let direction = &recent.input_schema["properties"]["direction"]["enum"];
        assert_eq!(
            direction,
            &serde_json::json!(["incoming", "outgoing", "missed"])
        );
        assert_eq!(
            recent.input_schema["properties"]["limit"]["maximum"],
            serde_json::json!(200)
        );
    }
}
