//! One timeline across every personal context source.
//!
//! Calls, texts, emails and party messages arrive from four different places
//! and in four different shapes. This module fuses them into a single
//! newest-first sequence so a relationship or project timeline can show a phone
//! call next to the text that followed it and the email that booked it.
//!
//! Which sources are in play is data, not code: [`ContextSource::ALL`] is the
//! surface list, and an assembler carries whatever adapters the host registered.
//! A source that fails reports its own error in [`TimelineReport::sources`], so
//! a denied read never looks like a quiet day.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::call_history::{
    format_timestamp, CallHistoryError, CallHistoryStore, CallQuery, CallRecord,
};
use crate::messages::MessageRecord;
use crate::mcp::accounts::mail_host::ProxyIngMailMessage;

pub const DEFAULT_LIMIT: usize = 50;
pub const MAX_LIMIT: usize = 200;
const DETAIL_CHARS: usize = 160;

/// A place personal context comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextSource {
    Calls,
    Messages,
    Mail,
    Party,
}

impl ContextSource {
    /// Every source the fused timeline knows how to place. Adding a source
    /// means adding it here and supplying its adapter.
    pub const ALL: [ContextSource; 4] = [
        ContextSource::Calls,
        ContextSource::Messages,
        ContextSource::Mail,
        ContextSource::Party,
    ];

    /// Sources every standard assembler includes.
    pub const DEFAULT_ENABLED: [ContextSource; 4] = Self::ALL;

    pub fn as_str(self) -> &'static str {
        match self {
            ContextSource::Calls => "calls",
            ContextSource::Messages => "messages",
            ContextSource::Mail => "mail",
            ContextSource::Party => "party",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ContextSource::Calls => "call",
            ContextSource::Messages => "text",
            ContextSource::Mail => "email",
            ContextSource::Party => "party message",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "calls" | "call" => Some(ContextSource::Calls),
            "messages" | "message" | "texts" | "text" => Some(ContextSource::Messages),
            "mail" | "email" | "emails" => Some(ContextSource::Mail),
            "party" | "parties" => Some(ContextSource::Party),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineItem {
    pub at_rfc3339: String,
    #[serde(skip)]
    pub at: Option<DateTime<Utc>>,
    pub source: ContextSource,
    /// Stable identity of the underlying record, so a host can link back to it.
    pub id: String,
    pub title: String,
    pub detail: Option<String>,
    /// The phone number or address the item belongs to, when there is one.
    pub contact: Option<String>,
}

impl TimelineItem {
    pub fn new(
        source: ContextSource,
        id: impl Into<String>,
        at: DateTime<Utc>,
        title: impl Into<String>,
        detail: Option<String>,
        contact: Option<String>,
    ) -> Self {
        Self {
            at_rfc3339: format_timestamp(at),
            at: Some(at),
            source,
            id: id.into(),
            title: title.into(),
            detail,
            contact,
        }
    }

    fn sort_key(&self) -> (i64, i64) {
        match self.at {
            Some(at) => (at.timestamp_millis(), at.timestamp_subsec_nanos() as i64),
            None => (i64::MIN, 0),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineRequest {
    /// Phone number or email address to scope the timeline to, when known.
    pub contact: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub limit: usize,
    /// Sources to include. Empty means every registered source.
    pub sources: Vec<ContextSource>,
}

impl Default for TimelineRequest {
    fn default() -> Self {
        Self {
            contact: None,
            since: None,
            until: None,
            limit: DEFAULT_LIMIT,
            sources: Vec::new(),
        }
    }
}

impl TimelineRequest {
    pub fn wants(&self, source: ContextSource) -> bool {
        self.sources.is_empty() || self.sources.contains(&source)
    }

    fn within_window(&self, at: DateTime<Utc>) -> bool {
        self.since.is_none_or(|since| at >= since) && self.until.is_none_or(|until| at < until)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceStatus {
    pub source: ContextSource,
    pub returned: usize,
    /// Set when the source contributed nothing; says why.
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineReport {
    pub count: usize,
    pub limit: usize,
    pub sources: Vec<SourceStatus>,
    pub items: Vec<TimelineItem>,
}

/// One source's adapter. Adapters receive already-normalized records from their
/// own connector, so fusion never re-reads a store the connector already owns.
pub trait TimelineSource {
    fn source(&self) -> ContextSource;
    fn collect(&self, request: &TimelineRequest) -> Result<Vec<TimelineItem>, String>;
}

#[derive(Default)]
pub struct TimelineAssembler {
    sources: Vec<Box<dyn TimelineSource>>,
}

impl TimelineAssembler {
    pub fn new(sources: Vec<Box<dyn TimelineSource>>) -> Self {
        Self { sources }
    }

    /// The standard fuse: every enabled source that has an adapter present.
    pub fn standard(
        enabled: &[ContextSource],
        sources: Vec<Box<dyn TimelineSource>>,
    ) -> Self {
        let mut assembler = Self::new(sources);
        assembler.sources.retain(|source| enabled.contains(&source.source()));
        assembler.sources.sort_by_key(|source| {
            ContextSource::ALL
                .iter()
                .position(|candidate| *candidate == source.source())
                .unwrap_or(usize::MAX)
        });
        assembler
    }

    pub fn registered(&self) -> Vec<ContextSource> {
        self.sources.iter().map(|source| source.source()).collect()
    }

    pub fn assemble(&self, request: &TimelineRequest) -> TimelineReport {
        let limit = request.limit.clamp(1, MAX_LIMIT);
        let mut items = Vec::new();
        let mut statuses = Vec::new();
        for source in &self.sources {
            if !request.wants(source.source()) {
                continue;
            }
            match source.collect(request) {
                Ok(mut collected) => {
                    statuses.push(SourceStatus {
                        source: source.source(),
                        returned: collected.len(),
                        error: None,
                    });
                    items.append(&mut collected);
                }
                // A source that cannot answer is visible, not silent.
                Err(error) => statuses.push(SourceStatus {
                    source: source.source(),
                    returned: 0,
                    error: Some(error),
                }),
            }
        }
        items.retain(|item| item.at.is_some_and(|at| request.within_window(at)));
        items.sort_by(|left, right| {
            right
                .sort_key()
                .cmp(&left.sort_key())
                .then_with(|| left.id.cmp(&right.id))
        });
        items.truncate(limit);
        TimelineReport {
            count: items.len(),
            limit,
            sources: statuses,
            items,
        }
    }
}

/// Calls from the Continuity store.
pub struct CallTimelineSource {
    store: CallHistoryStore,
}

impl CallTimelineSource {
    pub fn new(store: CallHistoryStore) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &CallHistoryStore {
        &self.store
    }
}

impl TimelineSource for CallTimelineSource {
    fn source(&self) -> ContextSource {
        ContextSource::Calls
    }

    fn collect(&self, request: &TimelineRequest) -> Result<Vec<TimelineItem>, String> {
        let calls = self
            .store
            .calls(CallQuery {
                since: request.since,
                until: request.until,
                handle: request.contact.clone(),
                limit: request.limit,
                ..CallQuery::default()
            })
            .map_err(permission_aware_error)?;
        Ok(calls.iter().filter_map(call_item).collect())
    }
}

fn permission_aware_error(error: CallHistoryError) -> String {
    if error.is_permission_denied() {
        return format!("Call history is unreadable: {error}");
    }
    error.to_string()
}

fn call_item(call: &CallRecord) -> Option<TimelineItem> {
    let at = call.started_at_unix_ms.and_then(DateTime::from_timestamp_millis)?;
    Some(TimelineItem::new(
        ContextSource::Calls,
        call.call_id.clone(),
        at,
        call.summary(),
        call.service_provider.clone(),
        call.display_name().map(str::to_string),
    ))
}

/// Texts already read through [`crate::messages`].
pub struct MessageTimelineSource {
    messages: Vec<MessageRecord>,
}

impl MessageTimelineSource {
    pub fn new(messages: Vec<MessageRecord>) -> Self {
        Self { messages }
    }
}

impl TimelineSource for MessageTimelineSource {
    fn source(&self) -> ContextSource {
        ContextSource::Messages
    }

    fn collect(&self, request: &TimelineRequest) -> Result<Vec<TimelineItem>, String> {
        Ok(self
            .messages
            .iter()
            .filter_map(|message| {
                let at = message
                    .sent_at
                    .as_deref()
                    .and_then(parse_rfc3339)
                    .filter(|at| request.within_window(*at))?;
                if !matches_contact(request, message.sender.as_deref()) {
                    return None;
                }
                let who = message
                    .sender_name
                    .clone()
                    .or_else(|| message.sender.clone())
                    .unwrap_or_else(|| "unknown sender".to_string());
                Some(TimelineItem::new(
                    ContextSource::Messages,
                    message.guid.clone(),
                    at,
                    format!("Text from {who}"),
                    truncate(&message.text),
                    message.sender.clone(),
                ))
            })
            .collect())
    }
}

/// Emails already read through [`crate::mcp::accounts`].
pub struct MailTimelineSource {
    messages: Vec<ProxyIngMailMessage>,
}

impl MailTimelineSource {
    pub fn new(messages: Vec<ProxyIngMailMessage>) -> Self {
        Self { messages }
    }
}

impl TimelineSource for MailTimelineSource {
    fn source(&self) -> ContextSource {
        ContextSource::Mail
    }

    fn collect(&self, request: &TimelineRequest) -> Result<Vec<TimelineItem>, String> {
        Ok(self
            .messages
            .iter()
            .filter_map(|message| {
                let at = parse_rfc3339(&message.created_at)
                    .filter(|at| request.within_window(*at))?;
                if !matches_contact(request, Some(&message.from_address))
                    && !message
                        .to_addresses
                        .iter()
                        .any(|address| matches_contact(request, Some(address)))
                {
                    return None;
                }
                Some(TimelineItem::new(
                    ContextSource::Mail,
                    message.id.clone(),
                    at,
                    format!("Email from {}", message.from_name.clone().unwrap_or_else(|| message.from_address.clone())),
                    truncate(if message.subject.is_empty() {
                        &message.snippet
                    } else {
                        &message.subject
                    }),
                    Some(message.from_address.clone()),
                ))
            })
            .collect())
    }
}

/// One party message, normalized by the host that owns the party.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartyMessage {
    pub id: String,
    pub conversation: String,
    pub sent_at: DateTime<Utc>,
    pub sender: Option<String>,
    pub sender_name: Option<String>,
    pub text: String,
}

pub struct PartyTimelineSource {
    messages: Vec<PartyMessage>,
}

impl PartyTimelineSource {
    pub fn new(messages: Vec<PartyMessage>) -> Self {
        Self { messages }
    }
}

impl TimelineSource for PartyTimelineSource {
    fn source(&self) -> ContextSource {
        ContextSource::Party
    }

    fn collect(&self, request: &TimelineRequest) -> Result<Vec<TimelineItem>, String> {
        Ok(self
            .messages
            .iter()
            .filter(|message| request.within_window(message.sent_at))
            .filter(|message| matches_contact(request, message.sender.as_deref()))
            .map(|message| {
                let who = message
                    .sender_name
                    .clone()
                    .or_else(|| message.sender.clone())
                    .unwrap_or_else(|| "a participant".to_string());
                TimelineItem::new(
                    ContextSource::Party,
                    message.id.clone(),
                    message.sent_at,
                    format!("{who} in {}", message.conversation),
                    truncate(&message.text),
                    message.sender.clone(),
                )
            })
            .collect())
    }
}

fn matches_contact(request: &TimelineRequest, candidate: Option<&str>) -> bool {
    let Some(contact) = request.contact.as_deref() else {
        return true;
    };
    let Some(candidate) = candidate else {
        return true;
    };
    if candidate.eq_ignore_ascii_case(contact) {
        return true;
    }
    let wanted = digits(contact);
    let found = digits(candidate);
    wanted.len() >= 7 && found.len() >= 7 && found.ends_with(&wanted)
}

fn digits(value: &str) -> String {
    value.chars().filter(char::is_ascii_digit).collect()
}

fn parse_rfc3339(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|date| date.with_timezone(&Utc))
}

fn truncate(text: &str) -> Option<String> {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut trimmed: String = collapsed.chars().take(DETAIL_CHARS).collect();
    if collapsed.chars().count() > DETAIL_CHARS {
        trimmed.push('…');
    }
    Some(trimmed)
}

#[cfg(test)]
mod tests;
