//! Mail MCP tool definitions, surface, and multi-provider routing.

mod compose;
mod deliver;
mod proxy_ing;

pub use deliver::{
    compose, delete_draft, deliver_approved, deliver_direct, save_draft, update_draft,
};

use std::sync::Arc;

#[allow(unused_imports)]
use crate::ToolCallResultExt as _;
use serde_json::{json, Value};

use crate::mcp::accounts::mail_host::MailHost;
use proxy_node_server::mcp_protocol::{ToolCallResult, ToolDefinition};

pub use proxy_ing::resolve_proxy_ing_account;
use proxy_ing::{
    build_proxy_ing_folders, get_proxy_ing_message_payload, matches_proxy_ing_filter,
    parse_search_date_bounds, provider_excludes_proxy_ing, proxy_ing_account_descriptor,
    search_proxy_ing_messages, targets_only_proxy_ing,
};

pub const EMAIL_VOICE_GUIDANCE: &str = "Default to a confident peer-to-peer email voice: avoid deferential shrink-words like \"just wanted to\", \"anyway,\", \"no need to reply\", or \"really enjoyed\". Drop unnecessary technical or numeric parentheticals unless required to act (such as an order ID for support). Vary openings and sign-offs naturally (never a Markdown \"- Name\" bullet). Never use em dashes.";

pub fn tools() -> Vec<ToolDefinition> {
    let provider_enum = json!(["proxy.ing", "google", "microsoft", "local"]);
    vec![
        ToolDefinition {
            name: "mail_list_accounts".to_string(),
            title: Some("List Mail Accounts".to_string()),
            description:
                "List mail accounts available to agents across native <username>@proxy.ing, Google, Microsoft, and local Apple Mail."
                    .to_string(),
            annotations: read_only_annotations(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "provider": {
                        "type": "string",
                        "enum": provider_enum,
                        "description": "Optional provider filter; use proxy.ing for native @proxy.ing email or local for Apple Mail."
                    }
                }
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "mail_list_folders".to_string(),
            title: Some("List Mail Folders".to_string()),
            description:
                "List mail folders or labels across native <username>@proxy.ing, Google, Microsoft, and local Apple Mail accounts. Omit provider and account to search connected accounts."
                    .to_string(),
            annotations: read_only_annotations(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string", "enum": provider_enum },
                    "account": { "type": "string", "description": "Optional account selector: email, account ID, or proxy.ing username." }
                }
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "mail_search_messages".to_string(),
            title: Some("Search Mail".to_string()),
            description:
                "Pass a result message ID to mail_send as reply_to_id to reply. Search mail across native <username>@proxy.ing, Google, Microsoft, and local Apple Mail accounts. Omit provider and account to search connected accounts."
                    .to_string(),
            annotations: read_only_annotations(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Text or provider-native search query." },
                    "subject": { "type": "string", "description": "Optional subject text filter." },
                    "sender": { "type": "string", "description": "Optional sender name or email filter." },
                    "folder": { "type": "string", "description": "Optional folder/mailbox filter (e.g. Inbox, Unread, Sent, Drafts, Archive)." },
                    "mailbox": { "type": "string", "description": "Alias for folder (Inbox, Sent, Drafts, Archive)." },
                    "unread_only": { "type": "boolean", "description": "Only return unread messages." },
                    "since": { "type": "string", "description": "Optional inclusive lower bound in RFC3339 / ISO-8601 (e.g. 2026-12-20T00:00:00Z) or date-only YYYY-MM-DD (interpreted as 00:00:00Z)." },
                    "until": { "type": "string", "description": "Optional exclusive upper bound in RFC3339 / ISO-8601 (e.g. 2026-12-21T00:00:00Z) or date-only YYYY-MM-DD (interpreted as 00:00:00Z)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 20 },
                    "provider": { "type": "string", "enum": provider_enum },
                    "account": { "type": "string", "description": "Optional account selector (e.g. <username>@proxy.ing)." }
                }
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "mail_get_message".to_string(),
            title: Some("Get Mail Message".to_string()),
            description:
                "Read a message or thread. Use the parent message ID as reply_to_id on mail_send."
                    .to_string(),
            annotations: read_only_annotations(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "id": { "type": ["string", "integer"], "description": "Provider message ID or thread ID." },
                    "message_id": { "type": ["string", "integer"], "description": "Alias for id (provider message ID)." },
                    "thread_id": { "type": ["string", "integer"], "description": "Alias for id (thread ID)." },
                    "provider": { "type": "string", "enum": provider_enum },
                    "account": { "type": "string", "description": "Optional account selector." }
                },
                "anyOf": [
                    { "required": ["id"] },
                    { "required": ["message_id"] },
                    { "required": ["thread_id"] }
                ]
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "mail_create_draft".to_string(),
            title: Some("Create Mail Draft".to_string()),
            description: format!(
                "Save a draft without sending it. Pass reply_to_id to draft a reply in its original thread. Proxy tracks drafts it creates and automatically updates or removes superseded Proxy drafts on the same thread or to the same recipients without touching human-written drafts. {EMAIL_VOICE_GUIDANCE}"
            ),
            annotations: write_annotations(),
            input_schema: compose_schema(&provider_enum),
            output_schema: None,
        },
        ToolDefinition {
            name: "mail_update_draft".to_string(),
            title: Some("Update Mail Draft".to_string()),
            description: format!(
                "Update an existing mail draft in place by draft_id across native @proxy.ing, Google, Microsoft, and Apple Mail accounts. Only update drafts created by Proxy unless the user explicitly asks to edit a specific draft. {EMAIL_VOICE_GUIDANCE}"
            ),
            annotations: write_annotations(),
            input_schema: update_draft_schema(&provider_enum),
            output_schema: None,
        },
        ToolDefinition {
            name: "mail_delete_draft".to_string(),
            title: Some("Delete Mail Draft".to_string()),
            description:
                "Delete an existing mail draft by draft_id across native @proxy.ing, Google, Microsoft, and Apple Mail accounts. Fails soft if the draft was already deleted. Only delete drafts created by Proxy unless the user explicitly asks to remove a specific draft."
                    .to_string(),
            annotations: delete_annotations(),
            input_schema: delete_draft_schema(&provider_enum),
            output_schema: None,
        },
        ToolDefinition {
            name: "mail_send".to_string(),
            title: Some("Send Mail".to_string()),
            description: format!(
                "Send an email or pass reply_to_id to reply in its original thread. By default agent sends stage a pending Move (status: \"pending\", sent: false, move_id); do not resubmit it. When Agent Send Email is enabled on this Mac, local sends deliver immediately and return sent: true with the provider receipt. Sending automatically cleans up superseded Proxy-created drafts on the same thread or to the same recipients. {EMAIL_VOICE_GUIDANCE}"
            ),
            annotations: write_annotations(),
            input_schema: compose_schema(&provider_enum),
            output_schema: None,
        },
    ]
}

fn compose_schema(provider_enum: &Value) -> Value {
    json!({
        "type": "object",
        "properties": {
            "to": {
                "oneOf": [
                    { "type": "string" },
                    { "type": "array", "items": { "type": "string" } }
                ],
                "description": "Primary recipient address(es)."
            },
            "cc": {
                "oneOf": [
                    { "type": "string" },
                    { "type": "array", "items": { "type": "string" } }
                ]
            },
            "bcc": {
                "oneOf": [
                    { "type": "string" },
                    { "type": "array", "items": { "type": "string" } }
                ]
            },
            "subject": { "type": "string" },
            "body": { "type": "string" },
            "reply_to_id": { "type": "string", "description": "Parent message ID for a native reply." },
            "mailbox": { "type": "string", "description": "Parent mailbox when replying through Apple Mail without index access." },
            "reply_all": { "type": "boolean", "default": false },
            "content_type": {
                "type": "string",
                "enum": ["text/plain", "text/html"],
                "default": "text/plain"
            },
            "provider": { "type": "string", "enum": provider_enum },
            "account": {
                "type": "string",
                "description": "Account selector (e.g. <username>@proxy.ing or provider: \"proxy.ing\"). Defaults to your built-in @proxy.ing inbox when no external writable account is connected."
            },
            "from": {
                "type": "string",
                "description": "Optional sender email selector (e.g. <username>@proxy.ing)."
            }
        },
        "required": ["body"],
        "anyOf": [{"required": ["reply_to_id"]}, {"required": ["to", "subject"]}]
    })
}

fn update_draft_schema(provider_enum: &Value) -> Value {
    let mut schema = compose_schema(provider_enum);
    if let Some(props) = schema["properties"].as_object_mut() {
        props.insert(
            "draft_id".to_string(),
            json!({
                "type": "string",
                "description": "Existing draft ID to update."
            }),
        );
    }
    schema["required"] = json!(["draft_id", "body"]);
    schema
}

fn delete_draft_schema(provider_enum: &Value) -> Value {
    json!({
        "type": "object",
        "properties": {
            "draft_id": {
                "type": "string",
                "description": "Existing draft ID to delete."
            },
            "provider": { "type": "string", "enum": provider_enum },
            "account": {
                "type": "string",
                "description": "Optional account selector (email, account ID, or proxy.ing username). Inferred automatically for tracked Proxy drafts."
            }
        },
        "required": ["draft_id"]
    })
}

fn delete_annotations() -> Value {
    json!({
        "readOnlyHint": false,
        "destructiveHint": true,
        "idempotentHint": true,
        "openWorldHint": true
    })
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

pub async fn handle_list_accounts(args: Value) -> ToolCallResult {
    handle_list_accounts_with_host(args, None).await
}

pub async fn handle_list_accounts_with_host(
    args: Value,
    pool: Option<Arc<dyn MailHost>>,
) -> ToolCallResult {
    let (local_email, include_proxy) = if provider_excludes_proxy_ing(&args) {
        (String::new(), false)
    } else {
        let email = resolve_proxy_ing_account(&pool);
        let inc = matches_proxy_ing_filter(&args, &email);
        (email, inc)
    };
    let proxy_account = include_proxy.then(|| proxy_ing_account_descriptor(&pool, &local_email));

    if include_proxy && targets_only_proxy_ing(&args, &local_email) {
        return ToolCallResult::structured(json!({
            "source": "mail",
            "accounts": [proxy_account.unwrap()],
            "providers": ["proxy.ing"],
            "errors": [],
        }));
    }

    match crate::bridge::call_swift_async("mail.list_accounts", &args).await {
        Ok(mut value) => {
            if let Some(proxy_account) = proxy_account {
                if let Some(accounts) = value.get_mut("accounts").and_then(Value::as_array_mut) {
                    accounts.insert(0, proxy_account);
                }
                if let Some(providers) = value.get_mut("providers").and_then(Value::as_array_mut) {
                    let already = providers.iter().any(|p| p.as_str() == Some("proxy.ing"));
                    if !already {
                        providers.insert(0, json!("proxy.ing"));
                    }
                }
            }
            let warnings = collect_external_warnings(&value);
            if let Some(obj) = value.as_object_mut() {
                if !warnings.is_empty() {
                    obj.insert("warnings".to_string(), json!(warnings));
                }
            }
            ToolCallResult::structured(value)
        }
        Err(err) => {
            if let Some(proxy_account) = proxy_account {
                ToolCallResult::structured(json!({
                    "source": "mail",
                    "accounts": [proxy_account],
                    "providers": ["proxy.ing"],
                    "errors": external_bridge_error_entries(&args, &err),
                }))
            } else {
                ToolCallResult::error(err.to_string())
            }
        }
    }
}

pub async fn handle_list_folders(args: Value) -> ToolCallResult {
    handle_list_folders_with_host(args, None).await
}

pub async fn handle_list_folders_with_host(
    args: Value,
    pool: Option<Arc<dyn MailHost>>,
) -> ToolCallResult {
    let (local_email, include_proxy) = if provider_excludes_proxy_ing(&args) {
        (String::new(), false)
    } else {
        let email = resolve_proxy_ing_account(&pool);
        let inc = matches_proxy_ing_filter(&args, &email);
        (email, inc)
    };
    let proxy_result = if include_proxy {
        let proxy_account = proxy_ing_account_descriptor(&pool, &local_email);
        let proxy_folders = build_proxy_ing_folders(&pool, &local_email);
        let proxy_provider_entry = json!({
            "provider": "proxy.ing",
            "accounts": [proxy_account],
            "result": {
                "succeeded": true,
                "account": local_email,
                "folders": proxy_folders,
            }
        });
        Some((proxy_folders, proxy_provider_entry))
    } else {
        None
    };

    if include_proxy && targets_only_proxy_ing(&args, &local_email) {
        let (proxy_folders, proxy_provider_entry) = proxy_result.unwrap();
        return ToolCallResult::structured(json!({
            "source": "mail",
            "provider": "proxy.ing",
            "account": local_email,
            "folders": proxy_folders,
            "results": [proxy_provider_entry],
            "errors": [],
        }));
    }

    match crate::bridge::call_swift_async("mail.list_folders", &args).await {
        Ok(mut value) => {
            let external_folders =
                collect_external_items(&value, &["folders", "mailboxes", "labels"]);
            let combined_folders = if let Some((proxy_folders, proxy_provider_entry)) = proxy_result
            {
                if let Some(results) = value.get_mut("results").and_then(Value::as_array_mut) {
                    results.insert(0, proxy_provider_entry);
                }
                let mut all = proxy_folders;
                all.extend(external_folders);
                all
            } else {
                external_folders
            };
            let warnings = collect_external_warnings(&value);
            if let Some(obj) = value.as_object_mut() {
                obj.insert("folders".to_string(), json!(combined_folders));
                if !warnings.is_empty() {
                    obj.insert("warnings".to_string(), json!(warnings));
                }
            }
            ToolCallResult::structured(value)
        }
        Err(err) => {
            if let Some((proxy_folders, proxy_provider_entry)) = proxy_result {
                ToolCallResult::structured(json!({
                    "source": "mail",
                    "provider": "proxy.ing",
                    "account": local_email,
                    "folders": proxy_folders,
                    "results": [proxy_provider_entry],
                    "errors": external_bridge_error_entries(&args, &err),
                }))
            } else {
                ToolCallResult::error(err.to_string())
            }
        }
    }
}

pub async fn handle_search_messages(args: Value) -> ToolCallResult {
    handle_search_messages_with_host(args, None).await
}

pub async fn handle_search_messages_with_host(
    args: Value,
    pool: Option<Arc<dyn MailHost>>,
) -> ToolCallResult {
    let date_bounds = match parse_search_date_bounds(&args) {
        Ok(bounds) => bounds,
        Err(message) => return ToolCallResult::error(message),
    };
    let (local_email, include_proxy) = if provider_excludes_proxy_ing(&args) {
        (String::new(), false)
    } else {
        let email = resolve_proxy_ing_account(&pool);
        let inc = matches_proxy_ing_filter(&args, &email);
        (email, inc)
    };
    let proxy_result = if include_proxy {
        let proxy_account = proxy_ing_account_descriptor(&pool, &local_email);
        let (proxy_messages, unread_count) =
            search_proxy_ing_messages(&pool, &args, &local_email, date_bounds);
        let proxy_provider_entry = json!({
            "provider": "proxy.ing",
            "accounts": [proxy_account],
            "result": {
                "succeeded": true,
                "account": local_email,
                "unread_count": unread_count,
                "messages": proxy_messages,
                "count": proxy_messages.len(),
            }
        });
        Some((proxy_messages, unread_count, proxy_provider_entry))
    } else {
        None
    };

    if include_proxy && targets_only_proxy_ing(&args, &local_email) {
        let (proxy_messages, unread_count, proxy_provider_entry) = proxy_result.unwrap();
        return ToolCallResult::structured(json!({
            "source": "mail",
            "provider": "proxy.ing",
            "account": local_email,
            "unread_count": unread_count,
            "messages": proxy_messages,
            "count": proxy_messages.len(),
            "results": [proxy_provider_entry],
            "errors": [],
        }));
    }

    let (bridge_args, effective_unread_only) = normalize_external_mail_search_arguments(&args);
    match crate::bridge::call_swift_async("mail.search_messages", &bridge_args).await {
        Ok(mut value) => {
            if effective_unread_only {
                retain_unread_external_messages(&mut value);
            }
            let external_messages = collect_external_items(&value, &["messages", "threads"]);
            let combined_messages =
                if let Some((proxy_messages, _, proxy_provider_entry)) = proxy_result {
                    if let Some(results) = value.get_mut("results").and_then(Value::as_array_mut) {
                        results.insert(0, proxy_provider_entry);
                    }
                    let mut all = proxy_messages;
                    all.extend(external_messages);
                    all
                } else {
                    external_messages
                };
            let warnings = collect_external_warnings(&value);
            if let Some(obj) = value.as_object_mut() {
                obj.insert("count".to_string(), json!(combined_messages.len()));
                obj.insert("messages".to_string(), json!(combined_messages));
                if !warnings.is_empty() {
                    obj.insert("warnings".to_string(), json!(warnings));
                }
            }
            ToolCallResult::structured(value)
        }
        Err(err) => {
            if let Some((proxy_messages, unread_count, proxy_provider_entry)) = proxy_result {
                ToolCallResult::structured(json!({
                    "source": "mail",
                    "provider": "proxy.ing",
                    "account": local_email,
                    "unread_count": unread_count,
                    "messages": proxy_messages,
                    "count": proxy_messages.len(),
                    "results": [proxy_provider_entry],
                    "errors": external_bridge_error_entries(&args, &err),
                }))
            } else {
                ToolCallResult::error(err.to_string())
            }
        }
    }
}

fn non_empty_string_field<'a>(object: &'a Value, key: &str) -> Option<&'a str> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn normalize_external_mail_search_arguments(args: &Value) -> (Value, bool) {
    let mut bridge_args = match args {
        Value::Object(_) => args.clone(),
        _ => Value::Object(Default::default()),
    };
    let requested_mailbox = non_empty_string_field(args, "mailbox")
        .or_else(|| non_empty_string_field(args, "folder"))
        .map(|raw| raw.strip_prefix("proxy.ing:").map(str::trim).unwrap_or(raw))
        .filter(|value| !value.is_empty());

    let unread_from_folder =
        requested_mailbox.is_some_and(|mailbox| mailbox.eq_ignore_ascii_case("unread"));
    let effective_unread_only = args
        .get("unread_only")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || unread_from_folder;

    let normalized_mailbox = match requested_mailbox {
        Some(mailbox) if mailbox.eq_ignore_ascii_case("unread") => None,
        Some(mailbox) if mailbox.eq_ignore_ascii_case("archived") => Some("Archive".to_string()),
        Some(mailbox) => Some(mailbox.to_string()),
        None => None,
    };

    if let Some(object) = bridge_args.as_object_mut() {
        object.remove("folder");
        match normalized_mailbox {
            Some(mailbox) => {
                object.insert("mailbox".to_string(), Value::String(mailbox));
            }
            None => {
                object.remove("mailbox");
            }
        }
    }

    let targets_google_only = non_empty_string_field(args, "provider")
        .is_some_and(|provider| provider.eq_ignore_ascii_case("google"));
    if effective_unread_only && targets_google_only {
        let updated_query = match non_empty_string_field(&bridge_args, "query") {
            Some(query) => {
                let lower = query.to_ascii_lowercase();
                if lower.contains("is:unread") || lower.contains("label:unread") {
                    query.to_string()
                } else {
                    format!("{query} is:unread")
                }
            }
            None => "is:unread".to_string(),
        };
        if let Some(object) = bridge_args.as_object_mut() {
            object.insert("query".to_string(), Value::String(updated_query));
        }
    }

    let has_external_search_filter = [
        "query",
        "subject",
        "sender",
        "from",
        "attachment",
        "mailbox",
        "since",
        "until",
    ]
    .iter()
    .any(|key| non_empty_string_field(&bridge_args, key).is_some());

    if !has_external_search_filter {
        if let Some(object) = bridge_args.as_object_mut() {
            object.insert("mailbox".to_string(), Value::String("Inbox".to_string()));
        }
    }

    (bridge_args, effective_unread_only)
}

fn message_is_unread(message: &Value) -> bool {
    if let Some(unread) = message.get("unread").and_then(Value::as_bool) {
        return unread;
    }
    if let Some(read) = message
        .get("read")
        .or_else(|| message.get("is_read"))
        .and_then(Value::as_bool)
    {
        return !read;
    }
    if let Some(labels) = message.get("label_ids").and_then(Value::as_array) {
        return labels
            .iter()
            .filter_map(Value::as_str)
            .any(|label| label.eq_ignore_ascii_case("UNREAD"));
    }
    false
}

fn retain_unread_external_messages(value: &mut Value) {
    if let Some(results) = value.get_mut("results").and_then(Value::as_array_mut) {
        for entry in results {
            if non_empty_string_field(entry, "provider")
                .is_some_and(|provider| provider.eq_ignore_ascii_case("proxy.ing"))
            {
                continue;
            }
            if let Some(result_object) = entry.get_mut("result").and_then(Value::as_object_mut) {
                if let Some(messages) = result_object
                    .get_mut("messages")
                    .and_then(Value::as_array_mut)
                {
                    messages.retain(message_is_unread);
                    let count = messages.len();
                    if result_object.contains_key("count") {
                        result_object.insert("count".to_string(), json!(count));
                    }
                }
                if let Some(threads) = result_object
                    .get_mut("threads")
                    .and_then(Value::as_array_mut)
                {
                    threads.retain(message_is_unread);
                }
            }
        }
    }
    if let Some(top_messages) = value.get_mut("messages").and_then(Value::as_array_mut) {
        top_messages.retain(message_is_unread);
    }
}

fn collect_external_items(value: &Value, candidate_keys: &[&str]) -> Vec<Value> {
    if let Some(first_key) = candidate_keys.first() {
        if let Some(top_items) = value.get(*first_key).and_then(Value::as_array) {
            return top_items.clone();
        }
    }
    let mut collected = Vec::new();
    let Some(results) = value.get("results").and_then(Value::as_array) else {
        return collected;
    };
    for entry in results {
        if non_empty_string_field(entry, "provider")
            .is_some_and(|provider| provider.eq_ignore_ascii_case("proxy.ing"))
        {
            continue;
        }
        let Some(result_object) = entry.get("result").and_then(Value::as_object) else {
            continue;
        };
        for key in candidate_keys {
            if let Some(items) = result_object.get(*key).and_then(Value::as_array) {
                collected.extend(items.iter().cloned());
                break;
            }
        }
    }
    collected
}

fn collect_external_warnings(value: &Value) -> Vec<Value> {
    let mut warnings = Vec::new();
    let mut push_unique = |item: &Value| {
        if item.as_str().is_some_and(|s| s.trim().is_empty()) {
            return;
        }
        if !warnings.contains(item) {
            warnings.push(item.clone());
        }
    };
    if let Some(top) = value.get("warnings").and_then(Value::as_array) {
        for item in top {
            push_unique(item);
        }
    }
    if let Some(results) = value.get("results").and_then(Value::as_array) {
        for entry in results {
            let Some(result_object) = entry.get("result").and_then(Value::as_object) else {
                continue;
            };
            if let Some(result_warnings) = result_object.get("warnings").and_then(Value::as_array) {
                for item in result_warnings {
                    push_unique(item);
                }
            }
        }
    }
    if let Some(accounts) = value.get("accounts").and_then(Value::as_array) {
        for account in accounts {
            if let Some(account_warnings) = account.get("warnings").and_then(Value::as_array) {
                for item in account_warnings {
                    push_unique(item);
                }
            }
        }
    }
    warnings
}

fn is_absent_external_mail_bridge_error(err: &crate::IntegrationError) -> bool {
    if !crate::bridge::swift_bridge_registered() {
        return true;
    }
    let lower = err.to_string().to_ascii_lowercase();
    lower.contains("swift bridge callback not registered")
        || lower.contains("no connected accounts")
        || lower.contains("no connected writable accounts")
}

fn external_bridge_error_entries(args: &Value, err: &crate::IntegrationError) -> Vec<Value> {
    if is_absent_external_mail_bridge_error(err) {
        return Vec::new();
    }
    let provider = non_empty_string_field(args, "provider")
        .filter(|provider| {
            !provider.eq_ignore_ascii_case("proxy.ing")
                && !provider.eq_ignore_ascii_case("proxying")
        })
        .unwrap_or("external");
    vec![json!({
        "provider": provider,
        "error": err.to_string(),
    })]
}

pub async fn handle_get_message(args: Value) -> ToolCallResult {
    handle_get_message_with_host(args, None).await
}

pub async fn handle_get_message_with_host(
    mut args: Value,
    pool: Option<Arc<dyn MailHost>>,
) -> ToolCallResult {
    // Normalize before lookup so the Swift bridge also receives string IDs.
    for key in ["id", "message_id", "thread_id"] {
        if let Some(value) = args.get_mut(key) {
            if value.is_i64() || value.is_u64() {
                *value = Value::String(value.to_string());
            }
        }
    }
    let local_email = resolve_proxy_ing_account(&pool);
    let Some(id) = args
        .get("id")
        .or_else(|| args.get("message_id"))
        .or_else(|| args.get("thread_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return ToolCallResult::error("Missing required 'id' parameter".to_string());
    };

    if matches_proxy_ing_filter(&args, &local_email) {
        if let Some(payload) = get_proxy_ing_message_payload(&pool, &id, &local_email) {
            return ToolCallResult::structured(payload);
        }
    }

    if targets_only_proxy_ing(&args, &local_email) {
        return ToolCallResult::error(format!("Message '{id}' not found in {local_email} mailbox"));
    }

    let mut bridge_args = args;
    if let Some(obj) = bridge_args.as_object_mut() {
        obj.entry("id").or_insert_with(|| json!(id));
    }
    match crate::bridge::call_swift_async("mail.get_message", &bridge_args).await {
        Ok(value) => ToolCallResult::structured(value),
        Err(err) => ToolCallResult::error(err.to_string()),
    }
}
