#[allow(unused_imports)]
use crate::error::ToolCallResultExt as _;
use std::collections::HashMap;

use crate::messages::{ChatSummary, MessageQuery, MessageRecord, MessagesStore, SendRequest};
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};

use proxy_node_server::mcp_protocol::{ToolCallRequest, ToolCallResult, ToolContent};

pub(super) async fn handle_tool_call(
    call: &ToolCallRequest,
    host: std::sync::Arc<dyn super::MessageApprovalHost>,
    agent: Option<String>,
    seat: Option<String>,
) -> ToolCallResult {
    let args = call.arguments.clone().unwrap_or_else(|| json!({}));
    match call.name.as_str() {
        "messages_check_access" => blocking_store(|store| store.check_access()).await,
        "messages_list_chats" => {
            let limit = usize_arg(&args, "limit", 50);
            let offset = usize_arg(&args, "offset", 0);
            blocking_store(move |store| {
                let mut chats = store.chats(limit, offset)?;
                supplement_chat_contacts(&mut chats);
                Ok(chats)
            })
            .await
        }
        "messages_get_recent" => match message_query(&args, Some(Duration::hours(24))) {
            Ok(query) => {
                blocking_store(move |store| {
                    let mut messages = store.messages(query)?;
                    supplement_message_contacts(&mut messages);
                    Ok(messages)
                })
                .await
            }
            Err(error) => ToolCallResult::error(error),
        },
        "messages_search" => {
            let Some(term) = string_arg(&args, "query") else {
                return ToolCallResult::error("query is required");
            };
            match message_query(&args, None) {
                Ok(query) => {
                    blocking_store(move |store| {
                        let mut messages = store.search(&term, query)?;
                        supplement_message_contacts(&mut messages);
                        Ok(messages)
                    })
                    .await
                }
                Err(error) => ToolCallResult::error(error),
            }
        }
        "messages_list_attachments" => match message_query(&args, None) {
            Ok(query) => blocking_store(move |store| store.attachments(query)).await,
            Err(error) => ToolCallResult::error(error),
        },
        "messages_get_attachment" => {
            let Some(attachment_id) = args.get("attachment_id").and_then(Value::as_i64) else {
                return ToolCallResult::error("attachment_id is required");
            };
            let max_inline = args
                .get("max_inline_bytes")
                .and_then(Value::as_u64)
                .map(|value| value.min(10_000_000) as usize);
            match blocking_store_value(move |store| store.attachment(attachment_id, max_inline))
                .await
            {
                Ok(value) => attachment_tool_result(value),
                Err(error) => ToolCallResult::error(error),
            }
        }
        "messages_find_contacts" => call_bridge("messages.find_contacts", args).await,
        "messages_send" => match serde_json::from_value::<SendRequest>(args) {
            Ok(mut request) => {
                if let Some(ref mut text) = request.text {
                    *text = text.replace(" \u{2014} ", " - ").replace('\u{2014}', "-");
                }
                host.propose(request, call.caller, agent, seat)
                    .await
                    .map(ToolCallResult::structured)
                    .unwrap_or_else(ToolCallResult::error)
            }
            Err(error) => ToolCallResult::error(format!("invalid messages_send request: {error}")),
        },
        _ => ToolCallResult::error(format!("Unknown messages tool: {}", call.name)),
    }
}

fn supplement_chat_contacts(chats: &mut [ChatSummary]) {
    if !crate::bridge::swift_bridge_registered() {
        return;
    }
    let mut cache = HashMap::<String, Option<String>>::new();
    for chat in chats {
        for participant in &mut chat.participant_names {
            if participant.name.is_none() {
                participant.name = lookup_bridge_contact(&participant.handle, &mut cache);
            }
        }
        if chat.display_name.is_none() && chat.participant_names.len() == 1 {
            chat.display_name = chat.participant_names[0].name.clone();
        }
    }
}

fn supplement_message_contacts(messages: &mut [MessageRecord]) {
    if !crate::bridge::swift_bridge_registered() {
        return;
    }
    let mut cache = HashMap::<String, Option<String>>::new();
    for message in messages {
        if message.sender_name.is_none() {
            if let Some(sender) = message.sender.as_deref() {
                message.sender_name = lookup_bridge_contact(sender, &mut cache);
            }
        }
        if let Some(reply) = &mut message.reply_to {
            if reply.sender_name.is_none() {
                if let Some(sender) = reply.sender.as_deref() {
                    reply.sender_name = lookup_bridge_contact(sender, &mut cache);
                }
            }
        }
        for mention in &mut message.mentions {
            if mention.name.is_none() {
                mention.name = lookup_bridge_contact(&mention.handle, &mut cache);
            }
        }
        for reaction in &mut message.reactions {
            if reaction.sender_name.is_none() {
                if let Some(sender) = reaction.sender.as_deref() {
                    reaction.sender_name = lookup_bridge_contact(sender, &mut cache);
                }
            }
        }
    }
}

fn lookup_bridge_contact(
    handle: &str,
    cache: &mut HashMap<String, Option<String>>,
) -> Option<String> {
    let trimmed = handle.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(cached) = cache.get(trimmed) {
        return cached.clone();
    }
    let resolved = crate::bridge::call_swift(
        "messages.find_contacts",
        &json!({ "query": trimmed, "limit": 1 }),
    )
    .ok()
    .and_then(|value| {
        value
            .get("contacts")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .and_then(|item| item.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
    });
    cache.insert(trimmed.to_string(), resolved.clone());
    resolved
}

async fn blocking_store<T, F>(operation: F) -> ToolCallResult
where
    T: serde::Serialize + Send + 'static,
    F: FnOnce(MessagesStore) -> Result<T, crate::messages::MessagesError> + Send + 'static,
{
    blocking_store_value(operation)
        .await
        .map(ToolCallResult::structured)
        .unwrap_or_else(ToolCallResult::error)
}

async fn blocking_store_value<T, F>(operation: F) -> Result<Value, String>
where
    T: serde::Serialize + Send + 'static,
    F: FnOnce(MessagesStore) -> Result<T, crate::messages::MessagesError> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let store = MessagesStore::default_for_current_user()?;
        operation(store)
    })
    .await
    .map_err(|error| format!("Messages worker failed: {error}"))
    .and_then(|result| result.map_err(|error| error.to_string()))
    .and_then(|value| serde_json::to_value(value).map_err(|error| error.to_string()))
}

fn attachment_tool_result(mut value: Value) -> ToolCallResult {
    let mime_type = value
        .pointer("/attachment/mime_type")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    let truncated = value
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_image = mime_type
        .as_deref()
        .is_some_and(|m| m.starts_with("image/"));

    if is_image && !truncated {
        if let Some(data) = value
            .as_object_mut()
            .and_then(|obj| obj.remove("base64"))
            .and_then(|v| v.as_str().map(str::to_string))
            .filter(|s| !s.is_empty())
        {
            let mime_type = mime_type.unwrap_or_else(|| "image/png".to_string());
            let text = value.to_string();
            return ToolCallResult {
                content: vec![
                    ToolContent::Text { text },
                    ToolContent::Image { data, mime_type },
                ],
                structured_content: Some(value),
                is_error: None,
            };
        }
    }

    ToolCallResult::structured(value)
}

async fn call_bridge(command: &str, args: Value) -> ToolCallResult {
    match crate::bridge::call_swift_async(command, &args).await {
        Ok(value) => ToolCallResult::structured(value),
        Err(error) => ToolCallResult::error(error.to_string()),
    }
}

/// Build a message query. `default_window` is the fallback lookback when the caller
/// omits `since`; `None` means no lower bound at all.
fn message_query(args: &Value, default_window: Option<Duration>) -> Result<MessageQuery, String> {
    let since = match string_arg(args, "since") {
        Some(value) => Some(parse_datetime("since", &value)?),
        None => default_window.map(|window| Utc::now() - window),
    };
    let until = string_arg(args, "until")
        .map(|value| parse_datetime("until", &value))
        .transpose()?;
    Ok(MessageQuery {
        chat: string_arg(args, "chat"),
        handle: string_arg(args, "handle"),
        since,
        until,
        limit: usize_arg(args, "limit", 50),
        offset: usize_arg(args, "offset", 0),
    })
}

fn parse_datetime(label: &str, value: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(value)
        .map(|date| date.with_timezone(&Utc))
        .map_err(|error| format!("{label} must be RFC3339: {error}"))
}

fn string_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn usize_arg(args: &Value, key: &str, default: usize) -> usize {
    args.get(key)
        .and_then(Value::as_u64)
        .map(|value| value as usize)
        .unwrap_or(default)
}

#[cfg(test)]
mod window_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_omitted_window_means_no_lower_bound() {
        assert!(
            message_query(&json!({}), None)
                .expect("query builds")
                .since
                .is_none(),
            "search and attachments must not invent a lookback window"
        );
    }

    #[test]
    fn a_recent_read_still_defaults_to_a_day() {
        let query = message_query(&json!({}), Some(Duration::hours(24))).expect("query builds");
        let since = query.since.expect("recent reads keep their window");
        let expected = Utc::now() - Duration::hours(24);
        assert!(
            (since - expected).num_seconds().abs() <= 5,
            "recent read window drifted: {since} vs {expected}"
        );
    }

    #[test]
    fn an_explicit_since_always_wins() {
        let query = message_query(
            &json!({"since": "2024-01-02T03:04:05Z"}),
            Some(Duration::days(30)),
        )
        .expect("query builds");
        assert_eq!(
            query.since.expect("explicit since"),
            DateTime::parse_from_rfc3339("2024-01-02T03:04:05Z")
                .unwrap()
                .with_timezone(&Utc)
        );
    }

    #[test]
    fn a_malformed_since_is_still_rejected() {
        assert!(message_query(&json!({"since": "yesterday"}), None).is_err());
    }
}
