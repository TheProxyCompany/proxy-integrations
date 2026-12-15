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
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
static SEND_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

const TEXT_TO_CHAT: &str = "on run argv
tell application \"Messages\" to send (item 1 of argv) to chat id (item 2 of argv)
end run";
const TEXT_TO_PARTICIPANT: &str = "on run argv
tell application \"Messages\" to send (item 1 of argv) to participant (item 2 of argv) of 1st account whose service type is iMessage
end run";
const FILE_TO_CHAT: &str = "on run argv
set theFile to (POSIX file (item 1 of argv)) as alias
tell application \"Messages\" to send theFile to chat id (item 2 of argv)
end run";
const FILE_TO_PARTICIPANT: &str = "on run argv
set theFile to (POSIX file (item 1 of argv)) as alias
tell application \"Messages\" to send theFile to participant (item 2 of argv) of 1st account whose service type is iMessage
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
        match confirm(&conn, target, baseline, expect_text, expect_attachment) {
            Ok(rows) => finalize_receipt(&mut receipt, &rows, expect_text, expect_attachment),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachmentImport {
    None,
    Pending,
    Imported,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OutgoingRow {
    row_id: i64,
    attachment: AttachmentImport,
    error: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LegState {
    NotRequested,
    Confirmed,
    Failed,
    Unknown,
}

impl LegState {
    fn as_status(self) -> &'static str {
        match self {
            Self::NotRequested => "not_requested",
            Self::Confirmed => "sent",
            Self::Failed => "not_sent",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LegOutcomes {
    text: LegState,
    attachment: LegState,
}

fn leg_outcomes(rows: &[OutgoingRow], expect_text: bool, expect_attachment: bool) -> LegOutcomes {
    let text = if !expect_text {
        LegState::NotRequested
    } else if rows
        .iter()
        .any(|row| row.attachment == AttachmentImport::None && row.error == 0)
    {
        LegState::Confirmed
    } else if rows
        .iter()
        .any(|row| row.attachment == AttachmentImport::None && row.error != 0)
    {
        LegState::Failed
    } else {
        LegState::Unknown
    };
    let attachment = if !expect_attachment {
        LegState::NotRequested
    } else if rows
        .iter()
        .any(|row| row.attachment == AttachmentImport::Imported && row.error == 0)
    {
        LegState::Confirmed
    } else if rows
        .iter()
        .any(|row| row.attachment == AttachmentImport::Failed)
    {
        LegState::Failed
    } else {
        LegState::Unknown
    };
    LegOutcomes { text, attachment }
}

fn mark_unconfirmed(receipt: &mut SendReceipt, partial: bool) {
    receipt.success = false;
    receipt.delivery_status = "unconfirmed";
    receipt.status = if partial {
        "partial_failure"
    } else {
        "unconfirmed"
    };
    receipt.error = Some(format!(
        "Messages accepted the send, but delivery was not confirmed within {}s. Check Messages before sending again.",
        CONFIRM_TIMEOUT.as_secs()
    ));
}

fn finalize_receipt(
    receipt: &mut SendReceipt,
    rows: &[OutgoingRow],
    expect_text: bool,
    expect_attachment: bool,
) {
    receipt.message_row_ids = rows.iter().map(|row| row.row_id).collect();
    let outcomes = leg_outcomes(rows, expect_text, expect_attachment);
    receipt.text_status = outcomes.text.as_status();
    receipt.attachment_status = outcomes.attachment.as_status();

    let legs = [outcomes.text, outcomes.attachment];
    let any_confirmed = legs.contains(&LegState::Confirmed);
    let any_failed = legs.contains(&LegState::Failed);
    let any_unknown = legs.contains(&LegState::Unknown);

    if any_confirmed && !any_failed && !any_unknown {
        receipt.success = true;
        receipt.status = "sent";
        receipt.delivery_status = "confirmed";
    } else if !any_failed {
        mark_unconfirmed(receipt, any_confirmed);
    } else {
        receipt.success = false;
        receipt.delivery_status = "unconfirmed";
        receipt.status = if any_confirmed {
            "partial_failure"
        } else if any_unknown {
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

/// Reads chat.db until the outgoing rows for this send (including a real
/// attachment row when an attachment was sent) appear in the target chat, a
/// send error is recorded, or the confirmation window closes.
fn confirm(
    conn: &Connection,
    target: &Target,
    baseline: i64,
    expect_text: bool,
    expect_attachment: bool,
) -> Result<Vec<OutgoingRow>, MessagesError> {
    let deadline = Instant::now() + CONFIRM_TIMEOUT;
    loop {
        let rows = outgoing_row_details_since(conn, target, baseline)?;
        let outcomes = leg_outcomes(&rows, expect_text, expect_attachment);
        if (outcomes.text != LegState::Unknown && outcomes.attachment != LegState::Unknown)
            || Instant::now() >= deadline
        {
            return Ok(rows);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

macro_rules! attachment_import_case {
    () => {
        "CASE
            WHEN COALESCE(m.cache_has_attachments, 0) = 0 THEN 0
            WHEN COALESCE(m.error, 0) != 0 OR EXISTS (
                SELECT 1 FROM message_attachment_join maj
                JOIN attachment a ON a.ROWID = maj.attachment_id
                WHERE maj.message_id = m.ROWID AND COALESCE(a.transfer_state, 0) = 6
            ) THEN 3
            WHEN EXISTS (
                SELECT 1 FROM message_attachment_join maj
                JOIN attachment a ON a.ROWID = maj.attachment_id
                WHERE maj.message_id = m.ROWID
                  AND COALESCE(a.transfer_state, 0) != 6
                  AND a.filename LIKE '%/Library/Messages/Attachments/%'
            ) THEN 2
            ELSE 1
        END"
    };
}

fn outgoing_row_details_since(
    conn: &Connection,
    target: &Target,
    baseline: i64,
) -> Result<Vec<OutgoingRow>, MessagesError> {
    let (sql, value) = match target {
        Target::Chat { row_id, .. } => (
            concat!(
                "SELECT m.ROWID, ",
                attachment_import_case!(),
                ", COALESCE(m.error, 0)
                 FROM message m
                 JOIN chat_message_join j ON j.message_id = m.ROWID
                 WHERE m.is_from_me = 1 AND m.ROWID > ?1 AND j.chat_id = ?2
                 ORDER BY m.ROWID"
            ),
            rusqlite::types::Value::Integer(*row_id),
        ),
        Target::Participant(handle) => (
            concat!(
                "SELECT DISTINCT m.ROWID, ",
                attachment_import_case!(),
                ", COALESCE(m.error, 0)
                 FROM message m
                 JOIN chat_message_join j ON j.message_id = m.ROWID
                 JOIN chat_handle_join chj ON chj.chat_id = j.chat_id
                 JOIN handle h ON h.ROWID = chj.handle_id
                 WHERE m.is_from_me = 1 AND m.ROWID > ?1 AND LOWER(h.id) = LOWER(?2)
                 ORDER BY m.ROWID"
            ),
            rusqlite::types::Value::Text(handle.clone()),
        ),
    };
    let mut statement = conn.prepare(sql)?;
    let rows = statement
        .query_map(params![baseline, value], |row| {
            let attachment = match row.get::<_, i64>(1)? {
                0 => AttachmentImport::None,
                1 => AttachmentImport::Pending,
                2 => AttachmentImport::Imported,
                _ => AttachmentImport::Failed,
            };
            Ok(OutgoingRow {
                row_id: row.get::<_, i64>(0)?,
                attachment,
                error: row.get::<_, i64>(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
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
