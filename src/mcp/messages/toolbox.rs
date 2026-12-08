use serde_json::json;

use proxy_node_server::mcp_protocol::ToolDefinition;

// Match native Foundation trimming, including U+200B, without relying on a
// JSON Schema regex engine's narrower interpretation of \s.
const NONBLANK_TEXT_PATTERN: &str =
    r"[^\u0009-\u000D\u0020\u0085\u00A0\u1680\u2000-\u200B\u2028\u2029\u202F\u205F\u3000]";

pub fn all_tools() -> Vec<ToolDefinition> {
    let attachment_path = json!({
        "type":"string","minLength":1,"pattern":"^/",
        "description":"Optional absolute path to one existing regular local JPEG (.jpg/.jpeg), PNG, GIF, MP4 or MOV file of 1...20000000 bytes whose content header matches a supported media type (JPEG/PNG extensions are normalized when staged). No symlinks, directories, hidden files, credential folders or URLs. Omit for text-only sends. Messages.app checks the media again when it imports the copy."
    });
    vec![
        tool(
            "messages_check_access",
            "Check Messages Access",
            "Check read access to the local macOS Messages database. This is read-only and reports the database path plus chat and message counts.",
            json!({"type":"object","properties":{}}),
            read_only_annotations(),
        ),
        tool(
            "messages_list_chats",
            "List Message Chats",
            "List recent macOS Messages chats newest-first with stable chat GUIDs, names, services, participants, resolved participant_names, timestamps, and message counts. Direct 1-on-1 chats automatically populate display_name from the resolved contact name when unset.",
            json!({
                "type":"object",
                "properties":{
                    "limit":{"type":"integer","minimum":1,"maximum":200,"default":50},
                    "offset":{"type":"integer","minimum":0,"default":0}
                }
            }),
            read_only_annotations(),
        ),
        tool(
            "messages_get_recent",
            "Read Recent Messages",
            "Read recent macOS Messages newest-first. Filter by stable chat GUID/identifier, phone number, or email. Automatically populates sender_name, inline reply context (reply_to_guid, reply_to), @mentions from attributedBody (mentions), aggregated tapbacks on target messages (reactions), tapback events (reaction), and attachment metadata.",
            message_query_schema(false),
            read_only_annotations(),
        ),
        tool(
            "messages_search",
            "Search Messages",
            "Search message bodies and subjects in local macOS Messages history. Includes text stored only in attributedBody typedstreams and automatically populates sender_name, inline reply context (reply_to_guid, reply_to), @mentions (mentions), and aggregated tapbacks (reactions) on every returned message.",
            message_query_schema(true),
            read_only_annotations(),
        ),
        tool(
            "messages_list_attachments",
            "List Message Attachments",
            "List attachment metadata for recent messages, including HEIC and other original file types. Filter by chat, handle, or date range.",
            message_query_schema(false),
            read_only_annotations(),
        ),
        tool(
            "messages_get_attachment",
            "Get Message Attachment",
            "Get one Messages attachment by ID. Image attachments up to max_inline_bytes are returned as an MCP image content block with attachment metadata; other inline files return base64 with their original MIME type; larger files return path metadata.",
            json!({
                "type":"object",
                "properties":{
                    "attachment_id":{"type":"integer","minimum":1},
                    "max_inline_bytes":{"type":"integer","minimum":0,"maximum":10000000,"default":5000000}
                },
                "required":["attachment_id"]
            }),
            read_only_annotations(),
        ),
        tool(
            "messages_find_contacts",
            "Find Message Contacts",
            "Find local Contacts recipients by name, phone number, or email. This is read-only and uses the signed Proxy app's Contacts authorization.",
            json!({
                "type":"object",
                "properties":{
                    "query":{"type":"string","minLength":1},
                    "limit":{"type":"integer","minimum":1,"maximum":50,"default":10}
                },
                "required":["query"]
            }),
            read_only_annotations(),
        ),
        tool(
            "messages_send",
            "Send Message",
            "Send text, one local image or video, or both through Messages.app on this Mac. recipient is a phone number, an email address, or a chat from messages_list_chats by its row_id, identifier or guid; group chats are found in the Messages database first, so any spelling of the chat id works. Nonempty text or a valid attachment_path is required. Messages.app is asked over osascript with a 20 second limit, then the Messages database is read until the outgoing row appears in that chat: success is true and delivery_status is confirmed only when it does. status is sent, not_sent, partial_failure (one requested part confirmed while the other failed or remained unknown), unconfirmed or unknown; text_status and attachment_status are sent, not_requested, not_sent or unknown. retry_safe is always false: an unknown or unconfirmed outcome may still have been delivered, so read the chat before sending again. Sending needs the Automation grant for Messages (Send Messages in Proxy Settings).",
            json!({
                "type":"object",
                "properties":{
                    "recipient":{"type":"string","minLength":1},
                    "text":{
                        "type":"string","maxLength":10000,
                        "description":"Optional text. Omit for image-only sends. Empty or whitespace-only text is not sent and requires a valid attachment_path; null is invalid."
                    },
                    "attachment_path": attachment_path.clone()
                },
                "required":["recipient"],
                // Strict provider schema compilers (xAI grok-4.6) reject a
                // root union whose branches don't restate `type: object`,
                // even though the root already declares it. Restating it is
                // acceptance-neutral: the root type applies in conjunction
                // with every branch.
                // Gemini rejects a branch whose `required` names a property
                // the branch itself does not declare ("property is not
                // defined"), so each branch declares what it requires.
                "anyOf":[
                    {"type":"object","required":["text"],"properties":{"text":{"type":"string","pattern":NONBLANK_TEXT_PATTERN}}},
                    {"type":"object","required":["attachment_path"],"properties":{"attachment_path":attachment_path}}
                ]
            }),
            json!({
                "readOnlyHint":false,
                "destructiveHint":false,
                "idempotentHint":false,
                "openWorldHint":true
            }),
        ),
    ]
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

fn message_query_schema(search: bool) -> serde_json::Value {
    let mut properties = serde_json::Map::from_iter([
        (
            "chat".to_string(),
            json!({"type":"string","description":"Stable chat GUID, chat_identifier, or room_name returned by messages_list_chats."}),
        ),
        (
            "handle".to_string(),
            json!({"type":"string","description":"Phone number or email address."}),
        ),
        (
            "since".to_string(),
            json!({"type":"string","description":"Inclusive RFC3339 timestamp. Defaults to 24 hours ago for recent reads and 30 days ago for search."}),
        ),
        (
            "until".to_string(),
            json!({"type":"string","description":"Exclusive RFC3339 timestamp."}),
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
    if search {
        properties.insert("query".to_string(), json!({"type":"string","minLength":1}));
    }
    let mut schema = json!({"type":"object","properties":properties});
    if search {
        schema["required"] = json!(["query"]);
    }
    schema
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
    fn messages_tools_advertise_enriched_contact_reply_mention_and_reaction_fields() {
        let tools = all_tools();
        let list_chats = tools
            .iter()
            .find(|t| t.name == "messages_list_chats")
            .unwrap();
        assert!(list_chats.description.contains("participant_names"));

        let get_recent = tools
            .iter()
            .find(|t| t.name == "messages_get_recent")
            .unwrap();
        for field in ["sender_name", "reply_to", "mentions", "reactions"] {
            assert!(
                get_recent.description.contains(field),
                "missing {field} in messages_get_recent description"
            );
        }

        let search = tools.iter().find(|t| t.name == "messages_search").unwrap();
        for field in ["sender_name", "reply_to", "mentions", "reactions"] {
            assert!(
                search.description.contains(field),
                "missing {field} in messages_search description"
            );
        }

        assert!(tools.iter().any(|t| t.name == "messages_find_contacts"));
    }
}
