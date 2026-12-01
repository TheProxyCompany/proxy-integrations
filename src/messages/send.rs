//! Sends through Messages.app. The chat is resolved in chat.db, Messages.app
//! is asked over `osascript` with the text and target as argv, and chat.db is
//! read again to confirm the outgoing row landed in that chat.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::{MessagesError, MessagesStore};

const MAX_TEXT_CHARS: usize = 10_000;
const MAX_ATTACHMENT_BYTES: u64 = 20_000_000;
const OSASCRIPT_TIMEOUT: Duration = Duration::from_secs(20);
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const STAGING_PREFIX: &str = "proxy-message-";
const STAGING_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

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
    /// `sent`, `not_sent`, `partial_failure` or `unconfirmed`.
    pub status: &'static str,
    /// `sent`, `not_requested`, `not_sent` or `unknown`.
    pub text_status: &'static str,
    pub attachment_status: &'static str,
    /// `confirmed` when the outgoing row was read back from chat.db.
    pub delivery_status: &'static str,
    pub message_row_ids: Vec<i64>,
    pub retry_safe: bool,
    pub attachment: Option<SentAttachment>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Chat { row_id: i64, guid: String },
    Participant(String),
}

#[derive(Debug)]
struct Validated {
    recipient: String,
    text: Option<String>,
    attachment: Option<(PathBuf, &'static str, u64)>,
}

impl MessagesStore {
    pub fn send(&self, request: SendRequest) -> Result<SendReceipt, MessagesError> {
        let request = validate(request)?;
        let conn = self.open()?;
        let target = resolve_target(&conn, &request.recipient)?;
        let chat_guid = match &target {
            Target::Chat { guid, .. } => Some(guid.clone()),
            Target::Participant(_) => None,
        };
        let mut receipt = SendReceipt {
            success: false,
            recipient: request.recipient.clone(),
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
            attachment: request
                .attachment
                .as_ref()
                .map(|(path, mime_type, size_bytes)| SentAttachment {
                    path: path.clone(),
                    mime_type,
                    size_bytes: *size_bytes,
                }),
            error: None,
        };

        let baseline = latest_message_row_id(&conn)?;
        if let Some(text) = &request.text {
            let script = match target {
                Target::Chat { .. } => TEXT_TO_CHAT,
                Target::Participant(_) => TEXT_TO_PARTICIPANT,
            };
            if let Err(error) = send_with_messages(script, text, &target) {
                receipt.text_status = "unknown";
                receipt.error = Some(error);
                return Ok(receipt);
            }
            receipt.text_status = "sent";
        }
        if let Some((path, mime_type, _)) = &request.attachment {
            let staged = match stage(path, mime_type) {
                Ok(staged) => staged,
                Err(error) => {
                    receipt.status = if receipt.text_status == "sent" {
                        "partial_failure"
                    } else {
                        "not_sent"
                    };
                    receipt.error = Some(error.to_string());
                    return Ok(receipt);
                }
            };
            let script = match target {
                Target::Chat { .. } => FILE_TO_CHAT,
                Target::Participant(_) => FILE_TO_PARTICIPANT,
            };
            if let Err(error) = send_with_messages(script, &staged.to_string_lossy(), &target) {
                receipt.attachment_status = "unknown";
                receipt.status = if receipt.text_status == "sent" {
                    "partial_failure"
                } else {
                    "not_sent"
                };
                receipt.error = Some(error);
                return Ok(receipt);
            }
            receipt.attachment_status = "sent";
        }

        let expect_text = request.text.is_some();
        let expect_attachment = request.attachment.is_some();
        let expected = usize::from(expect_text) + usize::from(expect_attachment);
        let rows = confirm(&conn, &target, baseline, expected, expect_attachment)?;
        finalize_receipt(&mut receipt, &rows, expect_text, expect_attachment);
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

/// The file must be a regular local JPEG, PNG, GIF, MP4 or MOV whose header
/// matches its extension. Messages.app checks the media again when it imports.
fn validate_attachment(path: &Path) -> Result<(PathBuf, &'static str, u64), MessagesError> {
    let invalid =
        |message: &str| MessagesError::InvalidArgument(format!("attachment_path {message}"));
    if !path.is_absolute() {
        return Err(invalid("must be an absolute local file path"));
    }
    let sensitive = [".ssh", ".aws", ".azure", ".gnupg", ".kube", "keychains"];
    let hidden_file = path
        .file_name()
        .map(|name| name.to_string_lossy().starts_with('.'))
        .unwrap_or(true);
    if hidden_file
        || path.components().any(|component| {
            sensitive.contains(
                &component
                    .as_os_str()
                    .to_string_lossy()
                    .to_lowercase()
                    .as_str(),
            )
        })
        || path.starts_with("/etc")
        || path.starts_with("/private/etc")
    {
        return Err(invalid("must not name a hidden or credential file"));
    }
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|_| invalid("must be an existing readable file"))?;
    if !metadata.is_file() {
        return Err(invalid(
            "must be a regular file, not a symlink or directory",
        ));
    }
    let size = metadata.len();
    if size == 0 || size > MAX_ATTACHMENT_BYTES {
        return Err(invalid(&format!(
            "must contain 1...{MAX_ATTACHMENT_BYTES} bytes"
        )));
    }
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let mut header = [0u8; 12];
    let read = std::fs::File::open(path)
        .and_then(|mut file| file.read(&mut header))
        .map_err(|_| invalid("must be readable"))?;
    let header = &header[..read];
    let mime_type = match extension.as_str() {
        "jpg" | "jpeg" | "png" if header.starts_with(&[0xFF, 0xD8, 0xFF]) => "image/jpeg",
        "png" | "jpg" | "jpeg" if header.starts_with(&[0x89, b'P', b'N', b'G']) => "image/png",
        "gif" if header.starts_with(b"GIF8") => "image/gif",
        "mp4" if header.len() >= 8 && &header[4..8] == b"ftyp" => "video/mp4",
        "mov" if header.len() >= 8 && &header[4..8] == b"ftyp" => "video/quicktime",
        _ => {
            return Err(invalid(
                "must be a JPEG, PNG, GIF, MP4 or MOV whose contents match its extension",
            ))
        }
    };
    Ok((path.to_path_buf(), mime_type, size))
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

fn send_with_messages(script: &str, payload: &str, target: &Target) -> Result<(), String> {
    let address = match target {
        Target::Chat { guid, .. } => guid.as_str(),
        Target::Participant(handle) => handle.as_str(),
    };
    match run_osascript(script, payload, address) {
        Err(error) if error.contains("-1728") => {
            if let Target::Chat { guid, .. } = target {
                // Messages.app sometimes lists a group chat with the other polarity.
                let flipped = flip_polarity(guid);
                if flipped != *guid {
                    return run_osascript(script, payload, &flipped);
                }
            }
            Err(error)
        }
        result => result,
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
struct OutgoingRow {
    row_id: i64,
    has_attachment: bool,
    error: i64,
}

fn finalize_receipt(
    receipt: &mut SendReceipt,
    rows: &[OutgoingRow],
    expect_text: bool,
    expect_attachment: bool,
) {
    let expected = usize::from(expect_text) + usize::from(expect_attachment);
    receipt.message_row_ids = rows.iter().map(|row| row.row_id).collect();
    let attachment_confirmed =
        !expect_attachment || rows.iter().any(|row| row.has_attachment && row.error == 0);
    let text_row_ok = rows.iter().any(|row| !row.has_attachment && row.error == 0);

    if rows.len() >= expected && attachment_confirmed && rows.iter().all(|row| row.error == 0) {
        receipt.success = true;
        receipt.status = "sent";
        receipt.delivery_status = "confirmed";
    } else if expect_attachment && !attachment_confirmed {
        receipt.success = false;
        receipt.delivery_status = "unconfirmed";
        if rows.len() >= expected {
            receipt.attachment_status = "not_sent";
            receipt.status = if expect_text && text_row_ok {
                "partial_failure"
            } else {
                "not_sent"
            };
            receipt.error = Some(
                "Messages wrote an outgoing row without an attached file (cache_has_attachments=0 or no attachment row); macOS Messages likely dropped the attachment".into(),
            );
        } else {
            receipt.attachment_status = "unknown";
            receipt.status = if expect_text && text_row_ok {
                "partial_failure"
            } else {
                "unconfirmed"
            };
            receipt.error = Some(format!(
                "Messages accepted the send but no confirmed attachment row appeared in chat.db within {}s ({} of {} outgoing rows seen)",
                CONFIRM_TIMEOUT.as_secs(),
                rows.len(),
                expected
            ));
        }
    } else if rows.len() >= expected {
        receipt.success = false;
        receipt.delivery_status = "unconfirmed";
        if expect_text {
            receipt.text_status = "not_sent";
        }
        receipt.status = "not_sent";
        receipt.error =
            Some("Messages recorded a send error on the outgoing row in chat.db".into());
    } else {
        receipt.success = false;
        receipt.delivery_status = "unconfirmed";
        receipt.status = "unconfirmed";
        receipt.error = Some(format!(
            "Messages accepted the send but {} of {} outgoing rows appeared in chat.db within {}s",
            receipt.message_row_ids.len(),
            expected,
            CONFIRM_TIMEOUT.as_secs()
        ));
    }
}

fn staged_file_name(path: &Path, mime_type: &str) -> PathBuf {
    let file_name = PathBuf::from(path.file_name().unwrap_or_default());
    let ext = file_name
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    match (mime_type, ext.as_str()) {
        ("image/jpeg", "png") => file_name.with_extension("jpg"),
        ("image/png", "jpg" | "jpeg") => file_name.with_extension("png"),
        _ => file_name,
    }
}

/// Candidate staging roots that macOS `Messages.app` can read inside its App
/// Sandbox (`com.apple.security.app-sandbox`), in preference order:
/// 1. `~/Library/Messages/.proxy-staging` (covered by `Messages.app`'s
///    `home-relative-path.read-write` entitlement for `/Library/Messages/` and
///    outside `Attachments/`, so Messages copies the file into its own UUID
///    store and later pruning never breaks history).
/// 2. `~/Library/Containers/com.apple.MobileSMS/Data/tmp/proxy-message-staging`
///    (Messages' own container tmp directory).
/// 3. `~/Pictures/.proxy-message-staging` (hidden alias-accessible fallback
///    when neither Messages container directory is writable).
///
/// Never falls back to `/tmp` or `std::env::temp_dir()`, which `Messages.app`
/// and `imagent` reject with `error=34` / `transfer_state=6` or silently drop.
fn staging_root_candidates(home: &Path) -> [PathBuf; 3] {
    [
        home.join("Library").join("Messages").join(".proxy-staging"),
        home.join("Library")
            .join("Containers")
            .join("com.apple.MobileSMS")
            .join("Data")
            .join("tmp")
            .join("proxy-message-staging"),
        home.join("Pictures").join(".proxy-message-staging"),
    ]
}

fn ensure_staging_root() -> Result<PathBuf, std::io::Error> {
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "HOME is unset; cannot locate a Messages-readable attachment staging directory",
        )
    })?;
    let mut last_error = None;
    for candidate in staging_root_candidates(&home) {
        match std::fs::create_dir_all(&candidate) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(
                        &candidate,
                        std::fs::Permissions::from_mode(0o700),
                    );
                }
                return Ok(candidate);
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "no Messages-readable attachment staging directory is writable",
        )
    }))
}

/// Messages.app imports an attachment asynchronously after `osascript` returns,
/// and its App Sandbox blocks `/tmp` and `/var/folders/.../T/`. Copy the file
/// into a private folder under `~/Library/Messages/.proxy-staging` (natively
/// entitled in `Messages.app` and outside `Attachments/` so Messages copies it
/// into its own UUID store). Copies older than a day are removed on the next
/// send.
fn stage(path: &Path, mime_type: &str) -> Result<PathBuf, std::io::Error> {
    let root = ensure_staging_root()?;
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let is_ours = name.to_string_lossy().starts_with(STAGING_PREFIX);
            let expired = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .map(|modified| modified.elapsed().unwrap_or_default() > STAGING_RETENTION)
                .unwrap_or(false);
            if is_ours && expired {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let directory = root.join(format!(
        "{STAGING_PREFIX}{}-{stamp}-{seq}",
        std::process::id()
    ));
    std::fs::create_dir(&directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
    }
    let file = directory.join(staged_file_name(path, mime_type));
    std::fs::copy(path, &file)?;
    Ok(file)
}

fn latest_message_row_id(conn: &Connection) -> Result<i64, MessagesError> {
    Ok(
        conn.query_row("SELECT COALESCE(MAX(ROWID), 0) FROM message", [], |row| {
            row.get(0)
        })?,
    )
}

fn has_table(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND LOWER(name) = LOWER(?1) LIMIT 1",
        params![table],
        |_| Ok(()),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

/// Reads chat.db until the outgoing rows for this send (including a real
/// attachment row when an attachment was sent) appear in the target chat, or
/// the confirmation window closes.
fn confirm(
    conn: &Connection,
    target: &Target,
    baseline: i64,
    expected: usize,
    expect_attachment: bool,
) -> Result<Vec<OutgoingRow>, MessagesError> {
    let deadline = Instant::now() + CONFIRM_TIMEOUT;
    loop {
        let rows = outgoing_row_details_since(conn, target, baseline)?;
        let attachment_ready =
            !expect_attachment || rows.iter().any(|row| row.has_attachment && row.error == 0);
        if (rows.len() >= expected && attachment_ready) || Instant::now() >= deadline {
            return Ok(rows);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn outgoing_row_details_since(
    conn: &Connection,
    target: &Target,
    baseline: i64,
) -> Result<Vec<OutgoingRow>, MessagesError> {
    let has_cache_flag = super::has_column(conn, "message", "cache_has_attachments");
    let has_error_col = super::has_column(conn, "message", "error");
    let has_attachment_tables =
        has_table(conn, "message_attachment_join") && has_table(conn, "attachment");
    let has_transfer_state =
        has_attachment_tables && super::has_column(conn, "attachment", "transfer_state");

    let attachment_exists = if has_transfer_state {
        "EXISTS (\
            SELECT 1 FROM message_attachment_join maj \
            JOIN attachment a ON a.ROWID = maj.attachment_id \
            WHERE maj.message_id = m.ROWID AND COALESCE(a.transfer_state, 0) != 6\
        )"
    } else {
        "EXISTS (\
            SELECT 1 FROM message_attachment_join maj \
            JOIN attachment a ON a.ROWID = maj.attachment_id \
            WHERE maj.message_id = m.ROWID\
        )"
    };
    let has_attachment_expr = match (has_cache_flag, has_attachment_tables) {
        (true, true) => {
            format!("(COALESCE(m.cache_has_attachments, 0) != 0 AND {attachment_exists})")
        }
        (true, false) => "(COALESCE(m.cache_has_attachments, 0) != 0)".to_string(),
        (false, true) => attachment_exists.to_string(),
        (false, false) => "0".to_string(),
    };
    let error_expr = if has_error_col {
        "COALESCE(m.error, 0)"
    } else {
        "0"
    };

    let (sql, value) = match target {
        Target::Chat { row_id, .. } => (
            format!(
                "SELECT m.ROWID, {has_attachment_expr}, {error_expr} FROM message m
                 JOIN chat_message_join j ON j.message_id = m.ROWID
                 WHERE m.is_from_me = 1 AND m.ROWID > ?1 AND j.chat_id = ?2
                 ORDER BY m.ROWID"
            ),
            rusqlite::types::Value::Integer(*row_id),
        ),
        Target::Participant(handle) => (
            format!(
                "SELECT DISTINCT m.ROWID, {has_attachment_expr}, {error_expr} FROM message m
                 JOIN chat_message_join j ON j.message_id = m.ROWID
                 JOIN chat_handle_join chj ON chj.chat_id = j.chat_id
                 JOIN handle h ON h.ROWID = chj.handle_id
                 WHERE m.is_from_me = 1 AND m.ROWID > ?1 AND LOWER(h.id) = LOWER(?2)
                 ORDER BY m.ROWID"
            ),
            rusqlite::types::Value::Text(handle.clone()),
        ),
    };
    let mut statement = conn.prepare(&sql)?;
    let rows = statement
        .query_map(params![baseline, value], |row| {
            Ok(OutgoingRow {
                row_id: row.get::<_, i64>(0)?,
                has_attachment: row.get::<_, i64>(1)? != 0,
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
            CREATE TABLE message (ROWID INTEGER PRIMARY KEY, guid TEXT, date INTEGER, text TEXT, is_from_me INTEGER, handle_id INTEGER);
            CREATE TABLE chat_message_join (chat_id INTEGER, message_id INTEGER);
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
            "INSERT INTO message VALUES (10, 'old', 0, 'before', 1, NULL);
             INSERT INTO chat_message_join VALUES (2, 10);
             INSERT INTO message VALUES (11, 'theirs', 0, 'inbound', 0, 1);
             INSERT INTO chat_message_join VALUES (2, 11);
             INSERT INTO message VALUES (12, 'ghost', 0, '', 1, NULL);
             INSERT INTO message VALUES (13, 'mine', 0, 'sent', 1, NULL);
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

    #[test]
    fn attachments_must_be_media_whose_header_matches_the_extension() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("shot.png");
        std::fs::write(&png, [0x89, b'P', b'N', b'G', 0, 0]).unwrap();
        assert_eq!(validate_attachment(&png).unwrap().1, "image/png");
        let fake = dir.path().join("shot.jpg");
        std::fs::write(&fake, b"not a jpeg").unwrap();
        assert!(validate_attachment(&fake).is_err());
        let link = dir.path().join("link.png");
        std::os::unix::fs::symlink(&png, &link).unwrap();
        assert!(validate_attachment(&link).is_err());
        assert!(validate_attachment(Path::new("relative.png")).is_err());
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

    fn attachment_fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE chat (ROWID INTEGER PRIMARY KEY, guid TEXT, chat_identifier TEXT, room_name TEXT, display_name TEXT, service_name TEXT);
            CREATE TABLE handle (ROWID INTEGER PRIMARY KEY, id TEXT, service TEXT);
            CREATE TABLE chat_handle_join (chat_id INTEGER, handle_id INTEGER);
            CREATE TABLE message (ROWID INTEGER PRIMARY KEY, guid TEXT, date INTEGER, text TEXT, is_from_me INTEGER, handle_id INTEGER, cache_has_attachments INTEGER DEFAULT 0, error INTEGER DEFAULT 0);
            CREATE TABLE chat_message_join (chat_id INTEGER, message_id INTEGER);
            CREATE TABLE attachment (ROWID INTEGER PRIMARY KEY, filename TEXT, mime_type TEXT, total_bytes INTEGER);
            CREATE TABLE message_attachment_join (message_id INTEGER, attachment_id INTEGER);
            INSERT INTO chat VALUES (2, 'any;+;chat85437876530692212', 'chat85437876530692212', 'chat85437876530692212', 'Proxy HV', 'iMessage');
            "#,
        )
        .unwrap();
        conn
    }

    fn base_receipt(expect_text: bool, expect_attachment: bool) -> SendReceipt {
        SendReceipt {
            success: false,
            recipient: "chat85437876530692212".into(),
            chat_guid: Some("any;+;chat85437876530692212".into()),
            transport: "Messages",
            status: "not_sent",
            text_status: if expect_text { "sent" } else { "not_requested" },
            attachment_status: if expect_attachment {
                "sent"
            } else {
                "not_requested"
            },
            delivery_status: "unconfirmed",
            message_row_ids: Vec::new(),
            retry_safe: false,
            attachment: None,
            error: None,
        }
    }

    #[test]
    fn dropped_attachment_row_is_never_confirmed_as_sent() {
        let conn = attachment_fixture();
        conn.execute_batch(
            "INSERT INTO message VALUES (20, 'dropped', 0, '\u{FFFC}', 1, NULL, 0, 0);
             INSERT INTO chat_message_join VALUES (2, 20);
             INSERT INTO message VALUES (21, 'flag-only', 0, '\u{FFFC}', 1, NULL, 1, 0);
             INSERT INTO chat_message_join VALUES (2, 21);",
        )
        .unwrap();
        let target = Target::Chat {
            row_id: 2,
            guid: "any;+;chat85437876530692212".into(),
        };
        let rows = outgoing_row_details_since(&conn, &target, 19).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| !row.has_attachment));

        let mut image_only = base_receipt(false, true);
        finalize_receipt(&mut image_only, &rows[..1], false, true);
        assert!(!image_only.success);
        assert_eq!(image_only.status, "not_sent");
        assert_eq!(image_only.attachment_status, "not_sent");
        assert_eq!(image_only.delivery_status, "unconfirmed");
        assert!(image_only
            .error
            .as_deref()
            .unwrap()
            .contains("cache_has_attachments=0"));

        let mut text_and_dropped_image = base_receipt(true, true);
        finalize_receipt(
            &mut text_and_dropped_image,
            &[
                OutgoingRow {
                    row_id: 19,
                    has_attachment: false,
                    error: 0,
                },
                rows[0],
            ],
            true,
            true,
        );
        assert!(!text_and_dropped_image.success);
        assert_eq!(text_and_dropped_image.status, "partial_failure");
        assert_eq!(text_and_dropped_image.text_status, "sent");
        assert_eq!(text_and_dropped_image.attachment_status, "not_sent");
        assert_eq!(text_and_dropped_image.delivery_status, "unconfirmed");
    }

    #[test]
    fn real_attachment_row_confirms_delivery() {
        let conn = attachment_fixture();
        conn.execute_batch(
            "INSERT INTO message VALUES (30, 'caption', 0, 'render 1/6', 1, NULL, 0, 0);
             INSERT INTO chat_message_join VALUES (2, 30);
             INSERT INTO message VALUES (31, 'img', 0, '\u{FFFC}', 1, NULL, 1, 0);
             INSERT INTO chat_message_join VALUES (2, 31);
             INSERT INTO attachment VALUES (100, '~/Library/Messages/Attachments/a.png', 'image/png', 1234);
             INSERT INTO message_attachment_join VALUES (31, 100);",
        )
        .unwrap();
        let target = Target::Chat {
            row_id: 2,
            guid: "any;+;chat85437876530692212".into(),
        };
        let rows = outgoing_row_details_since(&conn, &target, 29).unwrap();
        assert_eq!(
            rows,
            vec![
                OutgoingRow {
                    row_id: 30,
                    has_attachment: false,
                    error: 0,
                },
                OutgoingRow {
                    row_id: 31,
                    has_attachment: true,
                    error: 0,
                },
            ]
        );
        let mut receipt = base_receipt(true, true);
        finalize_receipt(&mut receipt, &rows, true, true);
        assert!(receipt.success);
        assert_eq!(receipt.status, "sent");
        assert_eq!(receipt.text_status, "sent");
        assert_eq!(receipt.attachment_status, "sent");
        assert_eq!(receipt.delivery_status, "confirmed");
        assert_eq!(receipt.message_row_ids, vec![30, 31]);
    }

    #[test]
    fn staged_file_name_normalizes_mismatched_image_extension() {
        assert_eq!(
            staged_file_name(Path::new("/tmp/render.png"), "image/jpeg"),
            PathBuf::from("render.jpg")
        );
        assert_eq!(
            staged_file_name(Path::new("/tmp/render.jpg"), "image/png"),
            PathBuf::from("render.png")
        );
        assert_eq!(
            staged_file_name(Path::new("/tmp/render.png"), "image/png"),
            PathBuf::from("render.png")
        );
    }

    #[test]
    fn staging_candidates_prefer_messages_entitled_dirs_and_never_use_tmp() {
        let home = Path::new("/Users/tester");
        let candidates = staging_root_candidates(home);
        assert_eq!(
            candidates[0],
            PathBuf::from("/Users/tester/Library/Messages/.proxy-staging")
        );
        assert_eq!(
            candidates[1],
            PathBuf::from(
                "/Users/tester/Library/Containers/com.apple.MobileSMS/Data/tmp/proxy-message-staging"
            )
        );
        assert_eq!(
            candidates[2],
            PathBuf::from("/Users/tester/Pictures/.proxy-message-staging")
        );
        for candidate in &candidates {
            assert!(!candidate.starts_with("/tmp"));
            assert!(!candidate.starts_with("/private/tmp"));
            assert!(!candidate.starts_with(std::env::temp_dir()));
        }
    }

    #[test]
    fn failed_transfer_state_6_is_never_confirmed_as_sent() {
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
            INSERT INTO message VALUES (40, 'sandbox-failed', 0, '\u{FFFC}', 1, NULL, 1, 34);
            INSERT INTO chat_message_join VALUES (2, 40);
            INSERT INTO attachment VALUES (200, '/tmp/blocked.png', 'image/png', 1234, 6);
            INSERT INTO message_attachment_join VALUES (40, 200);
            "#,
        )
        .unwrap();
        let target = Target::Chat {
            row_id: 2,
            guid: "any;+;chat85437876530692212".into(),
        };
        let rows = outgoing_row_details_since(&conn, &target, 39).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].has_attachment);
        assert_eq!(rows[0].error, 34);

        let mut receipt = base_receipt(false, true);
        finalize_receipt(&mut receipt, &rows, false, true);
        assert!(!receipt.success);
        assert_eq!(receipt.status, "not_sent");
        assert_eq!(receipt.attachment_status, "not_sent");
    }

    #[test]
    fn attachment_scripts_coerce_alias_outside_messages_tell_block() {
        for script in [FILE_TO_CHAT, FILE_TO_PARTICIPANT] {
            let alias_pos = script.find("as alias").expect("alias coercion missing");
            let tell_pos = script
                .find("tell application \"Messages\"")
                .expect("Messages tell block missing");
            assert!(alias_pos < tell_pos);
        }
    }
}
