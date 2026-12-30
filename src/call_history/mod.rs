//! Read-only macOS Continuity call history.
//!
//! Continuity mirrors iPhone and FaceTime calls onto the Mac in a Core Data
//! SQLite store at `~/Library/Application Support/CallHistoryDB/`. This module
//! reads that store without ever writing to it. Every query runs against a
//! private snapshot copy of the database, its write-ahead log and its shared
//! memory file, so the live store is never opened for writing.
//!
//! The snapshot exists because the newest calls usually live only in the WAL:
//! an `immutable=1` read of a live store returns zero calls while the log holds
//! every one of them. Copying the three files together keeps those calls
//! visible and leaves the original files untouched.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::messages::ContactMap;

mod queries;
use queries::{count_calls, participants_by_call, query_calls};

#[cfg(test)]
pub(crate) mod tests;

/// Path of the Continuity call store relative to the user's home directory.
pub const CALL_HISTORY_RELATIVE_PATH: &str =
    "Library/Application Support/CallHistoryDB/CallHistory.storedata";

/// Core Data counts seconds from 2001-01-01T00:00:00Z, not from the Unix epoch.
pub const CORE_DATA_EPOCH_UNIX_SECONDS: i64 = 978_307_200;

pub const DEFAULT_LIMIT: usize = 50;
pub const MAX_LIMIT: usize = 200;
/// Default look-back window for the MCP read tools.
pub const DEFAULT_WINDOW_DAYS: i64 = 30;
/// Refuse to snapshot a store larger than this instead of copying without bound.
pub const MAX_SNAPSHOT_BYTES: u64 = 512 * 1024 * 1024;

const READ_ONLY_HINT: &str =
    "Give Proxy Full Disk Access in System Settings > Privacy & Security > Full Disk Access, then restart Proxy";

#[derive(Debug, Error)]
pub enum CallHistoryError {
    #[error("Call history store not found at {0}")]
    StoreNotFound(PathBuf),
    #[error("HOME is not available")]
    HomeUnavailable,
    #[error("Call history store at {path} cannot be read: {detail}. {hint}")]
    PermissionDenied {
        path: PathBuf,
        detail: String,
        hint: &'static str,
    },
    #[error("Call history store at {0} has no ZCALLRECORD table")]
    UnsupportedSchema(PathBuf),
    #[error("invalid call history query: {0}")]
    InvalidArgument(String),
    #[error("Call history store is larger than {0} bytes; refusing to snapshot it")]
    SnapshotTooLarge(u64),
    #[error("call history database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("call history file error: {0}")]
    Io(#[from] std::io::Error),
}

impl CallHistoryError {
    /// True when the failure is a permission problem rather than an absent store.
    pub fn is_permission_denied(&self) -> bool {
        matches!(self, CallHistoryError::PermissionDenied { .. })
    }
}

/// Which way a call went, derived from `ZORIGINATED` and `ZANSWERED`.
///
/// `ZORIGINATED = 1` means the call left this device. Otherwise an answered
/// call rang in from the other side, and an unanswered one was missed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallDirection {
    Incoming,
    Outgoing,
    Missed,
}

impl CallDirection {
    pub const ALL: [CallDirection; 3] = [
        CallDirection::Incoming,
        CallDirection::Outgoing,
        CallDirection::Missed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            CallDirection::Incoming => "incoming",
            CallDirection::Outgoing => "outgoing",
            CallDirection::Missed => "missed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "incoming" => Some(CallDirection::Incoming),
            "outgoing" => Some(CallDirection::Outgoing),
            "missed" => Some(CallDirection::Missed),
            _ => None,
        }
    }

    pub fn of(originated: bool, answered: bool) -> Self {
        match (originated, answered) {
            (true, _) => CallDirection::Outgoing,
            (false, true) => CallDirection::Incoming,
            (false, false) => CallDirection::Missed,
        }
    }

    /// SQL predicate for a direction filter. `ZORIGINATED` and `ZANSWERED` are
    /// the only two facts the store keeps, so this cannot disagree with `of`.
    pub(super) fn sql_predicate(self) -> &'static str {
        match self {
            CallDirection::Outgoing => "COALESCE(ZORIGINATED, 0) != 0",
            CallDirection::Incoming => {
                "COALESCE(ZORIGINATED, 0) = 0 AND COALESCE(ZANSWERED, 0) != 0"
            }
            CallDirection::Missed => {
                "COALESCE(ZORIGINATED, 0) = 0 AND COALESCE(ZANSWERED, 0) = 0"
            }
        }
    }
}

/// Which service carried the call, from `ZSERVICE_PROVIDER`.
///
/// This is how a cellular phone call is told apart from a FaceTime call in the
/// same timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallService {
    /// `com.apple.Telephony`, a Continuity cellular call.
    Telephony,
    /// `com.apple.FaceTime`, audio or video.
    FaceTime,
    /// A CallKit provider such as a third-party voice app.
    CallKit,
    /// Anything else, or a store that did not record a provider.
    Other,
}

impl CallService {
    pub fn from_provider(raw: Option<&str>) -> Self {
        let Some(provider) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
            return CallService::Other;
        };
        let lower = provider.to_ascii_lowercase();
        if lower.contains("telephony") {
            CallService::Telephony
        } else if lower.contains("facetime") {
            CallService::FaceTime
        } else if lower.contains("callkit") {
            CallService::CallKit
        } else {
            CallService::Other
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            CallService::Telephony => "telephony",
            CallService::FaceTime => "facetime",
            CallService::CallKit => "callkit",
            CallService::Other => "other",
        }
    }

    /// Noun used in a timeline sentence.
    pub fn label(self) -> &'static str {
        match self {
            CallService::Telephony => "phone call",
            CallService::FaceTime => "FaceTime call",
            CallService::CallKit => "CallKit call",
            CallService::Other => "call",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallStatus {
    /// The store answered a query and holds at least one call.
    Ok,
    /// The store answered a query and holds no calls at all.
    Empty,
    /// No store exists on this Mac.
    Missing,
    /// The store exists but this process may not read it.
    Denied,
    /// The file is readable but is not a Core Data call store.
    UnsupportedSchema,
}

impl CallStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CallStatus::Ok => "ok",
            CallStatus::Empty => "empty",
            CallStatus::Missing => "missing",
            CallStatus::Denied => "denied",
            CallStatus::UnsupportedSchema => "unsupported_schema",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CallRecord {
    pub row_id: i64,
    /// Stable identifier from `ZUNIQUE_ID`, falling back to the row id.
    pub call_id: String,
    /// RFC3339 UTC start time converted from the Core Data timestamp.
    pub started_at: Option<String>,
    /// Unix milliseconds, for ordering against other sources.
    pub started_at_unix_ms: Option<i64>,
    /// Talk time in seconds, rounded to three decimals. Zero on a missed or
    /// unanswered call is correct, not a data error.
    pub duration_seconds: f64,
    pub direction: CallDirection,
    pub answered: bool,
    pub originated: bool,
    pub service: CallService,
    pub service_provider: Option<String>,
    /// Caller or callee, absent on some multi-party and FaceTime calls.
    pub address: Option<String>,
    /// Name the store itself recorded.
    pub name: Option<String>,
    /// Name resolved from this Mac's Address Book.
    pub contact_name: Option<String>,
    pub remote_participants: Vec<String>,
    pub call_type: Option<i64>,
    pub handle_type: Option<i64>,
    pub originating_device_name: Option<String>,
    pub was_emergency: bool,
    pub read: bool,
}

impl CallRecord {
    /// The best label for the other side of the call, in priority order.
    pub fn display_name(&self) -> Option<&str> {
        self.contact_name
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .or(self.name.as_deref().filter(|value| !value.trim().is_empty()))
            .or(self.address.as_deref().filter(|value| !value.trim().is_empty()))
            .or_else(|| self.remote_participants.first().map(String::as_str))
    }

    /// One-line human summary used by the fused timeline.
    pub fn summary(&self) -> String {
        let who = self.display_name().unwrap_or("an unknown number");
        match self.direction {
            CallDirection::Missed => {
                format!("Missed {} from {who}", self.service.label())
            }
            CallDirection::Incoming => format!(
                "{} from {who} ({})",
                capitalize(self.service.label()),
                humanize_duration(self.duration_seconds)
            ),
            CallDirection::Outgoing => format!(
                "{} to {who} ({})",
                capitalize(self.service.label()),
                humanize_duration(self.duration_seconds)
            ),
        }
    }
}

fn capitalize(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn humanize_duration(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    if total == 0 {
        return "no talk time".to_string();
    }
    let minutes = total / 60;
    let rest = total % 60;
    if minutes == 0 {
        format!("{rest}s")
    } else {
        format!("{minutes}m {rest}s")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnapshotReceipt {
    pub source: PathBuf,
    pub database_bytes: u64,
    pub wal_present: bool,
    pub wal_bytes: u64,
    pub shm_present: bool,
    pub shm_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CallHistoryAccess {
    pub path: PathBuf,
    pub status: CallStatus,
    /// True when the store answered a query.
    pub readable: bool,
    /// True only when a permission problem blocked the read.
    pub denied: bool,
    pub call_count: u64,
    pub newest_call_at: Option<String>,
    pub oldest_call_at: Option<String>,
    pub snapshot: Option<SnapshotReceipt>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CallQuery {
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub direction: Option<CallDirection>,
    /// Phone number or address. Matched exactly or by its digits.
    pub handle: Option<String>,
    /// Case-insensitive substring over the number, stored name and service.
    pub search: Option<String>,
    pub limit: usize,
    pub offset: usize,
}

impl Default for CallQuery {
    fn default() -> Self {
        Self {
            since: None,
            until: None,
            direction: None,
            handle: None,
            search: None,
            limit: DEFAULT_LIMIT,
            offset: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CallHistoryStore {
    path: PathBuf,
    contacts: Option<ContactMap>,
}

/// A disposable copy of the store. Dropping it deletes the copy directory.
struct StoreSnapshot {
    dir: PathBuf,
    receipt: SnapshotReceipt,
}

impl Drop for StoreSnapshot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl CallHistoryStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            contacts: None,
        }
    }

    pub fn default_for_current_user() -> Result<Self, CallHistoryError> {
        let home = std::env::var_os("HOME").ok_or(CallHistoryError::HomeUnavailable)?;
        Ok(Self {
            path: PathBuf::from(home).join(CALL_HISTORY_RELATIVE_PATH),
            contacts: Some(ContactMap::load_for_current_user()),
        })
    }

    pub fn with_contacts(mut self, contacts: ContactMap) -> Self {
        self.contacts = Some(contacts);
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn resolve_contact_name(&self, handle: &str) -> Option<String> {
        self.contacts.as_ref().and_then(|map| map.resolve(handle))
    }

    pub fn calls(&self, query: CallQuery) -> Result<Vec<CallRecord>, CallHistoryError> {
        validate_query(&query)?;
        let (_snapshot, conn) = self.open_snapshot()?;
        let mut calls = query_calls(&conn, &query)?;
        self.apply_contacts(&mut calls);
        Ok(calls)
    }

    /// Search the numbers, stored names and remote participant handles on each
    /// call. The store holds no transcript, so this cannot match on speech.
    pub fn search(
        &self,
        term: &str,
        mut query: CallQuery,
    ) -> Result<Vec<CallRecord>, CallHistoryError> {
        let needle = term.trim().to_lowercase();
        if needle.is_empty() {
            return Err(CallHistoryError::InvalidArgument(
                "search term cannot be empty".to_string(),
            ));
        }
        validate_query(&query)?;
        let requested_limit = bounded_limit(query.limit);
        let requested_offset = query.offset;
        query.search = Some(needle.clone());
        query.limit = MAX_LIMIT;
        query.offset = 0;
        let mut calls = self.calls(query)?;
        let resolved = calls
            .iter()
            .map(|call| {
                call.contact_name
                    .as_deref()
                    .is_some_and(|name| name.to_lowercase().contains(&needle))
                    || call
                        .remote_participants
                        .iter()
                        .any(|handle| handle.to_lowercase().contains(&needle))
            })
            .collect::<Vec<_>>();
        Ok(calls
            .drain(..)
            .zip(resolved)
            .filter(|(call, extra_match)| call.matches_search(&needle) || *extra_match)
            .map(|(call, _)| call)
            .skip(requested_offset)
            .take(requested_limit)
            .collect())
    }

    pub fn count(&self) -> Result<u64, CallHistoryError> {
        let (_snapshot, conn) = self.open_snapshot()?;
        count_calls(&conn)
    }

    /// Report whether calls are readable at all. A missing store, a denied read,
    /// an unsupported schema and an empty store each keep a distinct status
    /// instead of collapsing into one empty list.
    pub fn check_access(&self) -> Result<CallHistoryAccess, CallHistoryError> {
        match self.open_snapshot() {
            Ok((snapshot, conn)) => {
                let call_count = count_calls(&conn)?;
                let (oldest, newest) = queries::call_bounds(&conn)?;
                Ok(CallHistoryAccess {
                    path: self.path.clone(),
                    status: if call_count == 0 {
                        CallStatus::Empty
                    } else {
                        CallStatus::Ok
                    },
                    readable: true,
                    denied: false,
                    call_count,
                    newest_call_at: newest,
                    oldest_call_at: oldest,
                    snapshot: Some(snapshot.receipt.clone()),
                    error: None,
                })
            }
            Err(CallHistoryError::StoreNotFound(path)) => Ok(CallHistoryAccess {
                path,
                status: CallStatus::Missing,
                readable: false,
                denied: false,
                call_count: 0,
                newest_call_at: None,
                oldest_call_at: None,
                snapshot: None,
                error: Some("Call history has not been created on this Mac".to_string()),
            }),
            Err(error @ CallHistoryError::PermissionDenied { .. }) => Ok(CallHistoryAccess {
                path: self.path.clone(),
                status: CallStatus::Denied,
                readable: false,
                denied: true,
                call_count: 0,
                newest_call_at: None,
                oldest_call_at: None,
                snapshot: None,
                error: Some(error.to_string()),
            }),
            Err(CallHistoryError::UnsupportedSchema(path)) => Ok(CallHistoryAccess {
                path,
                status: CallStatus::UnsupportedSchema,
                readable: false,
                denied: false,
                call_count: 0,
                newest_call_at: None,
                oldest_call_at: None,
                snapshot: None,
                error: Some("Call history store has no ZCALLRECORD table".to_string()),
            }),
            Err(error) => Err(error),
        }
    }

    fn apply_contacts(&self, calls: &mut [CallRecord]) {
        let Some(contacts) = self.contacts.as_ref() else {
            return;
        };
        for call in calls {
            if let Some(address) = call.address.as_deref() {
                call.contact_name = contacts.resolve(address);
            }
        }
    }

    /// Copy the store, its WAL and its shared-memory file into a private
    /// directory and open that copy.
    ///
    /// The copy is opened read-write because SQLite must write a WAL index to
    /// read a WAL database. Those writes land in the copy only, and the copy is
    /// deleted when the returned snapshot drops. The live files are opened for
    /// reading once, by `std::fs::copy`, and never by SQLite.
    fn open_snapshot(&self) -> Result<(StoreSnapshot, Connection), CallHistoryError> {
        self.ensure_readable()?;
        let dir = snapshot_dir();
        std::fs::create_dir_all(&dir)?;
        let target = dir.join("CallHistory.storedata");

        let database_bytes = copy_file(&self.path, &target)?;
        if database_bytes > MAX_SNAPSHOT_BYTES {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(CallHistoryError::SnapshotTooLarge(MAX_SNAPSHOT_BYTES));
        }
        let source_wal = sidecar_path(&self.path, "-wal");
        let wal_bytes = if source_wal.is_file() {
            copy_file(&source_wal, &sidecar_path(&target, "-wal"))?
        } else {
            0
        };
        let source_shm = sidecar_path(&self.path, "-shm");
        let shm_bytes = if source_shm.is_file() {
            copy_file(&source_shm, &sidecar_path(&target, "-shm"))?
        } else {
            0
        };

        let snapshot = StoreSnapshot {
            dir,
            receipt: SnapshotReceipt {
                source: self.path.clone(),
                database_bytes,
                wal_present: wal_bytes > 0,
                wal_bytes,
                shm_present: shm_bytes > 0,
                shm_bytes,
            },
        };

        let conn = Connection::open_with_flags(
            &target,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI,
        )?;
        conn.busy_timeout(Duration::from_secs(5))?;
        if !queries::call_schema_supported(&conn) {
            return Err(CallHistoryError::UnsupportedSchema(self.path.clone()));
        }
        Ok((snapshot, conn))
    }

    fn ensure_readable(&self) -> Result<(), CallHistoryError> {
        let error = match std::fs::File::open(&self.path) {
            Ok(_) => return Ok(()),
            Err(error) => error,
        };
        match error.kind() {
            std::io::ErrorKind::NotFound => {
                // macOS reports a TCC-hidden container as "not found", so the
                // two cases have to be told apart on purpose.
                if parent_denied(&self.path) {
                    return Err(CallHistoryError::PermissionDenied {
                        path: self.path.clone(),
                        detail: "the folder holding the store cannot be listed".to_string(),
                        hint: READ_ONLY_HINT,
                    });
                }
                Err(CallHistoryError::StoreNotFound(self.path.clone()))
            }
            std::io::ErrorKind::PermissionDenied => Err(CallHistoryError::PermissionDenied {
                path: self.path.clone(),
                detail: error.to_string(),
                hint: READ_ONLY_HINT,
            }),
            _ => Err(CallHistoryError::Io(error)),
        }
    }
}

impl CallRecord {
    pub(super) fn matches_search(&self, needle: &str) -> bool {
        [self.address.as_deref(), self.name.as_deref(), self.service_provider.as_deref()]
            .into_iter()
            .flatten()
            .any(|value| value.to_lowercase().contains(needle))
            || self.service.as_str().contains(needle)
    }
}

fn parent_denied(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    matches!(
        std::fs::read_dir(parent),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied
    )
}

fn copy_file(from: &Path, to: &Path) -> Result<u64, CallHistoryError> {
    match std::fs::copy(from, to) {
        Ok(bytes) => Ok(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            Err(CallHistoryError::PermissionDenied {
                path: from.to_path_buf(),
                detail: error.to_string(),
                hint: READ_ONLY_HINT,
            })
        }
        Err(error) => Err(CallHistoryError::Io(error)),
    }
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn snapshot_dir() -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    std::env::temp_dir().join(format!(
        "proxy-call-history-{}-{nanos}-{count}",
        std::process::id()
    ))
}

fn validate_query(query: &CallQuery) -> Result<(), CallHistoryError> {
    if query
        .since
        .zip(query.until)
        .is_some_and(|(since, until)| since >= until)
    {
        return Err(CallHistoryError::InvalidArgument(
            "since must be earlier than until".to_string(),
        ));
    }
    Ok(())
}

pub(super) fn bounded_limit(limit: usize) -> usize {
    limit.clamp(1, MAX_LIMIT)
}

/// Convert a Core Data timestamp (seconds from 2001-01-01T00:00:00Z) into UTC.
pub fn core_data_seconds_to_datetime(raw: f64) -> Option<DateTime<Utc>> {
    if !raw.is_finite() {
        return None;
    }
    let unix_ms = ((raw + CORE_DATA_EPOCH_UNIX_SECONDS as f64) * 1000.0).round();
    if !(i64::MIN as f64..=i64::MAX as f64).contains(&unix_ms) {
        return None;
    }
    DateTime::from_timestamp_millis(unix_ms as i64)
}

/// Convert UTC into the Core Data timestamp unit used by `ZDATE`.
pub fn datetime_to_core_data_seconds(date: DateTime<Utc>) -> f64 {
    (date.timestamp() - CORE_DATA_EPOCH_UNIX_SECONDS) as f64
        + date.timestamp_subsec_nanos() as f64 / 1_000_000_000.0
}

pub fn core_data_seconds_rfc3339(raw: f64) -> Option<String> {
    core_data_seconds_to_datetime(raw).map(format_timestamp)
}

pub fn format_timestamp(date: DateTime<Utc>) -> String {
    date.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(super) fn sql_value(date: DateTime<Utc>) -> SqlValue {
    SqlValue::Real(datetime_to_core_data_seconds(date))
}
