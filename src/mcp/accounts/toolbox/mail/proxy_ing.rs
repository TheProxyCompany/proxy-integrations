//! Native `<username>@proxy.ing` mailbox handlers for the `/mcp/mail` tool surface.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

#[allow(unused_imports)]
use crate::ToolCallResultExt as _;

use crate::mcp::accounts::mail_host::{
    is_claimed_proxy_ing_email, strip_reply_prefixes, MailHost, OutboundMailRequest,
    ProxyIngMailMessage, DEFAULT_PROXY_ING_EMAIL,
};
use proxy_node_server::mcp_protocol::ToolCallResult;

pub fn resolve_proxy_ing_account(pool: &Option<Arc<dyn MailHost>>) -> String {
    if let Some(pool) = pool {
        if let Ok(db) = pool.mailbox() {
            let _ = db.ensure_welcome_proxy_ing_mail();
            return db.resolve_local_proxy_ing_email_address();
        }
    }
    DEFAULT_PROXY_ING_EMAIL.to_string()
}

pub(super) fn proxy_ing_account_descriptor(
    pool: &Option<Arc<dyn MailHost>>,
    local_email: &str,
) -> Value {
    let unread_count = pool
        .as_ref()
        .and_then(|p| p.mailbox().ok())
        .and_then(|db| db.unread_proxy_ing_mail_count(Some("Inbox")).ok())
        .unwrap_or(0);
    let username = local_email
        .strip_suffix("@proxy.ing")
        .unwrap_or(local_email);
    let claimed = is_claimed_proxy_ing_email(local_email);
    json!({
        "id": local_email,
        "provider": "proxy.ing",
        "provider_account_id": username,
        "account": local_email,
        "email": local_email,
        "username": username,
        "claimed": claimed,
        "operation_selector": local_email,
        "display_name": format!("{local_email} (proxy.ing)"),
        "status": "connected",
        "built_in": true,
        "writable": true,
        "capabilities": ["read", "search", "draft", "send", "reply"],
        "unread_count": unread_count,
    })
}

fn explicit_account_selector(args: &Value) -> Option<&str> {
    ["account", "from", "from_address"]
        .into_iter()
        .find_map(|key| {
            args.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
}

pub(super) fn has_explicit_mail_selector(args: &Value) -> bool {
    args.get("provider")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        || explicit_account_selector(args).is_some()
}

pub(super) fn all_recipients_are_proxy_ing(args: &Value) -> bool {
    let to_addresses = parse_string_or_array(args.get("to"));
    !to_addresses.is_empty()
        && to_addresses
            .iter()
            .all(|addr| extract_email_address(addr).ends_with("@proxy.ing"))
}

fn extract_email_address(raw: &str) -> String {
    let trimmed = raw.trim();
    if let (Some(start), Some(end)) = (trimmed.rfind('<'), trimmed.rfind('>')) {
        if start < end {
            return trimmed[start + 1..end].trim().to_ascii_lowercase();
        }
    }
    trimmed.to_ascii_lowercase()
}

pub(super) fn matches_proxy_ing_filter(args: &Value, local_email: &str) -> bool {
    if let Some(provider) = args.get("provider").and_then(Value::as_str) {
        let lower = provider.trim().to_ascii_lowercase();
        if !lower.is_empty() && lower != "proxy.ing" && lower != "proxying" {
            return false;
        }
    }
    if let Some(selector) = explicit_account_selector(args) {
        let lower = extract_email_address(selector);
        if !lower.is_empty() && !selector_matches_proxy_ing(&lower, local_email) {
            return false;
        }
    }
    true
}

pub(super) fn targets_only_proxy_ing(args: &Value, local_email: &str) -> bool {
    if !crate::bridge::swift_bridge_registered() {
        return matches_proxy_ing_filter(args, local_email);
    }
    if let Some(provider) = args.get("provider").and_then(Value::as_str) {
        let lower = provider.trim().to_ascii_lowercase();
        if lower == "proxy.ing" || lower == "proxying" {
            return true;
        }
    }
    if let Some(selector) = explicit_account_selector(args) {
        let lower = extract_email_address(selector);
        if selector_matches_proxy_ing(&lower, local_email) {
            return true;
        }
    }
    false
}

fn selector_matches_proxy_ing(lower_selector: &str, local_email: &str) -> bool {
    let lower_email = local_email.to_ascii_lowercase();
    let username = lower_email
        .strip_suffix("@proxy.ing")
        .unwrap_or(lower_email.as_str());
    lower_selector == "proxy.ing"
        || lower_selector == "proxying"
        || lower_selector == lower_email
        || lower_selector == username
        || lower_selector == format!("{username}.proxy.ing")
        || lower_selector.ends_with("@proxy.ing")
}

pub(super) fn build_proxy_ing_folders(
    pool: &Option<Arc<dyn MailHost>>,
    local_email: &str,
) -> Vec<Value> {
    let db = pool.as_ref().and_then(|p| p.mailbox().ok());
    let unread_inbox = db
        .as_ref()
        .and_then(|d| d.unread_proxy_ing_mail_count(Some("Inbox")).ok())
        .unwrap_or(0);
    let count_for = |mailbox: &str| -> usize {
        db.as_ref()
            .and_then(|d| d.mailbox_proxy_ing_mail_count(mailbox).ok())
            .unwrap_or(0)
    };
    vec![
        json!({
            "id": "Inbox",
            "name": "Inbox",
            "provider": "proxy.ing",
            "account": local_email,
            "unread_count": unread_inbox,
            "total_count": count_for("Inbox"),
        }),
        json!({
            "id": "Sent",
            "name": "Sent",
            "provider": "proxy.ing",
            "account": local_email,
            "unread_count": 0,
            "total_count": count_for("Sent"),
        }),
        json!({
            "id": "Drafts",
            "name": "Drafts",
            "provider": "proxy.ing",
            "account": local_email,
            "unread_count": 0,
            "total_count": count_for("Drafts"),
        }),
        json!({
            "id": "Archive",
            "name": "Archive",
            "provider": "proxy.ing",
            "account": local_email,
            "unread_count": 0,
            "total_count": count_for("Archive"),
        }),
    ]
}

pub(super) fn search_proxy_ing_messages(
    pool: &Option<Arc<dyn MailHost>>,
    args: &Value,
    local_email: &str,
) -> (Vec<Value>, usize) {
    let Some(pool) = pool.as_ref() else {
        return (Vec::new(), 0);
    };
    let Ok(db) = pool.mailbox() else {
        return (Vec::new(), 0);
    };
    let _ = db.ensure_welcome_proxy_ing_mail();
    let unread_count = db.unread_proxy_ing_mail_count(Some("Inbox")).unwrap_or(0);

    let raw_folder = args
        .get("folder")
        .or_else(|| args.get("mailbox"))
        .and_then(Value::as_str)
        .map(|f| f.trim().trim_start_matches("proxy.ing:").trim());
    let unread_from_folder = raw_folder.is_some_and(|f| f.eq_ignore_ascii_case("unread"));
    let mailbox_filter = match raw_folder {
        Some(f) if f.eq_ignore_ascii_case("unread") => Some("Inbox"),
        Some(f) if f.eq_ignore_ascii_case("archived") => Some("Archive"),
        other => other,
    };
    let query = args.get("query").and_then(Value::as_str);
    let subject_filter = args
        .get("subject")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let sender_filter = args
        .get("sender")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let unread_only = args
        .get("unread_only")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || unread_from_folder;
    let since_ts = args
        .get("since")
        .and_then(Value::as_str)
        .and_then(parse_iso_timestamp);
    let until_ts = args
        .get("until")
        .and_then(Value::as_str)
        .and_then(parse_iso_timestamp);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .clamp(1, 100) as usize;

    let messages = db
        .list_proxy_ing_mail_messages(mailbox_filter, query, limit.saturating_mul(2).min(200))
        .unwrap_or_default()
        .into_iter()
        .filter(|m| !unread_only || m.unread)
        .filter(|m| {
            subject_filter
                .as_ref()
                .is_none_or(|sub| m.subject.to_ascii_lowercase().contains(sub))
        })
        .filter(|m| {
            sender_filter.as_ref().is_none_or(|snd| {
                m.from_address.to_ascii_lowercase().contains(snd)
                    || m.from_name
                        .as_deref()
                        .is_some_and(|n| n.to_ascii_lowercase().contains(snd))
            })
        })
        .filter(|m| matches_time_bounds(&m.created_at, since_ts, until_ts))
        .take(limit)
        .map(|m| serialize_mcp_mail_message(&m, local_email))
        .collect();
    (messages, unread_count)
}

pub(super) fn get_proxy_ing_message_payload(
    pool: &Option<Arc<dyn MailHost>>,
    id: &str,
    local_email: &str,
) -> Option<Value> {
    let db = pool.as_ref()?.mailbox().ok()?;
    let _ = db.ensure_welcome_proxy_ing_mail();
    let msg = db.get_proxy_ing_mail_message(id).ok()??;
    let thread_messages: Vec<Value> = db
        .list_proxy_ing_mail_thread_messages(&msg.thread_id)
        .unwrap_or_else(|_| vec![msg.clone()])
        .iter()
        .map(|item| serialize_mcp_mail_message(item, local_email))
        .collect();
    let serialized = serialize_mcp_mail_message(&msg, local_email);
    Some(json!({
        "ok": true,
        "provider": "proxy.ing",
        "account": local_email,
        "thread_id": msg.thread_id,
        "message_count": thread_messages.len(),
        "message": serialized,
        "messages": thread_messages,
    }))
}

pub(super) async fn compose_proxy_ing_mail(
    args: Value,
    pool: Option<Arc<dyn MailHost>>,
    local_email: &str,
    is_draft: bool,
) -> ToolCallResult {
    let Some(pool) = pool else {
        return ToolCallResult::error("proxy.ing mail database pool is unavailable".to_string());
    };
    let to_addresses = parse_string_or_array(args.get("to"));
    if !is_draft && to_addresses.is_empty() {
        return ToolCallResult::error("Missing required 'to' recipient(s)".to_string());
    }
    let cc_addresses = merge_address_lists(
        parse_string_or_array(args.get("cc")),
        parse_string_or_array(args.get("bcc")),
    );
    let subject = args
        .get("subject")
        .and_then(Value::as_str)
        .unwrap_or("(no subject)")
        .to_string();
    let body = args
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let is_html = args
        .get("content_type")
        .and_then(Value::as_str)
        .is_some_and(|ct| ct.eq_ignore_ascii_case("text/html"));
    let body_html = if is_html { Some(body.clone()) } else { None };
    let thread_id = args
        .get("thread_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let in_reply_to = args
        .get("in_reply_to")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    match pool
        .dispatch(OutboundMailRequest {
            to_addresses,
            cc_addresses,
            from_name: None,
            subject,
            body_text: body,
            body_html,
            thread_id,
            in_reply_to,
            is_draft,
        })
        .await
    {
        Ok(saved) => ToolCallResult::structured(json!({
            "ok": true,
            "provider": "proxy.ing",
            "account": local_email,
            "status": if is_draft { "draft" } else { "sent" },
            "thread_id": saved.thread_id,
            "message": serialize_mcp_mail_message(&saved, local_email),
        })),
        Err(err) => ToolCallResult::error(err.to_string()),
    }
}

pub(super) async fn reply_proxy_ing_mail(
    id: &str,
    args: Value,
    pool: Option<Arc<dyn MailHost>>,
    local_email: &str,
) -> ToolCallResult {
    let Some(pool) = pool else {
        return ToolCallResult::error("proxy.ing mail database pool is unavailable".to_string());
    };
    let original = {
        let db = match pool.mailbox() {
            Ok(db) => db,
            Err(err) => return ToolCallResult::error(err.to_string()),
        };
        match db.get_proxy_ing_mail_message(id) {
            Ok(Some(msg)) => msg,
            Ok(None) => {
                return ToolCallResult::error(format!(
                    "Message or thread '{id}' not found in {local_email} mailbox"
                ))
            }
            Err(err) => return ToolCallResult::error(err.to_string()),
        }
    };

    let body = args
        .get("body")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let Some(body_text) = body else {
        return ToolCallResult::error("Missing or empty 'body' for mail_reply".to_string());
    };

    let reply_all = args
        .get("reply_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let to_addresses = if original.direction.eq_ignore_ascii_case("outbound")
        && !original.to_addresses.is_empty()
    {
        original.to_addresses.clone()
    } else {
        vec![original.from_address.clone()]
    };

    let mut cc_addresses = merge_address_lists(
        parse_string_or_array(args.get("cc")),
        parse_string_or_array(args.get("bcc")),
    );
    if reply_all {
        for candidate in original
            .to_addresses
            .iter()
            .chain(original.cc_addresses.iter())
        {
            let clean = candidate.trim();
            if clean.is_empty()
                || clean.eq_ignore_ascii_case(local_email)
                || to_addresses.iter().any(|t| t.eq_ignore_ascii_case(clean))
                || cc_addresses.iter().any(|c| c.eq_ignore_ascii_case(clean))
            {
                continue;
            }
            cc_addresses.push(clean.to_string());
        }
    }

    let subject = args
        .get("subject")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format_reply_subject(&original.subject));
    let is_html = args
        .get("content_type")
        .and_then(Value::as_str)
        .is_some_and(|ct| ct.eq_ignore_ascii_case("text/html"));
    let body_html = if is_html {
        Some(body_text.clone())
    } else {
        None
    };
    let in_reply_to = original
        .provider_message_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| Some(original.id.clone()));

    let pool_for_read = pool.clone();
    let orig_id = original.id.clone();
    match pool
        .dispatch(OutboundMailRequest {
            to_addresses,
            cc_addresses,
            from_name: None,
            subject,
            body_text,
            body_html,
            thread_id: Some(original.thread_id.clone()),
            in_reply_to: in_reply_to.clone(),
            is_draft: false,
        })
        .await
    {
        Ok(saved) => {
            if original.unread {
                if let Ok(db) = pool_for_read.mailbox() {
                    let _ = db.mark_proxy_ing_mail_read(&orig_id, false);
                }
            }
            ToolCallResult::structured(json!({
                "ok": true,
                "provider": "proxy.ing",
                "account": local_email,
                "status": "sent",
                "thread_id": saved.thread_id,
                "in_reply_to": in_reply_to,
                "message": serialize_mcp_mail_message(&saved, local_email),
            }))
        }
        Err(err) => ToolCallResult::error(err.to_string()),
    }
}

pub(super) async fn format_external_reply_request(id: &str, args: &Value) -> Result<Value, String> {
    let mut get_args = json!({ "id": id });
    if let Some(provider) = args.get("provider") {
        get_args["provider"] = provider.clone();
    }
    if let Some(account) = args.get("account") {
        get_args["account"] = account.clone();
    }
    let fetched = crate::bridge::call_swift_async("mail.get_message", &get_args)
        .await
        .map_err(|e| e.to_string())?;
    let first_result = fetched
        .get("results")
        .and_then(Value::as_array)
        .and_then(|r| r.first())
        .and_then(|entry| entry.get("result"))
        .unwrap_or(&fetched);
    let msg_obj = first_result
        .get("message")
        .or_else(|| {
            first_result
                .get("messages")
                .and_then(Value::as_array)
                .and_then(|m| m.last())
        })
        .unwrap_or(first_result);

    let from_addr = msg_obj
        .get("from")
        .or_else(|| msg_obj.get("from_address"))
        .or_else(|| msg_obj.get("sender"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Could not resolve reply recipient for message '{id}'"))?;
    let orig_subject = msg_obj
        .get("subject")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let subject = args
        .get("subject")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format_reply_subject(orig_subject));

    let mut send_args = json!({
        "to": from_addr,
        "subject": subject,
        "body": args.get("body").and_then(Value::as_str).unwrap_or_default(),
        "content_type": args.get("content_type").and_then(Value::as_str).unwrap_or("text/plain"),
    });
    if let Some(tid) = msg_obj
        .get("thread_id")
        .or_else(|| first_result.get("thread_id"))
        .and_then(Value::as_str)
    {
        send_args["thread_id"] = json!(tid);
    }
    if let Some(mid) = msg_obj.get("message_id").and_then(Value::as_str) {
        send_args["in_reply_to"] = json!(mid);
    }
    if let Some(cc) = args.get("cc") {
        send_args["cc"] = cc.clone();
    }
    if let Some(bcc) = args.get("bcc") {
        send_args["bcc"] = bcc.clone();
    }
    if let Some(provider) = args.get("provider") {
        send_args["provider"] = provider.clone();
    }
    if let Some(account) = args.get("account") {
        send_args["account"] = account.clone();
    }
    Ok(send_args)
}

fn format_reply_subject(original: &str) -> String {
    let base = strip_reply_prefixes(original);
    if base.is_empty() {
        "Re: (no subject)".to_string()
    } else {
        format!("Re: {base}")
    }
}

fn serialize_mcp_mail_message(msg: &ProxyIngMailMessage, local_email: &str) -> Value {
    let mut val = serde_json::to_value(msg).unwrap_or_else(|_| json!({}));
    if let Some(obj) = val.as_object_mut() {
        let primary_to = msg
            .to_addresses
            .first()
            .cloned()
            .unwrap_or_else(|| msg.address.clone());
        obj.insert("provider".to_string(), json!("proxy.ing"));
        obj.insert("account".to_string(), json!(local_email));
        obj.insert("to_address".to_string(), json!(primary_to));
        obj.insert(
            "folder".to_string(),
            json!(msg.mailbox.to_ascii_lowercase()),
        );
        obj.insert("is_unread".to_string(), json!(msg.unread));
    }
    val
}

fn parse_string_or_array(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(s)) => s
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn merge_address_lists(mut primary: Vec<String>, extra: Vec<String>) -> Vec<String> {
    for addr in extra {
        if !primary
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&addr))
        {
            primary.push(addr);
        }
    }
    primary
}

fn parse_iso_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn matches_time_bounds(
    created_at: &str,
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
) -> bool {
    if since.is_none() && until.is_none() {
        return true;
    }
    let Some(ts) = parse_iso_timestamp(created_at) else {
        return true;
    };
    if let Some(s) = since {
        if ts < s {
            return false;
        }
    }
    if let Some(u) = until {
        if ts > u {
            return false;
        }
    }
    true
}
