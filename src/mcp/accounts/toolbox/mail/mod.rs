//! Mail MCP tool definitions, surface, and multi-provider routing.

mod proxy_ing;

use std::sync::Arc;

#[allow(unused_imports)]
use crate::ToolCallResultExt as _;
use serde_json::{json, Value};

use crate::mcp::accounts::mail_host::MailHost;
use proxy_node_server::mcp_protocol::{ToolCallResult, ToolDefinition};

pub use proxy_ing::resolve_proxy_ing_account;
use proxy_ing::{
    all_recipients_are_proxy_ing, build_proxy_ing_folders, compose_proxy_ing_mail,
    format_external_reply_request, get_proxy_ing_message_payload, has_explicit_mail_selector,
    matches_proxy_ing_filter, proxy_ing_account_descriptor, reply_proxy_ing_mail,
    search_proxy_ing_messages, targets_only_proxy_ing,
};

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
                "List mail folders or labels across native <username>@proxy.ing, Google, Microsoft, and local Apple Mail accounts. Omit provider and account to fan out across every connected mail account."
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
                "Search mail across native <username>@proxy.ing, Google, Microsoft, and local Apple Mail accounts. Omit provider and account to fan out across every connected mail account."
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
                    "since": { "type": "string", "description": "Optional inclusive ISO-8601 lower bound." },
                    "until": { "type": "string", "description": "Optional exclusive ISO-8601 upper bound." },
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
                "Fetch a full email message or thread by ID across native <username>@proxy.ing and connected mail accounts."
                    .to_string(),
            annotations: read_only_annotations(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Provider message ID or thread ID." },
                    "provider": { "type": "string", "enum": provider_enum },
                    "account": { "type": "string", "description": "Optional account selector." }
                },
                "required": ["id"]
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "mail_create_draft".to_string(),
            title: Some("Create Mail Draft".to_string()),
            description:
                "Create a draft email message on native <username>@proxy.ing or a connected writable mail account."
                    .to_string(),
            annotations: write_annotations(),
            input_schema: compose_schema(&provider_enum),
            output_schema: None,
        },
        ToolDefinition {
            name: "mail_send".to_string(),
            title: Some("Send Mail".to_string()),
            description:
                "Send an email message from native <username>@proxy.ing or a connected writable mail account."
                    .to_string(),
            annotations: write_annotations(),
            input_schema: compose_schema(&provider_enum),
            output_schema: None,
        },
        ToolDefinition {
            name: "mail_reply".to_string(),
            title: Some("Reply to Mail".to_string()),
            description:
                "Reply to an existing email message or thread from native <username>@proxy.ing or a connected writable mail account, preserving thread headers."
                    .to_string(),
            annotations: write_annotations(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Message ID or thread ID to reply to." },
                    "body": { "type": "string", "description": "Reply body content." },
                    "reply_all": { "type": "boolean", "description": "Include original To/Cc recipients (default false)." },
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
                    "subject": { "type": "string", "description": "Optional subject override (defaults to Re: <original subject>)." },
                    "content_type": {
                        "type": "string",
                        "enum": ["text/plain", "text/html"],
                        "default": "text/plain"
                    },
                    "provider": { "type": "string", "enum": provider_enum },
                    "account": { "type": "string", "description": "Optional account selector (e.g. <username>@proxy.ing)." }
                },
                "required": ["id", "body"]
            }),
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
            "thread_id": { "type": "string", "description": "Optional thread ID to attach to." },
            "in_reply_to": { "type": "string", "description": "Optional RFC 5322 Message-ID being replied to." },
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
        "required": ["to", "subject", "body"]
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
    let local_email = resolve_proxy_ing_account(&pool);
    let include_proxy = matches_proxy_ing_filter(&args, &local_email);
    let proxy_account = proxy_ing_account_descriptor(&pool, &local_email);

    if targets_only_proxy_ing(&args, &local_email) {
        return ToolCallResult::structured(json!({
            "source": "mail",
            "accounts": [proxy_account],
            "providers": ["proxy.ing"],
            "errors": [],
        }));
    }

    match crate::bridge::call_swift_async("mail.list_accounts", &args).await {
        Ok(mut value) => {
            if include_proxy {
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
            ToolCallResult::structured(value)
        }
        Err(err) if include_proxy => ToolCallResult::structured(json!({
            "source": "mail",
            "accounts": [proxy_account],
            "providers": ["proxy.ing"],
            "errors": external_bridge_error_entries(&args, &err),
        })),
        Err(err) => ToolCallResult::error(err.to_string()),
    }
}

pub async fn handle_list_folders(args: Value) -> ToolCallResult {
    handle_list_folders_with_host(args, None).await
}

pub async fn handle_list_folders_with_host(
    args: Value,
    pool: Option<Arc<dyn MailHost>>,
) -> ToolCallResult {
    let local_email = resolve_proxy_ing_account(&pool);
    let include_proxy = matches_proxy_ing_filter(&args, &local_email);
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

    if targets_only_proxy_ing(&args, &local_email) {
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
            let combined_folders = if include_proxy {
                if let Some(results) = value.get_mut("results").and_then(Value::as_array_mut) {
                    results.insert(0, proxy_provider_entry);
                }
                let mut all = proxy_folders;
                all.extend(external_folders);
                all
            } else {
                external_folders
            };
            if let Some(obj) = value.as_object_mut() {
                obj.insert("folders".to_string(), json!(combined_folders));
            }
            ToolCallResult::structured(value)
        }
        Err(err) if include_proxy => ToolCallResult::structured(json!({
            "source": "mail",
            "provider": "proxy.ing",
            "account": local_email,
            "folders": proxy_folders,
            "results": [proxy_provider_entry],
            "errors": external_bridge_error_entries(&args, &err),
        })),
        Err(err) => ToolCallResult::error(err.to_string()),
    }
}

pub async fn handle_search_messages(args: Value) -> ToolCallResult {
    handle_search_messages_with_host(args, None).await
}

pub async fn handle_search_messages_with_host(
    args: Value,
    pool: Option<Arc<dyn MailHost>>,
) -> ToolCallResult {
    let local_email = resolve_proxy_ing_account(&pool);
    let include_proxy = matches_proxy_ing_filter(&args, &local_email);
    let proxy_account = proxy_ing_account_descriptor(&pool, &local_email);
    let (proxy_messages, unread_count) = search_proxy_ing_messages(&pool, &args, &local_email);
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

    if targets_only_proxy_ing(&args, &local_email) {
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
            let combined_messages = if include_proxy {
                if let Some(results) = value.get_mut("results").and_then(Value::as_array_mut) {
                    results.insert(0, proxy_provider_entry);
                }
                let mut all = proxy_messages;
                all.extend(external_messages);
                all
            } else {
                external_messages
            };
            if let Some(obj) = value.as_object_mut() {
                obj.insert("count".to_string(), json!(combined_messages.len()));
                obj.insert("messages".to_string(), json!(combined_messages));
            }
            ToolCallResult::structured(value)
        }
        Err(err) if include_proxy => ToolCallResult::structured(json!({
            "source": "mail",
            "provider": "proxy.ing",
            "account": local_email,
            "unread_count": unread_count,
            "messages": proxy_messages,
            "count": proxy_messages.len(),
            "results": [proxy_provider_entry],
            "errors": external_bridge_error_entries(&args, &err),
        })),
        Err(err) => ToolCallResult::error(err.to_string()),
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
    args: Value,
    pool: Option<Arc<dyn MailHost>>,
) -> ToolCallResult {
    let local_email = resolve_proxy_ing_account(&pool);
    let Some(id) = args
        .get("id")
        .or_else(|| args.get("thread_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolCallResult::error("Missing required 'id' parameter".to_string());
    };

    if matches_proxy_ing_filter(&args, &local_email) {
        if let Some(payload) = get_proxy_ing_message_payload(&pool, id, &local_email) {
            return ToolCallResult::structured(payload);
        }
    }

    if targets_only_proxy_ing(&args, &local_email) {
        return ToolCallResult::error(format!("Message '{id}' not found in {local_email} mailbox"));
    }

    match crate::bridge::call_swift_async("mail.get_message", &args).await {
        Ok(value) => ToolCallResult::structured(value),
        Err(err) => ToolCallResult::error(err.to_string()),
    }
}

pub async fn handle_create_draft(args: Value) -> ToolCallResult {
    handle_create_draft_with_host(args, None).await
}

pub async fn handle_create_draft_with_host(
    args: Value,
    pool: Option<Arc<dyn MailHost>>,
) -> ToolCallResult {
    compose_with_host(args, pool, true).await
}

pub async fn handle_send(args: Value) -> ToolCallResult {
    handle_send_with_host(args, None).await
}

pub async fn handle_send_with_host(args: Value, pool: Option<Arc<dyn MailHost>>) -> ToolCallResult {
    compose_with_host(args, pool, false).await
}

async fn has_connected_external_writable_mail_account() -> bool {
    let Ok(value) =
        crate::bridge::call_swift_async("mail.list_accounts", &json!({"writable_only": true}))
            .await
    else {
        return false;
    };
    value
        .get("accounts")
        .and_then(Value::as_array)
        .is_some_and(|accounts| {
            accounts.iter().any(|acc| {
                let provider = acc
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                !provider.is_empty()
                    && !provider.eq_ignore_ascii_case("proxy.ing")
                    && !provider.eq_ignore_ascii_case("proxying")
            })
        })
}

async fn compose_with_host(
    args: Value,
    pool: Option<Arc<dyn MailHost>>,
    is_draft: bool,
) -> ToolCallResult {
    let local_email = resolve_proxy_ing_account(&pool);
    if targets_only_proxy_ing(&args, &local_email) {
        return compose_proxy_ing_mail(args, pool, &local_email, is_draft).await;
    }

    let no_explicit_selector = !has_explicit_mail_selector(&args);
    if no_explicit_selector
        && pool.is_some()
        && (all_recipients_are_proxy_ing(&args)
            || !has_connected_external_writable_mail_account().await)
    {
        return compose_proxy_ing_mail(args, pool, &local_email, is_draft).await;
    }

    let op = if is_draft {
        "mail.create_draft"
    } else {
        "mail.send"
    };
    match crate::bridge::call_swift_async(op, &args).await {
        Ok(value) => ToolCallResult::structured(value),
        Err(err) => {
            if no_explicit_selector && pool.is_some() {
                compose_proxy_ing_mail(args, pool, &local_email, is_draft).await
            } else {
                ToolCallResult::error(err.to_string())
            }
        }
    }
}

pub async fn handle_reply(args: Value) -> ToolCallResult {
    handle_reply_with_host(args, None).await
}

pub async fn handle_reply_with_host(
    args: Value,
    pool: Option<Arc<dyn MailHost>>,
) -> ToolCallResult {
    let local_email = resolve_proxy_ing_account(&pool);
    let Some(id) = args
        .get("id")
        .or_else(|| args.get("thread_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return ToolCallResult::error("Missing required 'id' parameter".to_string());
    };

    if targets_only_proxy_ing(&args, &local_email) {
        return reply_proxy_ing_mail(&id, args, pool, &local_email).await;
    }

    if matches_proxy_ing_filter(&args, &local_email)
        && get_proxy_ing_message_payload(&pool, &id, &local_email).is_some()
    {
        return reply_proxy_ing_mail(&id, args, pool, &local_email).await;
    }

    match format_external_reply_request(&id, &args).await {
        Ok(send_args) => match crate::bridge::call_swift_async("mail.send", &send_args).await {
            Ok(value) => ToolCallResult::structured(value),
            Err(err) => ToolCallResult::error(err.to_string()),
        },
        Err(err) => ToolCallResult::error(err),
    }
}
