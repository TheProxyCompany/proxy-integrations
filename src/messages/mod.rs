use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use chrono::{DateTime, TimeZone, Utc};
use rusqlite::functions::FunctionFlags;
use rusqlite::types::{Value as SqlValue, ValueRef as SqlValueRef};
use rusqlite::{params, params_from_iter, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub(crate) mod open_gate;
pub use open_gate::OpenGate;
mod queries;
use queries::{attachment_by_id, participants_by_chat, query_messages, search_candidates};
mod attachment;
mod send;
pub use send::{ReviewedMessage, SendReceipt, SendRequest, SentAttachment};

const APPLE_EPOCH_UNIX_SECONDS: i64 = 978_307_200;
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
const SEARCH_CANDIDATE_PAGE: usize = 500;
const MAX_INLINE_ATTACHMENT_BYTES: usize = 5_000_000;
const MENTION_KEY: &[u8] = b"__kIMMentionConfirmedMention";

#[derive(Debug, Error)]
pub enum MessagesError {
    #[error("The Messages or Contacts store did not respond within 3 seconds. A macOS permissions service (tccd) or a pending system prompt may be delaying access. Try again shortly.")]
    StoreTimedOut,
    #[error("Could not start the Messages access worker: {0}")]
    Worker(std::io::Error),
    #[error("Messages database not found at {0}")]
    DatabaseNotFound(PathBuf),
    #[error("HOME is not available")]
    HomeUnavailable,
    #[error("invalid Messages query: {0}")]
    InvalidArgument(String),
    #[error("Messages database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("attachment file error: {0}")]
    AttachmentIo(#[from] std::io::Error),
}

#[derive(Debug, Clone)]
pub struct MessagesStore {
    path: PathBuf,
    address_book_roots: Vec<PathBuf>,
    address_book_paths: Vec<PathBuf>,
    extra_contacts: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccessReport {
    pub path: PathBuf,
    pub readable: bool,
    pub chat_count: u64,
    pub message_count: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParticipantInfo {
    pub handle: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatSummary {
    pub row_id: i64,
    pub guid: String,
    pub identifier: Option<String>,
    pub display_name: Option<String>,
    #[serde(default)]
    pub is_group: bool,
    pub service: Option<String>,
    pub participants: Vec<String>,
    pub participant_names: Vec<ParticipantInfo>,
    pub latest_at: Option<String>,
    pub message_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Reaction {
    pub target_guid: String,
    pub kind: String,
    pub removed: bool,
    pub emoji: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppliedReaction {
    pub kind: String,
    pub emoji: Option<String>,
    pub sender: Option<String>,
    pub sender_name: Option<String>,
    pub is_from_me: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReplySummary {
    pub row_id: i64,
    pub guid: String,
    pub sender: Option<String>,
    pub sender_name: Option<String>,
    #[serde(default)]
    pub is_from_me: bool,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Mention {
    pub handle: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Attachment {
    pub id: i64,
    pub message_id: i64,
    pub filename: Option<String>,
    pub path: Option<PathBuf>,
    pub mime_type: Option<String>,
    pub uti: Option<String>,
    pub size_bytes: u64,
    pub exists: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MessageRecord {
    pub row_id: i64,
    pub guid: String,
    pub chat_guid: String,
    pub chat_identifier: Option<String>,
    pub chat_display_name: Option<String>,
    #[serde(default)]
    pub is_group: bool,
    pub sender: Option<String>,
    pub sender_name: Option<String>,
    pub service: Option<String>,
    pub is_from_me: bool,
    pub sent_at: Option<String>,
    pub subject: Option<String>,
    pub text: String,
    pub reply_to_guid: Option<String>,
    pub reply_to: Option<ReplySummary>,
    pub mentions: Vec<Mention>,
    pub reaction: Option<Reaction>,
    pub reactions: Vec<AppliedReaction>,
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageQuery {
    pub chat: Option<String>,
    pub handle: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub limit: usize,
    pub offset: usize,
}

impl Default for MessageQuery {
    fn default() -> Self {
        Self {
            chat: None,
            handle: None,
            since: None,
            until: None,
            limit: DEFAULT_LIMIT,
            offset: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AttachmentContent {
    pub attachment: Attachment,
    pub base64: Option<String>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Default)]
struct ContactMap {
    by_key: HashMap<String, String>,
}

impl ContactMap {
    fn insert(&mut self, handle: &str, name: &str) {
        let Some(clean_name) = normalized(Some(name)) else {
            return;
        };
        for key in contact_lookup_keys(handle) {
            self.by_key
                .entry(key)
                .or_insert_with(|| clean_name.to_string());
        }
    }

    fn insert_override(&mut self, handle: &str, name: &str) {
        let Some(clean_name) = normalized(Some(name)) else {
            return;
        };
        for key in contact_lookup_keys(handle) {
            self.by_key.insert(key, clean_name.to_string());
        }
    }

    fn resolve(&self, handle: &str) -> Option<String> {
        for key in contact_lookup_keys(handle) {
            if let Some(name) = self.by_key.get(&key) {
                return Some(name.clone());
            }
        }
        None
    }
}

impl MessagesStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let address_book_roots = path
            .parent()
            .map(Path::to_owned)
            .into_iter()
            .chain(std::env::var_os("HOME").map(PathBuf::from))
            .collect();
        Self {
            path,
            address_book_roots,
            address_book_paths: Vec::new(),
            extra_contacts: HashMap::new(),
        }
    }

    pub fn default_for_current_user() -> Result<Self, MessagesError> {
        let home = std::env::var_os("HOME").ok_or(MessagesError::HomeUnavailable)?;
        let home_path = PathBuf::from(home);
        Ok(Self {
            path: home_path.join("Library/Messages/chat.db"),
            address_book_roots: vec![home_path],
            address_book_paths: Vec::new(),
            extra_contacts: HashMap::new(),
        })
    }

    pub fn with_address_book_paths(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.address_book_roots.clear();
        self.address_book_paths = paths.into_iter().collect();
        self
    }

    pub fn with_contacts(mut self, contacts: impl IntoIterator<Item = (String, String)>) -> Self {
        for (handle, name) in contacts {
            self.extra_contacts.insert(handle, name);
        }
        self
    }

    pub fn insert_contact(&mut self, handle: impl Into<String>, name: impl Into<String>) {
        self.extra_contacts.insert(handle.into(), name.into());
    }

    pub fn resolve_contact_name(&self, handle: &str) -> Option<String> {
        self.load_contacts().ok()?.resolve(handle)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn check_access(&self) -> Result<AccessReport, MessagesError> {
        let conn = match self.open() {
            Ok(conn) => conn,
            Err(MessagesError::DatabaseNotFound(_)) => {
                return Ok(AccessReport {
                    path: self.path.clone(),
                    readable: false,
                    chat_count: 0,
                    message_count: 0,
                    error: Some("Messages history has not been created on this Mac".to_string()),
                });
            }
            Err(MessagesError::Database(error))
                if matches!(
                    error.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::CannotOpen | rusqlite::ErrorCode::PermissionDenied)
                ) =>
            {
                return Ok(AccessReport {
                    path: self.path.clone(),
                    readable: false,
                    chat_count: 0,
                    message_count: 0,
                    error: Some(format!(
                        "Give Proxy Full Disk Access in System Settings > Privacy & Security > Full Disk Access, then restart Proxy ({error})"
                    )),
                });
            }
            Err(error) => return Err(error),
        };
        let chat_count = conn
            .query_row("SELECT COUNT(*) FROM chat", [], |row| row.get::<_, i64>(0))?
            .max(0) as u64;
        let message_count = conn
            .query_row("SELECT COUNT(*) FROM message", [], |row| {
                row.get::<_, i64>(0)
            })?
            .max(0) as u64;
        Ok(AccessReport {
            path: self.path.clone(),
            readable: true,
            chat_count,
            message_count,
            error: None,
        })
    }

    pub fn chats(&self, limit: usize, offset: usize) -> Result<Vec<ChatSummary>, MessagesError> {
        let conn = self.open()?;
        let contacts = self.load_contacts()?;
        let limit = bounded_limit(limit);
        let mut statement = conn.prepare(
            r#"SELECT c.ROWID,
                      COALESCE(NULLIF(c.guid, ''), NULLIF(c.chat_identifier, ''), 'chat-' || c.ROWID),
                      NULLIF(c.chat_identifier, ''), NULLIF(c.display_name, ''),
                      NULLIF(c.service_name, ''), MAX(m.date), COUNT(m.ROWID)
               FROM chat c
               LEFT JOIN chat_message_join cmj ON cmj.chat_id = c.ROWID
               LEFT JOIN message m ON m.ROWID = cmj.message_id
               GROUP BY c.ROWID
               ORDER BY MAX(CAST(m.date AS INTEGER)) DESC, c.ROWID DESC
               LIMIT ?1 OFFSET ?2"#,
        )?;
        let mut chats = statement
            .query_map(params![limit as i64, offset as i64], |row| {
                let raw_date: Option<i64> = row.get(5)?;
                Ok(ChatSummary {
                    row_id: row.get(0)?,
                    guid: row.get(1)?,
                    identifier: row.get(2)?,
                    display_name: row.get(3)?,
                    is_group: false,
                    service: row.get(4)?,
                    participants: Vec::new(),
                    participant_names: Vec::new(),
                    latest_at: raw_date.and_then(apple_timestamp_rfc3339),
                    message_count: row.get::<_, i64>(6)?.max(0) as u64,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let participants = participants_by_chat(&conn, &chats)?;
        for chat in &mut chats {
            chat.participants = participants.get(&chat.row_id).cloned().unwrap_or_default();
            chat.participant_names = chat
                .participants
                .iter()
                .map(|handle| ParticipantInfo {
                    handle: handle.clone(),
                    name: contacts.resolve(handle),
                })
                .collect();
            chat.is_group = is_group_chat(&chat.guid, chat.participants.len());
            if chat.display_name.is_none() && chat.participant_names.len() == 1 {
                chat.display_name = chat.participant_names[0].name.clone();
            }
        }
        Ok(chats)
    }

    pub fn messages(&self, query: MessageQuery) -> Result<Vec<MessageRecord>, MessagesError> {
        validate_range(&query)?;
        let conn = self.open()?;
        let contacts = self.load_contacts()?;
        query_messages(&conn, &query, &contacts)
    }

    pub fn search(
        &self,
        term: &str,
        query: MessageQuery,
    ) -> Result<Vec<MessageRecord>, MessagesError> {
        let trimmed = term.trim();
        if trimmed.is_empty() {
            return Err(MessagesError::InvalidArgument(
                "search term cannot be empty".to_string(),
            ));
        }
        validate_range(&query)?;
        let needle = trimmed.to_lowercase();
        let limit = bounded_limit(query.limit);
        let conn = self.open()?;
        let contacts = self.load_contacts()?;
        let mut matches = Vec::new();
        let mut seen_guids = HashSet::new();
        let mut skipped = 0usize;
        let mut cursor = 0usize;
        loop {
            let (candidates, fetched) = search_candidates(
                &conn,
                &query,
                &contacts,
                trimmed,
                SEARCH_CANDIDATE_PAGE,
                cursor,
            )?;
            for message in candidates {
                // A message joined to several chats comes back once per join.
                // Dedupe across pages, since SQL LIMIT/OFFSET counts joined rows.
                if !seen_guids.insert(message.guid.clone()) {
                    continue;
                }
                if !message_matches(&message, &needle) {
                    continue;
                }
                if skipped < query.offset {
                    skipped += 1;
                    continue;
                }
                matches.push(message);
                if matches.len() >= limit {
                    return Ok(matches);
                }
            }
            if fetched < SEARCH_CANDIDATE_PAGE {
                break;
            }
            cursor += fetched;
        }
        Ok(matches)
    }

    pub fn attachments(&self, query: MessageQuery) -> Result<Vec<Attachment>, MessagesError> {
        let messages = self.messages(query)?;
        Ok(messages
            .into_iter()
            .flat_map(|message| message.attachments)
            .collect())
    }

    pub fn attachment(
        &self,
        attachment_id: i64,
        inline_limit: Option<usize>,
    ) -> Result<AttachmentContent, MessagesError> {
        if attachment_id <= 0 {
            return Err(MessagesError::InvalidArgument(
                "attachment_id must be positive".to_string(),
            ));
        }
        let conn = self.open()?;
        let attachment = attachment_by_id(&conn, attachment_id)?
            .ok_or_else(|| MessagesError::InvalidArgument("attachment not found".to_string()))?;
        let max_bytes = inline_limit.unwrap_or(MAX_INLINE_ATTACHMENT_BYTES);
        let (base64, truncated) = match attachment.path.as_deref().filter(|_| attachment.exists) {
            Some(path) if attachment.size_bytes <= max_bytes as u64 => {
                use std::io::Read;
                let path = path.to_owned();
                let mut file = open_gate::STORE.run(move || std::fs::File::open(path))??;
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                (
                    Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
                    false,
                )
            }
            Some(_) => (None, true),
            None => (None, false),
        };
        Ok(AttachmentContent {
            attachment,
            base64,
            truncated,
        })
    }

    fn open(&self) -> Result<Connection, MessagesError> {
        let path = self.path.clone();
        let conn = open_gate::STORE.run(move || {
            match std::fs::metadata(&path) {
                Ok(info) if info.is_dir() => return Err(MessagesError::DatabaseNotFound(path)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Err(MessagesError::DatabaseNotFound(path))
                }
                // Let SQLite report access failures rather than mistaking them for missing history.
                _ => {}
            }
            open_read_only(&path, Duration::from_secs(2)).map_err(Into::into)
        })??;
        // SQLite's built-in LOWER folds ASCII only. Search prefilters in SQL and
        // confirms in Rust with Unicode lowercase, so the prefilter folds with
        // the same rule to avoid dropping non-ASCII matches.
        let fold = |ctx: &rusqlite::functions::Context<'_>| {
            let folded = match ctx.get_raw(0) {
                SqlValueRef::Null => String::new(),
                SqlValueRef::Text(bytes) | SqlValueRef::Blob(bytes) => {
                    String::from_utf8_lossy(bytes).to_lowercase()
                }
                SqlValueRef::Integer(value) => value.to_string(),
                SqlValueRef::Real(value) => value.to_string(),
            };
            Ok(folded)
        };
        conn.create_scalar_function(
            "PROXY_CASEFOLD",
            1,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            fold,
        )?;
        // Typedstream blobs carry framing bytes around the message string, and
        // Unicode lowercase is context sensitive (a letter before a capital
        // sigma changes the fold). Decode the body first, then fold exactly the
        // text that message_matches confirms.
        conn.create_scalar_function(
            "PROXY_ATTRIBUTED_CASEFOLD",
            1,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx| {
                let folded = match ctx.get_raw(0) {
                    SqlValueRef::Blob(bytes) | SqlValueRef::Text(bytes) => {
                        extract_attributed_body(bytes)
                            .map(|text| text.to_lowercase())
                            .unwrap_or_default()
                    }
                    _ => String::new(),
                };
                Ok(folded)
            },
        )?;
        Ok(conn)
    }

    fn load_contacts(&self) -> Result<ContactMap, MessagesError> {
        let mut map = ContactMap::default();
        if !self.address_book_roots.is_empty() || !self.address_book_paths.is_empty() {
            let roots = self.address_book_roots.clone();
            let mut paths = self.address_book_paths.clone();
            let books = open_gate::CONTACTS.run(move || {
                for root in roots {
                    for path in discover_address_book_paths(&root) {
                        if !paths.contains(&path) {
                            paths.push(path);
                        }
                    }
                }
                paths
                    .into_iter()
                    .filter(|path| path.is_file())
                    .filter_map(|path| open_read_only(&path, Duration::from_secs(1)).ok())
                    .collect::<Vec<_>>()
            })?;
            for book in books {
                load_address_book_db(&book, &mut map);
            }
        }
        for (handle, name) in &self.extra_contacts {
            map.insert_override(handle, name);
        }
        Ok(map)
    }
}

fn discover_address_book_paths(base_dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let roots = [
        base_dir.to_path_buf(),
        base_dir.join("AddressBook"),
        base_dir.join("Library/Application Support/AddressBook"),
    ];
    for root in roots {
        let main_db = root.join("AddressBook-v22.abcddb");
        if main_db.is_file() && !paths.contains(&main_db) {
            paths.push(main_db);
        }
        let sources_dir = root.join("Sources");
        if let Ok(entries) = std::fs::read_dir(sources_dir) {
            let mut source_dbs = entries
                .flatten()
                .map(|entry| entry.path().join("AddressBook-v22.abcddb"))
                .filter(|candidate| candidate.is_file())
                .collect::<Vec<_>>();
            source_dbs.sort();
            for db in source_dbs {
                if !paths.contains(&db) {
                    paths.push(db);
                }
            }
        }
    }
    paths
}

fn open_read_only(path: &Path, busy_timeout: Duration) -> rusqlite::Result<Connection> {
    // Keep live WAL rows visible and open WAL/shared memory under the gate.
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_URI,
    )?;
    conn.busy_timeout(busy_timeout)?;
    conn.pragma_update(None, "query_only", true)?;
    conn.pragma_query_value(None, "schema_version", |row| row.get::<_, i64>(0))?;
    Ok(conn)
}

fn load_address_book_db(conn: &Connection, map: &mut ContactMap) {
    if let Ok(mut stmt) = conn.prepare(
        r#"SELECT r.ZFIRSTNAME, r.ZLASTNAME, r.ZORGANIZATION, r.ZNICKNAME, p.ZFULLNUMBER
           FROM ZABCDRECORD r
           JOIN ZABCDPHONENUMBER p ON p.ZOWNER = r.Z_PK
           WHERE p.ZFULLNUMBER IS NOT NULL AND p.ZFULLNUMBER != ''"#,
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
            ))
        }) {
            for row in rows.flatten() {
                let (first, last, org, nickname, phone) = row;
                if let Some(name) = format_contact_name(
                    first.as_deref(),
                    last.as_deref(),
                    org.as_deref(),
                    nickname.as_deref(),
                ) {
                    map.insert(&phone, &name);
                }
            }
        }
    }

    if let Ok(mut stmt) = conn.prepare(
        r#"SELECT r.ZFIRSTNAME, r.ZLASTNAME, r.ZORGANIZATION, r.ZNICKNAME, e.ZADDRESSNORMALIZED
           FROM ZABCDRECORD r
           JOIN ZABCDEMAILADDRESS e ON e.ZOWNER = r.Z_PK
           WHERE e.ZADDRESSNORMALIZED IS NOT NULL AND e.ZADDRESSNORMALIZED != ''"#,
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
            ))
        }) {
            for row in rows.flatten() {
                let (first, last, org, nickname, email) = row;
                if let Some(name) = format_contact_name(
                    first.as_deref(),
                    last.as_deref(),
                    org.as_deref(),
                    nickname.as_deref(),
                ) {
                    map.insert(&email, &name);
                }
            }
        }
    };
}

fn format_contact_name(
    first: Option<&str>,
    last: Option<&str>,
    organization: Option<&str>,
    nickname: Option<&str>,
) -> Option<String> {
    let first = normalized(first);
    let last = normalized(last);
    let organization = normalized(organization);
    let nickname = normalized(nickname);
    match (first, last) {
        (Some(f), Some(l)) => Some(format!("{f} {l}")),
        (Some(f), None) => Some(f.to_string()),
        (None, Some(l)) => Some(l.to_string()),
        (None, None) => nickname.or(organization).map(str::to_string),
    }
}

fn contact_lookup_keys(handle: &str) -> Vec<String> {
    let trimmed = handle.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut keys = vec![trimmed.to_lowercase()];
    if !trimmed.contains('@') {
        let digits: String = trimmed.chars().filter(char::is_ascii_digit).collect();
        if digits.len() == 10 {
            keys.push(format!("+1{digits}"));
            keys.push(digits);
        } else if digits.len() == 11 && digits.starts_with('1') {
            keys.push(format!("+{digits}"));
            keys.push(digits[1..].to_string());
            keys.push(digits);
        } else if digits.len() >= 7 {
            keys.push(format!("+{digits}"));
            if digits.len() > 10 {
                keys.push(digits[digits.len() - 10..].to_string());
            }
            keys.push(digits);
        }
    }
    keys
}

#[allow(clippy::let_and_return)]
fn has_column(conn: &Connection, table: &str, column: &str) -> bool {
    let sql = format!("PRAGMA table_info({table})");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
        return false;
    };
    let found = rows.flatten().any(|col| col.eq_ignore_ascii_case(column));
    found
}

fn message_matches(message: &MessageRecord, needle: &str) -> bool {
    message.text.to_lowercase().contains(needle)
        || message
            .subject
            .as_deref()
            .is_some_and(|subject| subject.to_lowercase().contains(needle))
}

fn validate_range(query: &MessageQuery) -> Result<(), MessagesError> {
    if query
        .since
        .zip(query.until)
        .is_some_and(|(since, until)| since >= until)
    {
        return Err(MessagesError::InvalidArgument(
            "since must be earlier than until".to_string(),
        ));
    }
    Ok(())
}

pub(super) fn is_group_chat(guid: &str, participant_count: usize) -> bool {
    participant_count > 1 || guid.contains(";+;")
}

fn normalized(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn bounded_limit(limit: usize) -> usize {
    limit.clamp(1, MAX_LIMIT)
}

fn normalized_date_sql(column: &str) -> String {
    format!(
        "CASE WHEN ABS(CAST({column} AS INTEGER)) < 100000000000 THEN CAST({column} AS INTEGER) * 1000000000 ELSE CAST({column} AS INTEGER) END"
    )
}

pub fn to_apple_nanoseconds(date: DateTime<Utc>) -> i64 {
    let seconds = date.timestamp() - APPLE_EPOCH_UNIX_SECONDS;
    seconds
        .saturating_mul(1_000_000_000)
        .saturating_add(date.timestamp_subsec_nanos() as i64)
}

pub fn apple_timestamp_rfc3339(raw: i64) -> Option<String> {
    let (seconds, nanos) = if raw.unsigned_abs() < 100_000_000_000 {
        (raw, 0)
    } else {
        (
            raw.div_euclid(1_000_000_000),
            raw.rem_euclid(1_000_000_000) as u32,
        )
    };
    Utc.timestamp_opt(APPLE_EPOCH_UNIX_SECONDS.saturating_add(seconds), nanos)
        .single()
        .map(|date| date.to_rfc3339())
}

fn reaction(
    target_guid: Option<String>,
    associated_type: Option<i64>,
    emoji: Option<String>,
) -> Option<Reaction> {
    let target_guid = target_guid?;
    let associated_type = associated_type?;
    let removed = associated_type >= 3000;
    let base = if removed {
        associated_type - 1000
    } else {
        associated_type
    };
    let kind = match base {
        2000 => "heart",
        2001 => "like",
        2002 => "dislike",
        2003 => "laugh",
        2004 => "emphasis",
        2005 => "question",
        2006 => "emoji",
        _ => "unknown",
    }
    .to_string();
    Some(Reaction {
        target_guid,
        kind,
        removed,
        emoji,
    })
}

fn expand_home(path: &str) -> PathBuf {
    if let Some(relative) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(relative);
        }
    }
    PathBuf::from(path)
}

/// Extract the string payload from Apple's attributed-body typedstream.
///
/// Adapted from the MIT-licensed `mac_messages_mcp` 0.9.2 parser by Carter
/// LaSalle. See the repository NOTICE for source attribution.
pub fn extract_attributed_body(blob: &[u8]) -> Option<String> {
    let marker = b"NSString";
    let index = blob
        .windows(marker.len())
        .position(|window| window == marker)?;
    let position = index.checked_add(marker.len() + 5)?;
    read_typedstream_string_at(blob, position)
}

/// Extract confirmed `@mention` handles (`__kIMMentionConfirmedMention`) from
/// Apple's `attributedBody` typedstream blob.
pub fn extract_attributed_mentions(blob: &[u8]) -> Vec<String> {
    let mut mentions = Vec::new();
    let mut seen = HashSet::new();
    let mut search_from = 0;

    while search_from + MENTION_KEY.len() <= blob.len() {
        let Some(rel_idx) = blob[search_from..]
            .windows(MENTION_KEY.len())
            .position(|window| window == MENTION_KEY)
        else {
            break;
        };
        let key_end = search_from + rel_idx + MENTION_KEY.len();
        let next_key = blob[key_end..]
            .windows(5)
            .position(|window| window == b"__kIM")
            .map(|offset| key_end + offset)
            .unwrap_or(blob.len());
        let window_end = next_key.min(key_end.saturating_add(128)).min(blob.len());
        if let Some(handle) = extract_mention_from_slice(&blob[key_end..window_end]) {
            if seen.insert(handle.clone()) {
                mentions.push(handle);
            }
        }
        search_from = key_end;
    }

    mentions
}

fn extract_mention_from_slice(slice: &[u8]) -> Option<String> {
    let ns_marker = b"NSString";
    if let Some(ns_idx) = slice
        .windows(ns_marker.len())
        .position(|window| window == ns_marker)
    {
        if let Some(pos) = ns_idx.checked_add(ns_marker.len() + 5) {
            if let Some(candidate) = read_typedstream_string_at(slice, pos) {
                if is_valid_mention_handle(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }

    for idx in 0..slice.len().min(32) {
        if slice.get(idx..idx + 2) == Some(&[0x01, b'+']) {
            if let Some(candidate) = read_typedstream_string_at(slice, idx + 2) {
                if is_valid_mention_handle(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }

    for idx in 0..slice.len().min(16) {
        if let Some(candidate) = read_typedstream_string_at(slice, idx) {
            if is_valid_mention_handle(&candidate) {
                return Some(candidate);
            }
        }
    }

    None
}

fn is_valid_mention_handle(candidate: &str) -> bool {
    let trimmed = candidate.trim();
    if trimmed.len() < 3 || trimmed.len() > 254 {
        return false;
    }
    if trimmed.starts_with("NS") || trimmed.starts_with("__kIM") {
        return false;
    }
    if trimmed.chars().any(char::is_control) {
        return false;
    }
    if let Some(rest) = trimmed.strip_prefix('+') {
        return rest.len() >= 2 && rest.chars().any(|c| c.is_ascii_digit());
    }
    if let Some((local, domain)) = trimmed.split_once('@') {
        return !local.is_empty() && domain.contains('.');
    }
    if trimmed.starts_with("urn:") || trimmed.starts_with("tel:") || trimmed.starts_with("mailto:")
    {
        return true;
    }
    let digit_count = trimmed.chars().filter(char::is_ascii_digit).count();
    digit_count >= 7 && trimmed.chars().all(|c| c.is_ascii_graphic())
}

fn read_typedstream_string_at(blob: &[u8], mut position: usize) -> Option<String> {
    let length_tag = *blob.get(position)?;
    position += 1;
    let text_length = match length_tag {
        0 => return None,
        value if value < 0x80 => value as usize,
        0x81 => read_little_endian(blob, &mut position, 2)?,
        0x82 => read_little_endian(blob, &mut position, 3)?,
        0x83 => read_little_endian(blob, &mut position, 4)?,
        _ => return None,
    };
    let end = position.checked_add(text_length)?;
    let bytes = blob.get(position..end)?;
    std::str::from_utf8(bytes).ok().map(str::to_owned)
}

fn read_little_endian(blob: &[u8], position: &mut usize, width: usize) -> Option<usize> {
    let end = position.checked_add(width)?;
    let bytes = blob.get(*position..end)?;
    *position = end;
    Some(
        bytes
            .iter()
            .enumerate()
            .fold(0usize, |value, (index, byte)| {
                value | ((*byte as usize) << (index * 8))
            }),
    )
}

#[cfg(test)]
mod tests;
