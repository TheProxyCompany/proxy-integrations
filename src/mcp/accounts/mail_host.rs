use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
pub const DEFAULT_PROXY_ING_EMAIL: &str = "proxy@proxy.ing";

pub fn is_claimed_proxy_ing_email(address: &str) -> bool {
    let lower = address.trim().to_ascii_lowercase();
    let Some(username) = lower
        .strip_suffix("@proxy.ing")
        .or_else(|| lower.strip_suffix(".proxy.ing"))
    else {
        return false;
    };
    let username = username.trim();
    !username.is_empty() && !matches!(username, "proxy" | "you")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProxyIngMailMessage {
    pub id: String,
    pub thread_id: String,
    pub mailbox: String,
    pub direction: String,
    pub address: String,
    pub from_address: String,
    pub from_name: Option<String>,
    pub to_addresses: Vec<String>,
    pub cc_addresses: Vec<String>,
    pub subject: String,
    pub snippet: String,
    pub body_text: String,
    pub body_html: Option<String>,
    pub unread: bool,
    pub starred: bool,
    #[serde(default)]
    pub spf_verified: bool,
    #[serde(default)]
    pub dkim_verified: bool,
    #[serde(default)]
    pub internet_message_id: Option<String>,
    #[serde(default)]
    pub provider_message_id: Option<String>,
    #[serde(default)]
    pub authentication_results: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl ProxyIngMailMessage {
    pub fn make_snippet(body_text: &str) -> String {
        let collapsed = body_text.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut snippet: String = collapsed.chars().take(160).collect();
        if collapsed.chars().count() > 160 {
            snippet.push('…');
        }
        snippet
    }
}

pub fn strip_reply_prefixes(subject: &str) -> &str {
    let mut current = subject.trim();
    loop {
        let lower = current.to_ascii_lowercase();
        if lower.starts_with("re:") {
            current = current[3..].trim();
        } else {
            break;
        }
    }
    current
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProxyIngDispatchOutcome {
    pub message: ProxyIngMailMessage,
    pub sent_copy_recorded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sent_copy_error: Option<String>,
}

pub struct OutboundMailRequest {
    pub to_addresses: Vec<String>,
    pub cc_addresses: Vec<String>,
    pub from_name: Option<String>,
    pub subject: String,
    pub body_text: String,
    pub body_html: Option<String>,
    pub reply_to_id: Option<String>,
    pub thread_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    pub is_draft: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "intent", rename_all = "snake_case")]
pub enum ComposeIntent {
    NewThread,
    Reply {
        reply_to_id: String,
        reply_all: bool,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StagedOutboundMailMove {
    pub provider: String,
    pub account: String,
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
    pub content_type: String,
    #[serde(flatten)]
    pub compose: ComposeIntent,
    pub thread_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    pub mailbox: Option<String>,
    pub parent_excerpt: Option<String>,
}

pub fn staged_mail_sha256(mail: &StagedOutboundMailMove) -> Result<String, String> {
    let encoded = serde_json::to_vec(mail).map_err(|error| error.to_string())?;
    Ok(hex::encode(Sha256::digest(encoded)))
}

#[derive(Clone, Copy)]
pub enum MailDispatchMode<'a> {
    Draft,
    ApprovedMove {
        move_id: &'a str,
        payload_sha256: &'a str,
    },
    DirectAutonomy,
}

#[async_trait::async_trait]
pub trait MailHost: Send + Sync {
    async fn stage_outbound_mail_move(
        self: Arc<Self>,
        request: StagedOutboundMailMove,
        caller: proxy_node_server::mcp_protocol::ToolCaller,
        agent: Option<String>,
        seat: Option<String>,
    ) -> Result<serde_json::Value, String>;
    fn verify_approved_mail_delivery(
        &self,
        move_id: &str,
        payload_sha256: &str,
    ) -> Result<(), String>;
    fn mailbox(&self) -> Result<Box<dyn Mailbox>, String>;
    async fn dispatch(
        self: Arc<Self>,
        request: OutboundMailRequest,
        mode: MailDispatchMode<'_>,
    ) -> Result<ProxyIngDispatchOutcome, String>;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrackedProxyMailDraft {
    pub provider: String,
    pub account: String,
    pub draft_id: String,
    pub thread_id: Option<String>,
    pub reply_to_id: Option<String>,
    pub recipients_normalized: String,
    pub subject: String,
}

pub fn normalize_recipients_key(to: &[String], cc: &[String]) -> String {
    let mut normalized: Vec<String> = to
        .iter()
        .chain(cc.iter())
        .map(|addr| addr.trim().to_ascii_lowercase())
        .filter(|addr| !addr.is_empty())
        .collect();
    normalized.sort();
    normalized.dedup();
    normalized.join(",")
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct MailTimestamp {
    epoch_secs: i64,
    frac_digits: String,
}

impl MailTimestamp {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if let Some(ts) = Self::parse_rfc3339(trimmed) {
            return Some(ts);
        }
        if trimmed.len() == 10 && trimmed.is_ascii() {
            let bytes = trimmed.as_bytes();
            if bytes[4] == b'-'
                && bytes[7] == b'-'
                && [0, 1, 2, 3, 5, 6, 8, 9]
                    .into_iter()
                    .all(|i| bytes[i].is_ascii_digit())
            {
                if let Ok(date) = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
                    return date.and_hms_opt(0, 0, 0).map(|naive| Self {
                        epoch_secs: naive.and_utc().timestamp(),
                        frac_digits: String::new(),
                    });
                }
            }
        }
        None
    }

    pub fn matches_bounds(&self, since: Option<&Self>, until: Option<&Self>) -> bool {
        if let Some(s) = since {
            if self < s {
                return false;
            }
        }
        if let Some(u) = until {
            if self >= u {
                return false;
            }
        }
        true
    }

    fn parse_rfc3339(trimmed: &str) -> Option<Self> {
        if !trimmed.is_ascii() {
            return None;
        }
        let dt = chrono::DateTime::parse_from_rfc3339(trimmed).ok()?;
        if dt.timestamp_subsec_nanos() >= 1_000_000_000 {
            return None;
        }
        let bytes = trimmed.as_bytes();
        let frac_digits = if bytes.get(19) == Some(&b'.') {
            let after_dot = &trimmed[20..];
            let frac_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
            if frac_len == 0 {
                return None;
            }
            after_dot[..frac_len].trim_end_matches('0').to_string()
        } else {
            String::new()
        };
        Some(Self {
            epoch_secs: dt.timestamp(),
            frac_digits,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProxyIngMailSearchQuery<'a> {
    pub mailbox: Option<&'a str>,
    pub query: Option<&'a str>,
    pub unread_only: bool,
    pub subject: Option<&'a str>,
    pub sender: Option<&'a str>,
    pub since: Option<MailTimestamp>,
    pub until: Option<MailTimestamp>,
    pub limit: usize,
}

pub trait Mailbox {
    fn ensure_welcome_proxy_ing_mail(&self) -> Result<(), String>;
    fn unread_proxy_ing_mail_count(&self, mailbox: Option<&str>) -> Result<usize, String>;
    fn mailbox_proxy_ing_mail_count(&self, mailbox: &str) -> Result<usize, String>;
    fn list_proxy_ing_mail_messages(
        &self,
        mailbox: Option<&str>,
        query: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ProxyIngMailMessage>, String>;
    fn search_proxy_ing_mail_messages(
        &self,
        filter: &ProxyIngMailSearchQuery<'_>,
    ) -> Result<Vec<ProxyIngMailMessage>, String> {
        let mut messages =
            self.list_proxy_ing_mail_messages(filter.mailbox, filter.query, filter.limit)?;
        let subject_lower = filter
            .subject
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let sender_lower = filter
            .sender
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        messages.retain(|m| {
            if filter.unread_only && !m.unread {
                return false;
            }
            if let Some(sub) = subject_lower.as_deref() {
                if !m.subject.to_ascii_lowercase().contains(sub) {
                    return false;
                }
            }
            if let Some(snd) = sender_lower.as_deref() {
                let matches_sender = m.from_address.to_ascii_lowercase().contains(snd)
                    || m.from_name
                        .as_deref()
                        .is_some_and(|n| n.to_ascii_lowercase().contains(snd));
                if !matches_sender {
                    return false;
                }
            }
            if filter.since.is_some() || filter.until.is_some() {
                let Some(ts) = MailTimestamp::parse(&m.created_at) else {
                    return false;
                };
                if !ts.matches_bounds(filter.since.as_ref(), filter.until.as_ref()) {
                    return false;
                }
            }
            true
        });
        messages.truncate(filter.limit);
        Ok(messages)
    }
    fn get_proxy_ing_mail_message(&self, id: &str) -> Result<Option<ProxyIngMailMessage>, String>;
    fn list_proxy_ing_mail_thread_messages(
        &self,
        thread_id: &str,
    ) -> Result<Vec<ProxyIngMailMessage>, String>;
    fn mark_proxy_ing_mail_read(
        &self,
        id: &str,
        unread: bool,
    ) -> Result<Option<ProxyIngMailMessage>, String>;
    fn resolve_local_proxy_ing_email_address(&self) -> String;
    fn update_proxy_ing_mail_draft(
        &self,
        id: &str,
        to_addresses: &[String],
        cc_addresses: &[String],
        subject: &str,
        body_text: &str,
        body_html: Option<&str>,
    ) -> Result<Option<ProxyIngMailMessage>, String>;
    fn delete_proxy_ing_mail_draft(&self, id: &str) -> Result<bool, String>;
    fn record_tracked_proxy_draft(&self, draft: &TrackedProxyMailDraft) -> Result<(), String>;
    fn find_tracked_proxy_drafts(
        &self,
        provider: &str,
        account: &str,
        thread_id: Option<&str>,
        reply_to_id: Option<&str>,
        recipients_normalized: &str,
    ) -> Result<Vec<TrackedProxyMailDraft>, String>;
    fn find_tracked_proxy_draft_by_id(
        &self,
        draft_id: &str,
    ) -> Result<Option<TrackedProxyMailDraft>, String>;
    fn remove_tracked_proxy_draft(
        &self,
        provider: &str,
        account: &str,
        draft_id: &str,
    ) -> Result<(), String>;
}
