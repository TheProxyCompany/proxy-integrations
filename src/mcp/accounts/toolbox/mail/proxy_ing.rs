//! Native `<username>@proxy.ing` mailbox handlers for the `/mcp/mail` tool surface.

use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{json, Value};

use crate::mcp::accounts::mail_host::{
    is_claimed_proxy_ing_email, MailHost, ProxyIngMailMessage, DEFAULT_PROXY_ING_EMAIL,
};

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

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct SearchDateBounds {
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
}

pub(super) fn parse_search_date_bounds(args: &Value) -> Result<SearchDateBounds, String> {
    let since = parse_optional_date_arg(args, "since")?;
    let until = parse_optional_date_arg(args, "until")?;
    if let (Some(s), Some(u)) = (since, until) {
        if s >= u {
            return Err("Invalid parameter: 'since' must be before 'until'".to_string());
        }
    }
    Ok(SearchDateBounds { since, until })
}

fn parse_optional_date_arg(args: &Value, key: &str) -> Result<Option<DateTime<Utc>>, String> {
    let Some(raw_val) = args.get(key) else {
        return Ok(None);
    };
    if raw_val.is_null() {
        return Ok(None);
    }
    let Some(raw) = raw_val.as_str() else {
        return Err(format!(
            "Invalid parameter: '{key}' must be an ISO-8601 timestamp or YYYY-MM-DD date"
        ));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    parse_iso_timestamp(trimmed).map(Some).ok_or_else(|| {
        format!("Invalid parameter: '{key}' must be an ISO-8601 timestamp or YYYY-MM-DD date")
    })
}

pub(super) fn search_proxy_ing_messages(
    pool: &Option<Arc<dyn MailHost>>,
    args: &Value,
    local_email: &str,
    date_bounds: SearchDateBounds,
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
    let since_ts = date_bounds.since;
    let until_ts = date_bounds.until;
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

fn parse_iso_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    if trimmed.len() == 10 && trimmed.is_ascii() {
        let bytes = trimmed.as_bytes();
        if bytes[4] == b'-' && bytes[7] == b'-' {
            if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
                return date
                    .and_hms_opt(0, 0, 0)
                    .map(|naive| naive.and_utc());
            }
        }
    }
    None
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
        return false;
    };
    if let Some(s) = since {
        if ts < s {
            return false;
        }
    }
    if let Some(u) = until {
        if ts >= u {
            return false;
        }
    }
    true
}
