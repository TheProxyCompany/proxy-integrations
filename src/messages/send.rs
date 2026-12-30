//! Sends through Messages.app. The chat is resolved in chat.db, Messages.app
//! is asked over `osascript` with the text and target as argv, and chat.db is
//! read again to confirm the outgoing row landed in that chat.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::attachment::{review_bytes, validate_attachment, Attachment};
use super::{MessagesError, MessagesStore};

const MAX_TEXT_CHARS: usize = 10_000;
const OSASCRIPT_TIMEOUT: Duration = Duration::from_secs(20);
/// Text rows settle within a second or two once Messages records them.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
/// A file has to be uploaded before Messages settles the row, so the window
/// starts at a minute and grows with the payload. A 3.9 MB video gets about two
/// minutes; the ceiling keeps a stuck send answering instead of hanging.
const ATTACHMENT_CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);
const UPLOAD_BLOCK_BYTES: u64 = 64 * 1024;
const UPLOAD_ALLOWANCE_PER_BLOCK: Duration = Duration::from_secs(1);
const ATTACHMENT_CONFIRM_TIMEOUT_MAX: Duration = Duration::from_secs(240);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
static SEND_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

const TEXT_TO_CHAT: &str = "on run argv
tell application \"Messages\" to send (item 1 of argv) to chat id (item 2 of argv)
end run";
const TEXT_TO_PARTICIPANT: &str = "on run argv
tell application \"Messages\" to send (item 1 of argv) to participant (item 2 of argv) of (1st account whose service type is iMessage)
end run";
const FILE_TO_CHAT: &str = "on run argv
set theFile to (POSIX file (item 1 of argv)) as alias
tell application \"Messages\" to send theFile to chat id (item 2 of argv)
end run";
const FILE_TO_PARTICIPANT: &str = "on run argv
set theFile to (POSIX file (item 1 of argv)) as alias
tell application \"Messages\" to send theFile to participant (item 2 of argv) of (1st account whose service type is iMessage)
end run";

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SendRequest {
    pub recipient: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub attachment_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SentAttachment {
    pub path: PathBuf,
    pub mime_type: &'static str,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SendReceipt {
    pub success: bool,
    pub recipient: String,
    pub chat_guid: Option<String>,
    pub transport: &'static str,
    /// `sent`, `not_sent`, `partial_failure`, `unconfirmed` or `unknown`.
    pub status: &'static str,
    /// `sent`, `not_requested`, `not_sent` or `unknown`.
    pub text_status: &'static str,
    /// `sent`, `not_requested`, `not_sent` or `unknown`.
    pub attachment_status: &'static str,
    /// `confirmed` when the outgoing row was read back from chat.db, otherwise `unconfirmed`.
    pub delivery_status: &'static str,
    /// The peer's delivery receipt, which Messages records separately and later.
    /// `delivered` when the row records a receipt, `accepted` when an iMessage
    /// was handed off but no receipt has arrived, and `unavailable` when this
    /// database has no delivery column or the row did not travel over iMessage.
    /// A receipt is never required for `success`.
    pub delivery_receipt: &'static str,
    /// `not_a_link` when the text is not a bare URL, `text_only` when it is and
    /// no card was sent. Messages' AppleScript `send` takes only file or text,
    /// so a bare URL reaches the recipient as plain text unless a rendered card
    /// is attached.
    pub link_card: &'static str,
    pub message_row_ids: Vec<i64>,
    pub retry_safe: bool,
    pub attachment: Option<SentAttachment>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Target {
    Chat { row_id: i64, guid: String },
    Participant(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewedMessage {
    pub target: Target,
    pub text: Option<String>,
    pub attachment: Option<ReviewedAttachment>,
    #[serde(default)]
    pub is_group: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient_display: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub participants: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewedAttachment {
    pub filename: String,
    pub mime_type: String,
    pub reference: String,
}

impl ReviewedMessage {
    pub fn recipient(&self) -> &str {
        match &self.target {
            Target::Chat { guid, .. } => guid,
            Target::Participant(handle) => handle,
        }
    }

    pub fn is_group_chat(&self) -> bool {
        self.is_group
            || matches!(&self.target, Target::Chat { guid, .. } if super::is_group_chat(guid, self.participants.len()))
    }

    pub fn display_recipient(&self) -> String {
        if let Some(display) = self
            .recipient_display
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return display.to_string();
        }
        if !self.participants.is_empty() {
            return self.participants.join(", ");
        }
        self.recipient().to_string()
    }
}

#[derive(Debug)]
struct Validated {
    recipient: String,
    text: Option<String>,
    attachment: Option<Attachment>,
}

impl MessagesStore {
    pub fn prepare_send(
        &self,
        request: SendRequest,
        snapshot: impl FnOnce(&Path, &str, &[u8]) -> Result<String, MessagesError>,
    ) -> Result<ReviewedMessage, MessagesError> {
        let mut request = validate(request)?;
        let conn = self.open()?;
        let target = resolve_target(&conn, &request.recipient)?;
        let contacts = self.load_contacts();
        let (is_group, recipient_display, participants) =
            resolve_target_metadata(&conn, &target, &contacts);
        let attachment = request
            .attachment
            .as_mut()
            .map(|attachment| {
                let (filename, mime_type, bytes) = review_bytes(attachment)?;
                let reference = snapshot(Path::new(&filename), mime_type, &bytes)?;
                Ok::<_, MessagesError>(ReviewedAttachment {
                    filename,
                    mime_type: mime_type.into(),
                    reference,
                })
            })
            .transpose()?;
        Ok(ReviewedMessage {
            target,
            text: request.text,
            attachment,
            is_group,
            recipient_display,
            participants,
        })
    }

    pub fn deliver_reviewed(
        &self,
        request: &ReviewedMessage,
        source: Option<(&Path, &str)>,
    ) -> Result<SendReceipt, MessagesError> {
        self.deliver_reviewed_with(request, source, run_osascript)
    }

    pub fn deliver_reviewed_with(
        &self,
        request: &ReviewedMessage,
        source: Option<(&Path, &str)>,
        mut runner: impl FnMut(&str, &str, &str) -> Result<(), String>,
    ) -> Result<SendReceipt, MessagesError> {
        let staged = match (&request.attachment, source) {
            (Some(attachment), Some((path, digest))) => Some(super::attachment::stage_reviewed(
                &self.path,
                path,
                &attachment.filename,
                &attachment.mime_type,
                digest,
            )?),
            (None, None) => None,
            _ => {
                return Err(MessagesError::InvalidArgument(
                    "The reviewed attachment is unavailable".into(),
                ))
            }
        };
        let staged_copy = staged.as_ref().map(|(path, _)| path.clone());
        let conn = self.open()?;
        let target = &request.target;
        let chat_guid = match &target {
            Target::Chat { guid, .. } => Some(guid.clone()),
            Target::Participant(_) => None,
        };
        let mut receipt = SendReceipt {
            success: false,
            recipient: request.recipient().to_owned(),
            chat_guid,
            transport: "Messages",
            status: "not_sent",
            text_status: if request.text.is_some() {
                "not_sent"
            } else {
                "not_requested"
            },
            attachment_status: if request.attachment.is_some() {
                "not_sent"
            } else {
                "not_requested"
            },
            delivery_status: "unconfirmed",
            delivery_receipt: "unavailable",
            link_card: link_card_status(request.text.as_deref()),
            message_row_ids: Vec::new(),
            retry_safe: false,
            attachment: staged.as_ref().map(|(_, receipt)| receipt.clone()),
            error: None,
        };

        let _send_guard = SEND_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let baseline = latest_message_row_id(&conn)?;
        if let Some(text) = &request.text {
            let script = match target {
                Target::Chat { .. } => TEXT_TO_CHAT,
                Target::Participant(_) => TEXT_TO_PARTICIPANT,
            };
            if let Err(error) = send_with_messages(&mut runner, script, text, target) {
                receipt.text_status = "unknown";
                receipt.status = "unknown";
                receipt.error = Some(error);
                return Ok(receipt);
            }
            receipt.text_status = "sent";
        }
        if let Some((staged, _)) = staged {
            let script = match target {
                Target::Chat { .. } => FILE_TO_CHAT,
                Target::Participant(_) => FILE_TO_PARTICIPANT,
            };
            if let Err(error) =
                send_with_messages(&mut runner, script, &staged.to_string_lossy(), target)
            {
                receipt.attachment_status = "unknown";
                receipt.status = if receipt.text_status == "sent" {
                    "partial_failure"
                } else {
                    "unknown"
                };
                receipt.error = Some(error);
                return Ok(receipt);
            }
            receipt.attachment_status = "sent";
        }

        let expect_text = request.text.is_some();
        let expect_attachment = request.attachment.is_some();
        let window = confirm_window(receipt.attachment.as_ref());
        match confirm(
            &conn,
            target,
            baseline,
            request.text.as_deref(),
            receipt.attachment.as_ref(),
        ) {
            Ok(outcomes) => {
                let settled = !outcomes.text.is_in_flight() && !outcomes.attachment.is_in_flight();
                finalize_receipt(&mut receipt, outcomes, window);
                if settled {
                    if let Some(path) = staged_copy.as_deref() {
                        super::attachment::discard_staged(path);
                    }
                }
            }
            Err(error) => {
                receipt.success = false;
                receipt.status = "unconfirmed";
                receipt.delivery_status = "unconfirmed";
                if expect_text {
                    receipt.text_status = "unknown";
                }
                if expect_attachment {
                    receipt.attachment_status = "unknown";
                }
                receipt.error = Some(format!(
                    "Messages accepted the send, but Proxy could not read chat.db to confirm it: {error}. Check Messages before sending again."
                ));
            }
        }
        Ok(receipt)
    }
}

/// Reports whether this text is a bare URL that went out without a card, so a
/// caller never has to infer it from the message body.
fn link_card_status(text: Option<&str>) -> &'static str {
    match text {
        Some(text) if super::link_card::standalone_url(text).is_some() => "text_only",
        _ => "not_a_link",
    }
}

fn validate(request: SendRequest) -> Result<Validated, MessagesError> {
    let recipient = request.recipient.trim().to_string();
    if recipient.is_empty() {
        return Err(MessagesError::InvalidArgument(
            "recipient cannot be empty".into(),
        ));
    }
    let text = match request.text {
        Some(text) => {
            let trimmed = text.trim().to_string();
            if trimmed.chars().count() > MAX_TEXT_CHARS {
                return Err(MessagesError::InvalidArgument(format!(
                    "text must be at most {MAX_TEXT_CHARS} characters"
                )));
            }
            (!trimmed.is_empty()).then_some(trimmed)
        }
        None => None,
    };
    let attachment = request
        .attachment_path
        .map(|path| validate_attachment(&path))
        .transpose()?;
    if text.is_none() && attachment.is_none() {
        return Err(MessagesError::InvalidArgument(
            "text or attachment_path is required".into(),
        ));
    }
    Ok(Validated {
        recipient,
        text,
        attachment,
    })
}

/// Finds the chat a recipient names: a chat row id, `chat_identifier`, GUID in
/// any service or polarity spelling, or `room_name`. A phone number or email
/// with a direct chat resolves to that chat; without one it is a participant.
pub fn resolve_target(conn: &Connection, recipient: &str) -> Result<Target, MessagesError> {
    let mut candidates = vec![recipient.to_string()];
    let tail = recipient.rsplit(';').next().unwrap_or(recipient);
    for service in ["any", "iMessage", "SMS", "RCS"] {
        for polarity in ["+", "-"] {
            candidates.push(format!("{service};{polarity};{tail}"));
        }
    }
    let row_id = recipient.parse::<i64>().ok();
    let mut statement = conn.prepare(
        "SELECT ROWID, COALESCE(NULLIF(guid, ''), NULLIF(chat_identifier, ''))
         FROM chat
         WHERE (?1 IS NOT NULL AND ROWID = ?1) OR guid = ?2 OR chat_identifier = ?2 OR room_name = ?2
         ORDER BY ROWID DESC LIMIT 1",
    )?;
    for candidate in &candidates {
        let found = statement
            .query_row(params![row_id, candidate], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .optional()?;
        if let Some((row_id, Some(guid))) = found {
            return Ok(Target::Chat { row_id, guid });
        }
    }
    if recipient.contains(';') || tail.starts_with("chat") {
        return Err(MessagesError::InvalidArgument(format!(
            "no chat named {recipient} in Messages; use a guid from messages_list_chats"
        )));
    }
    Ok(Target::Participant(recipient.to_string()))
}

fn resolve_target_metadata(
    conn: &Connection,
    target: &Target,
    contacts: &super::ContactMap,
) -> (bool, Option<String>, Vec<String>) {
    match target {
        Target::Participant(handle) => {
            let display = contacts
                .resolve(handle)
                .map(|name| format!("{name} ({handle})"));
            (false, display, Vec::new())
        }
        Target::Chat { row_id, guid } => {
            let display_name = if super::has_column(conn, "chat", "display_name") {
                conn.query_row(
                    "SELECT NULLIF(display_name, '') FROM chat WHERE ROWID = ?1",
                    params![row_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()
                .ok()
                .flatten()
                .flatten()
            } else {
                None
            };
            let handles: Vec<String> = conn
                .prepare(
                    "SELECT h.id FROM chat_handle_join chj JOIN handle h ON h.ROWID = chj.handle_id WHERE chj.chat_id = ?1 ORDER BY h.id",
                )
                .ok()
                .and_then(|mut stmt| {
                    stmt.query_map(params![row_id], |row| row.get::<_, String>(0))
                        .ok()
                        .map(|rows| rows.flatten().collect())
                })
                .unwrap_or_default();
            let is_group = super::is_group_chat(guid, handles.len());
            let participants: Vec<String> = handles
                .iter()
                .map(|handle| match contacts.resolve(handle) {
                    Some(name) => format!("{name} ({handle})"),
                    None => handle.clone(),
                })
                .collect();
            let recipient_display = if let Some(name) = display_name {
                Some(name)
            } else if !is_group && participants.len() == 1 {
                Some(participants[0].clone())
            } else {
                None
            };
            (is_group, recipient_display, participants)
        }
    }
}

fn send_with_messages(
    runner: &mut impl FnMut(&str, &str, &str) -> Result<(), String>,
    script: &str,
    payload: &str,
    target: &Target,
) -> Result<(), String> {
    let address = match target {
        Target::Chat { guid, .. } => guid.as_str(),
        Target::Participant(handle) => handle.as_str(),
    };
    match (runner(script, payload, address), target) {
        (Err(error), Target::Chat { guid, .. }) if error.contains("-1728") => {
            let flipped = flip_polarity(guid);
            if flipped != *guid {
                runner(script, payload, &flipped)
            } else {
                Err(error)
            }
        }
        (result, _) => result,
    }
}

fn flip_polarity(guid: &str) -> String {
    if guid.contains(";+;") {
        guid.replacen(";+;", ";-;", 1)
    } else {
        guid.replacen(";-;", ";+;", 1)
    }
}

/// Runs a fixed AppleScript in an `osascript` child. The payload and address
/// travel as argv, never inside the script, and a child that does not answer
/// in time is killed.
fn run_osascript(script: &str, payload: &str, address: &str) -> Result<(), String> {
    let child = Command::new("/usr/bin/osascript")
        .args(["-", payload, address])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not start osascript: {error}"))?;
    write_and_wait(child, script, OSASCRIPT_TIMEOUT)
}

fn write_and_wait(mut child: Child, script: &str, timeout: Duration) -> Result<(), String> {
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(script.as_bytes())
            .map_err(|error| format!("could not hand osascript its script: {error}"))?;
    }
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = pipe.read_to_string(&mut stderr);
                }
                if status.success() {
                    return Ok(());
                }
                let detail = stderr.trim();
                return Err(if detail.contains("-1743") {
                    format!("Proxy is not allowed to control Messages: authorize Send Messages in Proxy Settings ({detail})")
                } else {
                    format!("Messages got an error: {detail}")
                });
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "Messages did not answer within {}s; the send outcome is unknown",
                    timeout.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(POLL_INTERVAL),
            Err(error) => return Err(format!("osascript failed: {error}")),
        }
    }
}

struct OutgoingRow {
    row_id: i64,
    text: Option<String>,
    has_attachments: bool,
    error: i64,
    is_sent: i64,
    is_delivered: i64,
    has_delivery_date: bool,
    /// The service the row travelled over, empty when the database predates the
    /// column. Only iMessage records a peer delivery receipt.
    service: String,
    attachments: Vec<ObservedAttachment>,
    direct_chat: bool,
}

impl OutgoingRow {
    /// `is_sent` is the flag that settles the handoff. Messages inserts the
    /// outgoing row with `is_sent = 0`, so treating `error == 0` alone as sent
    /// reports a message as sent while it is still in flight, which is how a
    /// transfer that later fails gets reported as delivered.
    fn text_state(&self) -> LegState {
        if self.error != 0 {
            LegState::Failed
        } else if self.is_sent == 1 {
            LegState::Confirmed
        } else {
            LegState::Pending
        }
    }

    fn delivery_flag(&self) -> i64 {
        // `date_delivered` can arrive on its own for a row whose `is_delivered`
        // was never flipped, so either one is a real receipt.
        if self.is_delivered == 1 || self.has_delivery_date {
            1
        } else {
            self.is_delivered
        }
    }
}

struct ObservedAttachment {
    filename: String,
    mime_type: String,
    transfer_state: i64,
}

/// Transfer states Messages records. Only a finished transfer can settle a
/// send; 6 is the failure every recorded failed send carried.
const TRANSFER_FAILED: i64 = 6;
const TRANSFER_FINISHED: [i64; 2] = [0, 5];

impl ObservedAttachment {
    /// Messages keeps the file name and MIME type when it moves a copy into its
    /// own store, but `total_bytes` records the representation it transferred.
    /// An image transcode shrinks that: a live send of a 336,438 byte photo was
    /// recorded at 256,398 bytes on the same row that imported correctly into
    /// the store. Matching the recorded size therefore rejected real sends, so
    /// the name and type identify the file and the size is not a gate.
    fn matches(&self, expected: &SentAttachment) -> bool {
        Path::new(&self.filename)
            .file_name()
            .zip(expected.path.file_name())
            .is_some_and(|(actual, name)| actual.eq_ignore_ascii_case(name))
            && (self.mime_type.is_empty()
                || self.mime_type.eq_ignore_ascii_case(expected.mime_type))
    }

    /// A send is confirmed only when no error was recorded, the transfer
    /// finished, and Messages moved the copy into its own store. Every recorded
    /// failed send in chat.db kept its original outside path with
    /// `transfer_state = 6`, and every successful send carries a store path.
    fn state(&self, row: &OutgoingRow) -> LegState {
        if row.error != 0 || self.transfer_state == TRANSFER_FAILED {
            LegState::Failed
        } else if row.is_sent != 1 {
            LegState::Pending
        } else if !TRANSFER_FINISHED.contains(&self.transfer_state)
            || !self.filename.contains("/Library/Messages/Attachments/")
        {
            LegState::Pending
        } else {
            LegState::Confirmed
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LegState {
    NotRequested,
    /// The row exists and Messages has not finished with it yet: still sending,
    /// or a file still uploading or importing.
    Pending,
    Confirmed,
    Failed,
    /// No single row matched the reviewed payload, so the outcome is not known.
    Unknown,
}

impl LegState {
    fn as_status(self) -> &'static str {
        match self {
            Self::NotRequested => "not_requested",
            Self::Pending => "pending",
            Self::Confirmed => "sent",
            Self::Failed => "not_sent",
            Self::Unknown => "unknown",
        }
    }

    /// A leg that could still change, so the confirmation loop keeps waiting
    /// while its bounded window is open.
    fn is_in_flight(self) -> bool {
        matches!(self, Self::Pending | Self::Unknown)
    }

    /// One row can carry several attachments. The row's verdict is the worst of
    /// them, so a file that failed is never hidden behind one that imported.
    fn merge(self, other: Self) -> Self {
        let severity = |state: Self| match state {
            Self::Failed => 0,
            Self::Pending => 1,
            Self::Unknown => 2,
            Self::Confirmed => 3,
            Self::NotRequested => 4,
        };
        if severity(other) < severity(self) {
            other
        } else {
            self
        }
    }
}

struct LegOutcomes {
    text: LegState,
    attachment: LegState,
    row_ids: Vec<i64>,
    /// Highest observed `is_delivered` across the matched rows. `-1` means this
    /// Messages database has no delivery column.
    delivered: i64,
    /// The service the matched rows travelled over, empty when unknown.
    service: String,
}

impl LegOutcomes {
    fn receipt(&self) -> &'static str {
        if self.delivered < 0 {
            "unavailable"
        } else if self.delivered == 1 {
            "delivered"
        } else if self.service.is_empty() || self.service.eq_ignore_ascii_case("iMessage") {
            "accepted"
        } else {
            // Only iMessage records a peer receipt in this database, so a short
            // message can never produce one and promising "accepted" would imply
            // a receipt that is not coming.
            "unavailable"
        }
    }
}

fn unique_leg(
    requested: bool,
    matches: impl Iterator<Item = (i64, LegState)>,
    ids: &mut Vec<i64>,
) -> LegState {
    if !requested {
        return LegState::NotRequested;
    }
    let mut by_row: Vec<(i64, LegState)> = Vec::new();
    for (id, state) in matches {
        match by_row.iter_mut().find(|(seen, _)| *seen == id) {
            Some((_, merged)) => *merged = merged.merge(state),
            None => by_row.push((id, state)),
        }
    }
    match by_row.as_slice() {
        [(id, state)] => {
            ids.push(*id);
            *state
        }
        _ => LegState::Unknown,
    }
}

fn leg_outcomes(
    rows: &[OutgoingRow],
    text: Option<&str>,
    attachment: Option<&SentAttachment>,
) -> LegOutcomes {
    let mut ids = Vec::new();
    let text_matches = rows
        .iter()
        .filter(|row| {
            row.text.as_deref().map(str::trim) == text.map(str::trim)
                && (!row.has_attachments
                    || attachment.is_some_and(|expected| {
                        row.attachments.iter().any(|a| a.matches(expected))
                    }))
        })
        .map(|row| (row.row_id, row.text_state()));
    let text_state = unique_leg(text.is_some(), text_matches, &mut ids);
    let attachment_matches = rows.iter().flat_map(|row| {
        row.attachments
            .iter()
            .filter(move |a| attachment.is_some_and(|expected| a.matches(expected)))
            .map(move |a| (row.row_id, a.state(row)))
    });
    let attachment_state = unique_leg(attachment.is_some(), attachment_matches, &mut ids);
    ids.sort_unstable();
    ids.dedup();
    let delivered = rows
        .iter()
        .filter(|row| ids.contains(&row.row_id))
        .map(OutgoingRow::delivery_flag)
        .max()
        .unwrap_or(-1);
    let service = rows
        .iter()
        .filter(|row| ids.contains(&row.row_id))
        .map(|row| row.service.as_str())
        .find(|service| !service.is_empty())
        .unwrap_or_default()
        .to_string();
    LegOutcomes {
        text: text_state,
        attachment: attachment_state,
        row_ids: ids,
        delivered,
        service,
    }
}

fn mark_unconfirmed(receipt: &mut SendReceipt, partial: bool, window: Duration) {
    receipt.success = false;
    receipt.delivery_status = "unconfirmed";
    receipt.status = if partial {
        "partial_failure"
    } else {
        "unconfirmed"
    };
    receipt.error = Some(format!(
        "Messages accepted the send, but delivery was not confirmed within {}s. Check Messages before sending again.",
        window.as_secs()
    ));
}

fn finalize_receipt(receipt: &mut SendReceipt, outcomes: LegOutcomes, window: Duration) {
    receipt.delivery_receipt = outcomes.receipt();
    receipt.message_row_ids = outcomes.row_ids;
    receipt.text_status = outcomes.text.as_status();
    receipt.attachment_status = outcomes.attachment.as_status();

    let legs = [outcomes.text, outcomes.attachment];
    let any_confirmed = legs.contains(&LegState::Confirmed);
    let any_failed = legs.contains(&LegState::Failed);
    // A queued or still-uploading leg has not reached a verdict either.
    let any_unsettled = legs.iter().any(|leg| leg.is_in_flight());

    if any_confirmed && !any_failed && !any_unsettled {
        receipt.success = true;
        receipt.status = "sent";
        receipt.delivery_status = "confirmed";
    } else if !any_failed {
        mark_unconfirmed(receipt, any_confirmed, window);
    } else {
        receipt.success = false;
        receipt.delivery_status = "unconfirmed";
        receipt.status = if any_confirmed {
            "partial_failure"
        } else if any_unsettled {
            "unconfirmed"
        } else {
            "not_sent"
        };
        receipt.error = Some(if outcomes.attachment == LegState::Failed {
            "Messages failed to attach the file. Check Messages and try sending it again.".into()
        } else {
            "Messages failed to send the message. Check Messages and try again.".into()
        });
    }
}

fn latest_message_row_id(conn: &Connection) -> Result<i64, MessagesError> {
    Ok(
        conn.query_row("SELECT COALESCE(MAX(ROWID), 0) FROM message", [], |row| {
            row.get(0)
        })?,
    )
}

/// How long to wait for one send to settle. Text gets the short window; a file
/// gets the base window plus a second per 64 KiB uploaded, up to the ceiling.
fn confirm_window(attachment: Option<&SentAttachment>) -> Duration {
    let Some(attachment) = attachment else {
        return CONFIRM_TIMEOUT;
    };
    let blocks = attachment.size_bytes.div_ceil(UPLOAD_BLOCK_BYTES);
    let allowance =
        UPLOAD_ALLOWANCE_PER_BLOCK.saturating_mul(u32::try_from(blocks).unwrap_or(u32::MAX));
    ATTACHMENT_CONFIRM_TIMEOUT
        .saturating_add(allowance)
        .min(ATTACHMENT_CONFIRM_TIMEOUT_MAX)
}

/// Reads chat.db until the outgoing rows for this send (including a real
/// attachment row when an attachment was sent) reach a verdict, or the
/// confirmation window closes.
fn confirm(
    conn: &Connection,
    target: &Target,
    baseline: i64,
    expected_text: Option<&str>,
    expected_attachment: Option<&SentAttachment>,
) -> Result<LegOutcomes, MessagesError> {
    let window = confirm_window(expected_attachment);
    let deadline = Instant::now() + window;
    loop {
        let mut rows = outgoing_row_details_since(conn, target, baseline)?;
        if matches!(target, Target::Participant(_)) {
            rows.retain(|row| row.direct_chat);
        }
        let outcomes = leg_outcomes(&rows, expected_text, expected_attachment);
        if !outcomes.text.is_in_flight() && !outcomes.attachment.is_in_flight() {
            return Ok(outcomes);
        }
        if Instant::now() >= deadline {
            return Ok(outcomes);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn outgoing_row_details_since(
    conn: &Connection,
    target: &Target,
    baseline: i64,
) -> Result<Vec<OutgoingRow>, MessagesError> {
    let attributed = if super::has_column(conn, "message", "attributedBody") {
        "m.attributedBody"
    } else {
        "NULL"
    };
    // Older databases predate these columns. Defaulting `is_sent` to 1 keeps the
    // old behaviour of trusting a row that exists; `is_delivered` to -1 reports
    // the receipt as unavailable instead of inventing "not delivered".
    let is_sent = if super::has_column(conn, "message", "is_sent") {
        "COALESCE(m.is_sent,1)"
    } else {
        "1"
    };
    let is_delivered = if super::has_column(conn, "message", "is_delivered") {
        "COALESCE(m.is_delivered,-1)"
    } else {
        "-1"
    };
    let date_delivered = if super::has_column(conn, "message", "date_delivered") {
        "COALESCE(m.date_delivered,0)"
    } else {
        "0"
    };
    // An empty service reads as unknown, which keeps the receipt wording
    // unchanged on a database that predates the column.
    let service = if super::has_column(conn, "message", "service") {
        "COALESCE(m.service,'')"
    } else {
        "''"
    };
    let (scope, direct_chat, value) = match target {
        Target::Chat {row_id,..} => ("WHERE j.chat_id = ?2", "1", rusqlite::types::Value::Integer(*row_id)),
        Target::Participant(handle) => (
            "JOIN chat c ON c.ROWID=j.chat_id JOIN chat_handle_join chj ON chj.chat_id=j.chat_id JOIN handle h ON h.ROWID=chj.handle_id WHERE LOWER(h.id)=LOWER(?2)",
            "LOWER(c.chat_identifier)=LOWER(?2) AND COALESCE(c.room_name,'')=''",
            rusqlite::types::Value::Text(handle.clone())),
    };
    let sql = format!("SELECT DISTINCT m.ROWID,m.text,{attributed},COALESCE(m.cache_has_attachments,0),COALESCE(m.error,0),({direct_chat}),{is_sent},{is_delivered},({date_delivered}>0),{service}
        FROM message m JOIN chat_message_join j ON j.message_id=m.ROWID {scope}
        AND m.is_from_me=1 AND m.ROWID>?1 ORDER BY m.ROWID");
    let mut statement = conn.prepare_cached(&sql)?;
    let mut rows = statement
        .query_map(params![baseline, value], |row| {
            let plain: Option<String> = row.get(1)?;
            let attributed: Option<Vec<u8>> = row.get(2)?;
            Ok(OutgoingRow {
                row_id: row.get(0)?,
                text: plain.filter(|s| !s.is_empty()).or_else(|| {
                    attributed
                        .as_deref()
                        .and_then(super::extract_attributed_body)
                }),
                has_attachments: row.get(3)?,
                error: row.get(4)?,
                direct_chat: row.get(5)?,
                is_sent: row.get(6)?,
                is_delivered: row.get(7)?,
                has_delivery_date: row.get(8)?,
                service: row.get(9)?,
                attachments: Vec::new(),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for row in rows.iter_mut().filter(|r| r.has_attachments) {
        let mut attachments=conn.prepare_cached("SELECT COALESCE(a.filename,''),COALESCE(a.mime_type,''),COALESCE(a.transfer_state,0)
            FROM message_attachment_join j JOIN attachment a ON a.ROWID=j.attachment_id WHERE j.message_id=?1")?;
        row.attachments = attachments
            .query_map([row.row_id], |r| {
                Ok(ObservedAttachment {
                    filename: r.get(0)?,
                    mime_type: r.get(1)?,
                    transfer_state: r.get(2)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE chat (ROWID INTEGER PRIMARY KEY, guid TEXT, chat_identifier TEXT, room_name TEXT, display_name TEXT, service_name TEXT);
            CREATE TABLE handle (ROWID INTEGER PRIMARY KEY, id TEXT, service TEXT);
            CREATE TABLE chat_handle_join (chat_id INTEGER, handle_id INTEGER);
            CREATE TABLE message (ROWID INTEGER PRIMARY KEY, guid TEXT, date INTEGER, text TEXT, is_from_me INTEGER, handle_id INTEGER, cache_has_attachments INTEGER DEFAULT 0, error INTEGER DEFAULT 0);
            CREATE TABLE chat_message_join (chat_id INTEGER, message_id INTEGER);
            CREATE TABLE attachment (ROWID INTEGER PRIMARY KEY, filename TEXT, mime_type TEXT, total_bytes INTEGER, transfer_state INTEGER DEFAULT 0);
            CREATE TABLE message_attachment_join (message_id INTEGER, attachment_id INTEGER);
            INSERT INTO chat VALUES (2, 'any;+;chat85437876530692212', 'chat85437876530692212', 'chat85437876530692212', 'Proxy HV', 'iMessage');
            INSERT INTO chat VALUES (3, 'any;-;+13025353508', '+13025353508', NULL, NULL, 'iMessage');
            INSERT INTO handle VALUES (1, '+13025353508', 'iMessage');
            INSERT INTO chat_handle_join VALUES (3, 1);
            INSERT INTO chat_handle_join VALUES (2, 1);
            "#,
        )
        .unwrap();
        conn
    }

    #[test]
    fn a_group_chat_resolves_from_its_identifier_guid_row_id_or_other_polarity() {
        let conn = fixture();
        let expected = Target::Chat {
            row_id: 2,
            guid: "any;+;chat85437876530692212".into(),
        };
        for spelling in [
            "chat85437876530692212",
            "any;+;chat85437876530692212",
            "any;-;chat85437876530692212",
            "iMessage;+;chat85437876530692212",
            "2",
        ] {
            assert_eq!(
                resolve_target(&conn, spelling).unwrap(),
                expected,
                "{spelling}"
            );
        }
    }

    #[test]
    fn a_phone_number_with_a_direct_chat_resolves_to_that_chat() {
        let conn = fixture();
        assert_eq!(
            resolve_target(&conn, "+13025353508").unwrap(),
            Target::Chat {
                row_id: 3,
                guid: "any;-;+13025353508".into()
            }
        );
        assert_eq!(
            resolve_target(&conn, "someone@example.test").unwrap(),
            Target::Participant("someone@example.test".into())
        );
    }

    #[test]
    fn an_unknown_chat_name_is_an_error_not_a_participant() {
        let conn = fixture();
        let error = resolve_target(&conn, "chat999").unwrap_err().to_string();
        assert!(error.contains("no chat named chat999"), "{error}");
    }

    #[test]
    fn confirmation_sees_only_outgoing_rows_in_the_target_chat_after_the_baseline() {
        let conn = fixture();
        conn.execute_batch(
            "INSERT INTO message (ROWID, guid, date, text, is_from_me, handle_id) VALUES (10, 'old', 0, 'before', 1, NULL);
             INSERT INTO chat_message_join VALUES (2, 10);
             INSERT INTO message (ROWID, guid, date, text, is_from_me, handle_id) VALUES (11, 'theirs', 0, 'inbound', 0, 1);
             INSERT INTO chat_message_join VALUES (2, 11);
             INSERT INTO message (ROWID, guid, date, text, is_from_me, handle_id) VALUES (12, 'ghost', 0, '', 1, NULL);
             INSERT INTO message (ROWID, guid, date, text, is_from_me, handle_id) VALUES (13, 'mine', 0, 'sent', 1, NULL);
             INSERT INTO chat_message_join VALUES (2, 13);",
        )
        .unwrap();
        let target = Target::Chat {
            row_id: 2,
            guid: "any;+;chat85437876530692212".into(),
        };
        assert_eq!(
            outgoing_row_details_since(&conn, &target, 10)
                .unwrap()
                .into_iter()
                .map(|r| r.row_id)
                .collect::<Vec<_>>(),
            vec![13]
        );
        let direct = Target::Participant("+13025353508".into());
        assert_eq!(
            outgoing_row_details_since(&conn, &direct, 10)
                .unwrap()
                .into_iter()
                .map(|r| r.row_id)
                .collect::<Vec<_>>(),
            vec![13]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn attachments_must_be_media_whose_header_matches_the_extension() {
        let dir = tempfile::Builder::new()
            .prefix("proxy-msg-test-")
            .tempdir()
            .unwrap();
        let png = dir.path().join("shot.png");
        std::fs::write(&png, [0x89, b'P', b'N', b'G', 0, 0]).unwrap();
        assert_eq!(
            validate_attachment(&png).unwrap().receipt.mime_type,
            "image/png"
        );
        let fake = dir.path().join("shot.jpg");
        std::fs::write(&fake, b"not a jpeg").unwrap();
        assert!(validate_attachment(&fake).is_err());
        let link = dir.path().join("link.png");
        std::os::unix::fs::symlink(&png, &link).unwrap();
        assert!(validate_attachment(&link).is_err());
        assert!(validate_attachment(std::path::Path::new("relative.png")).is_err());
    }

    fn delivery_fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE chat (ROWID INTEGER PRIMARY KEY, guid TEXT, chat_identifier TEXT, room_name TEXT, display_name TEXT, service_name TEXT);
            CREATE TABLE handle (ROWID INTEGER PRIMARY KEY, id TEXT, service TEXT);
            CREATE TABLE chat_handle_join (chat_id INTEGER, handle_id INTEGER);
            CREATE TABLE message (ROWID INTEGER PRIMARY KEY, guid TEXT, date INTEGER, text TEXT, is_from_me INTEGER, handle_id INTEGER, cache_has_attachments INTEGER DEFAULT 0, error INTEGER DEFAULT 0, is_sent INTEGER DEFAULT 1, is_delivered INTEGER DEFAULT 0, date_delivered INTEGER DEFAULT 0, service TEXT);
            CREATE TABLE chat_message_join (chat_id INTEGER, message_id INTEGER);
            CREATE TABLE attachment (ROWID INTEGER PRIMARY KEY, filename TEXT, mime_type TEXT, total_bytes INTEGER, transfer_state INTEGER DEFAULT 0);
            CREATE TABLE message_attachment_join (message_id INTEGER, attachment_id INTEGER);
            INSERT INTO chat VALUES (3, 'any;-;+13025353508', '+13025353508', NULL, NULL, 'iMessage');
            INSERT INTO handle VALUES (1, '+13025353508', 'iMessage');
            INSERT INTO chat_handle_join VALUES (3, 1);
            "#,
        )
        .unwrap();
        conn
    }

    fn direct_target() -> Target {
        Target::Chat {
            row_id: 3,
            guid: "any;-;+13025353508".into(),
        }
    }

    fn staged_photo() -> SentAttachment {
        SentAttachment {
            path: PathBuf::from("photo.png"),
            mime_type: "image/png",
            size_bytes: 10,
        }
    }

    fn blank_receipt() -> SendReceipt {
        SendReceipt {
            success: false,
            recipient: "+13025353508".into(),
            chat_guid: Some("any;-;+13025353508".into()),
            transport: "Messages",
            status: "not_sent",
            text_status: "not_requested",
            attachment_status: "not_requested",
            delivery_status: "unconfirmed",
            delivery_receipt: "unavailable",
            link_card: "not_a_link",
            message_row_ids: Vec::new(),
            retry_safe: false,
            attachment: None,
            error: None,
        }
    }

    fn verdict(
        conn: &Connection,
        text: Option<&str>,
        attachment: Option<&SentAttachment>,
    ) -> SendReceipt {
        let rows = outgoing_row_details_since(conn, &direct_target(), 0).unwrap();
        let outcomes = leg_outcomes(&rows, text, attachment);
        let mut receipt = blank_receipt();
        finalize_receipt(&mut receipt, outcomes, CONFIRM_TIMEOUT);
        receipt
    }

    /// Messages inserts the outgoing row with is_sent = 0 and error = 0 while the
    /// handoff is still in flight. Reading error alone reported that as sent.
    #[test]
    fn a_row_still_in_flight_is_not_reported_as_sent() {
        let conn = delivery_fixture();
        conn.execute_batch(
            "INSERT INTO message (ROWID, guid, date, text, is_from_me, error, is_sent)
             VALUES (20, 'inflight', 0, 'hello', 1, 0, 0);
             INSERT INTO chat_message_join VALUES (3, 20);",
        )
        .unwrap();
        let receipt = verdict(&conn, Some("hello"), None);
        assert_eq!(receipt.text_status, "pending");
        assert!(
            !receipt.success,
            "an in-flight row must not be reported as sent"
        );
        assert_ne!(receipt.delivery_status, "confirmed");
    }

    /// 1413 of 1628 recorded outgoing rows in a real chat.db carry
    /// is_delivered = 0 with error = 0 and a stored row. A missing receipt is
    /// the recipient's setting, not a failed send.
    #[test]
    fn an_absent_delivery_receipt_is_not_a_failure() {
        let conn = delivery_fixture();
        conn.execute_batch(
            "INSERT INTO message (ROWID, guid, date, text, is_from_me, error, is_sent, is_delivered)
             VALUES (21, 'accepted', 0, 'hello', 1, 0, 1, 0);
             INSERT INTO chat_message_join VALUES (3, 21);",
        )
        .unwrap();
        let receipt = verdict(&conn, Some("hello"), None);
        assert!(receipt.success, "{}", receipt.error.unwrap_or_default());
        assert_eq!(receipt.status, "sent");
        assert_eq!(receipt.delivery_receipt, "accepted");
    }

    #[test]
    fn a_delivery_receipt_is_reported_when_it_lands() {
        let conn = delivery_fixture();
        conn.execute_batch(
            "INSERT INTO message (ROWID, guid, date, text, is_from_me, error, is_sent, is_delivered)
             VALUES (22, 'delivered', 0, 'hello', 1, 0, 1, 1);
             INSERT INTO chat_message_join VALUES (3, 22);",
        )
        .unwrap();
        let receipt = verdict(&conn, Some("hello"), None);
        assert!(receipt.success);
        assert_eq!(receipt.delivery_receipt, "delivered");
    }

    /// A date_delivered without is_delivered is still a real receipt.
    #[test]
    fn a_delivery_date_alone_counts_as_a_receipt() {
        let conn = delivery_fixture();
        conn.execute_batch(
            "INSERT INTO message (ROWID, guid, date, text, is_from_me, error, is_sent, is_delivered, date_delivered)
             VALUES (23, 'dated', 0, 'hello', 1, 0, 1, 0, 1234);
             INSERT INTO chat_message_join VALUES (3, 23);",
        )
        .unwrap();
        let receipt = verdict(&conn, Some("hello"), None);
        assert_eq!(receipt.delivery_receipt, "delivered");
    }

    /// The recorded failure shape: error 34 or 3, is_sent 0, transfer_state 6,
    /// and a filename that never moved into the Messages Attachments store.
    #[test]
    fn a_failed_file_transfer_is_reported_as_failed() {
        let conn = delivery_fixture();
        conn.execute_batch(
            "INSERT INTO message (ROWID, guid, date, text, is_from_me, error, is_sent, cache_has_attachments)
             VALUES (24, 'failedfile', 0, '', 1, 34, 0, 1);
             INSERT INTO chat_message_join VALUES (3, 24);
             INSERT INTO attachment VALUES (7, '/tmp/photo.png', 'image/png', 10, 6);
             INSERT INTO message_attachment_join VALUES (24, 7);",
        )
        .unwrap();
        let receipt = verdict(&conn, None, Some(&staged_photo()));
        assert_eq!(receipt.attachment_status, "not_sent");
        assert!(!receipt.success);
        assert_eq!(receipt.status, "not_sent");
    }

    /// Every successful recorded send carries a path inside the Messages store.
    #[test]
    fn a_file_messages_imported_into_its_own_store_is_confirmed() {
        let conn = delivery_fixture();
        conn.execute_batch(
            "INSERT INTO message (ROWID, guid, date, text, is_from_me, error, is_sent, is_delivered, cache_has_attachments)
             VALUES (25, 'okfile', 0, '', 1, 0, 1, 0, 1);
             INSERT INTO chat_message_join VALUES (3, 25);
             INSERT INTO attachment VALUES (8, '/Users/x/Library/Messages/Attachments/ab/cd/photo.png', 'image/png', 10, 5);
             INSERT INTO message_attachment_join VALUES (25, 8);",
        )
        .unwrap();
        let receipt = verdict(&conn, None, Some(&staged_photo()));
        assert_eq!(receipt.attachment_status, "sent");
        assert!(receipt.success, "{}", receipt.error.unwrap_or_default());
        assert_eq!(receipt.delivery_receipt, "accepted");
    }

    /// A real send: the staged photo was 336,438 bytes and Messages recorded
    /// total_bytes = 256,398 on the row that imported correctly, because it
    /// recompressed the image. Equal bytes cannot be the identity rule.
    #[test]
    fn a_transcoded_photo_is_still_the_reviewed_file() {
        let conn = delivery_fixture();
        conn.execute_batch(
            "INSERT INTO message (ROWID, guid, date, text, is_from_me, error, is_sent, is_delivered, cache_has_attachments, service)
             VALUES (26, 'transcoded', 0, '', 1, 0, 1, 1, 1, 'iMessage');
             INSERT INTO chat_message_join VALUES (3, 26);
             INSERT INTO attachment VALUES (9, '/Users/x/Library/Messages/Attachments/21/01/photo.png', 'image/png', 256398, 5);
             INSERT INTO message_attachment_join VALUES (26, 9);",
        )
        .unwrap();
        let reviewed = SentAttachment {
            path: PathBuf::from("photo.png"),
            mime_type: "image/png",
            size_bytes: 336_438,
        };
        let receipt = verdict(&conn, None, Some(&reviewed));
        assert_eq!(receipt.attachment_status, "sent");
        assert!(receipt.success, "{}", receipt.error.unwrap_or_default());
        assert_eq!(receipt.delivery_receipt, "delivered");
    }

    /// A live probe 200 ms after a real send saw the copy already parked in the
    /// store while is_sent was still 0, so a store path alone proves nothing. A
    /// transfer that has not finished stays pending.
    #[test]
    fn a_store_path_still_transferring_is_not_confirmed() {
        let conn = delivery_fixture();
        conn.execute_batch(
            "INSERT INTO message (ROWID, guid, date, text, is_from_me, error, is_sent, is_delivered, cache_has_attachments, service)
             VALUES (27, 'uploading', 0, '', 1, 0, 1, 0, 1, 'iMessage');
             INSERT INTO chat_message_join VALUES (3, 27);
             INSERT INTO attachment VALUES (10, '/Users/x/Library/Messages/Attachments/ab/cd/photo.png', 'image/png', 10, 2);
             INSERT INTO message_attachment_join VALUES (27, 10);",
        )
        .unwrap();
        let receipt = verdict(&conn, None, Some(&staged_photo()));
        assert_eq!(receipt.attachment_status, "pending");
        assert!(!receipt.success);
        assert_ne!(receipt.delivery_status, "confirmed");
    }

    /// Only iMessage records a peer receipt, so a short message must not promise
    /// one. The handoff itself is still a success.
    #[test]
    fn a_short_message_cannot_promise_a_receipt() {
        let conn = delivery_fixture();
        conn.execute_batch(
            "INSERT INTO message (ROWID, guid, date, text, is_from_me, error, is_sent, is_delivered, service)
             VALUES (28, 'sms', 0, 'hello', 1, 0, 1, 0, 'SMS');
             INSERT INTO chat_message_join VALUES (3, 28);",
        )
        .unwrap();
        let receipt = verdict(&conn, Some("hello"), None);
        assert!(receipt.success, "{}", receipt.error.unwrap_or_default());
        assert_eq!(receipt.delivery_receipt, "unavailable");
    }

    #[test]
    fn the_upload_window_grows_with_the_file() {
        assert_eq!(confirm_window(None), CONFIRM_TIMEOUT);
        let photo = SentAttachment {
            path: PathBuf::from("photo.png"),
            mime_type: "image/png",
            size_bytes: 10,
        };
        assert!(confirm_window(Some(&photo)) >= ATTACHMENT_CONFIRM_TIMEOUT);
        let video = SentAttachment {
            path: PathBuf::from("clip.mp4"),
            mime_type: "video/mp4",
            size_bytes: 3_900_000,
        };
        let window = confirm_window(Some(&video));
        assert!(window > ATTACHMENT_CONFIRM_TIMEOUT, "{window:?}");
        assert!(window < ATTACHMENT_CONFIRM_TIMEOUT_MAX, "{window:?}");
        let huge = SentAttachment {
            path: PathBuf::from("long.mov"),
            mime_type: "video/quicktime",
            size_bytes: 20_000_000,
        };
        assert_eq!(confirm_window(Some(&huge)), ATTACHMENT_CONFIRM_TIMEOUT_MAX);
    }

    /// One row can carry two attachments, one copied into the store and one left
    /// behind. Counting them as two matching rows reported the send as unknown,
    /// so the row's verdict is the worst of its attachments.
    #[test]
    fn one_row_with_a_failed_and_a_copied_file_fails_the_row() {
        let conn = delivery_fixture();
        conn.execute_batch(
            "INSERT INTO message (ROWID, guid, date, text, is_from_me, error, is_sent, cache_has_attachments, service)
             VALUES (29, 'pair', 0, '', 1, 0, 1, 1, 'iMessage');
             INSERT INTO chat_message_join VALUES (3, 29);
             INSERT INTO attachment VALUES (11, '/Users/x/Library/Messages/Attachments/ab/cd/photo.png', 'image/png', 10, 5);
             INSERT INTO attachment VALUES (12, '/tmp/photo.png', 'image/png', 10, 6);
             INSERT INTO message_attachment_join VALUES (29, 11);
             INSERT INTO message_attachment_join VALUES (29, 12);",
        )
        .unwrap();
        let receipt = verdict(&conn, None, Some(&staged_photo()));
        assert_eq!(receipt.attachment_status, "not_sent");
        assert!(!receipt.success);
        assert_eq!(receipt.message_row_ids, vec![29]);
    }

    #[test]
    fn a_child_that_does_not_answer_is_killed() {
        let child = Command::new("sleep")
            .arg("60")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let started = Instant::now();
        let error = write_and_wait(child, "", Duration::from_millis(200)).unwrap_err();
        assert!(error.contains("did not answer"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn validation_needs_text_or_an_attachment() {
        let error = validate(SendRequest {
            recipient: " ".into(),
            ..Default::default()
        })
        .unwrap_err();
        assert!(error.to_string().contains("recipient"));
        let error = validate(SendRequest {
            recipient: "+1".into(),
            text: Some("  ".into()),
            ..Default::default()
        })
        .unwrap_err();
        assert!(error.to_string().contains("text or attachment_path"));
        let ok = validate(SendRequest {
            recipient: " +1 ".into(),
            text: Some(" hi ".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            (ok.recipient.as_str(), ok.text.as_deref()),
            ("+1", Some("hi"))
        );
    }
}
